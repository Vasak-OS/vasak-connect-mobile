//! La capa Tauri del canal: los comandos que invoca la interfaz y la orquestación
//! del pareo (abrir el TLS, correr el handshake, persistir, avisar).
//!
//! Es I/O y `AppHandle` de punta a punta —se verifica contra el servicio real, no
//! con pruebas unitarias—, por eso la puerta de cobertura excluye los
//! `commands.rs`. La lógica que SÍ se prueba vive en los otros módulos del canal
//! (framing, pareo, identidad, almacén, descubrimiento) y en `super`.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use mdns_sd::ServiceDaemon;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tokio::sync::{mpsc, oneshot};
use vasak_connect_protocol::pure::{evaluate_peer_cert, TrustDecision};
use vasak_connect_protocol::wire::{
    Capability, DeviceKind, InputEvent, Message, PeerInfo, PointerButton, ScreencastCodec,
    ScreencastRequest, PROTOCOL_VERSION, SERVICE_TYPE,
};

use super::identity::{self, Identity};
use super::prefs;
use super::screencast::{self, ScreencastSink, ScreencastStream};
use super::store::{self, PairedPeer};
use super::transport::{self, Session, SessionError};
use super::{
    apply_event, pairing, snapshot, sync, try_send_inputs, ChannelState, InputError, SessionId,
    PAIRING_RESULT, PAIRING_SAS, PEERS_CHANGED, SECOND_SCREEN_FRAME, SECOND_SCREEN_STATE,
    SELF_NAME, SYNC_STATUS,
};

/// Cuánto se le da a un pareo antes de cortarlo. Un escritorio que acepta el TCP
/// pero nunca completa el TLS —o se queda callado— no puede bloquear para siempre:
/// sin esto `pairing_active` quedaría tomado y todo pareo posterior fallaría.
const PAIRING_TIMEOUT: Duration = Duration::from_secs(60);

/// Tope para abrir el TCP + TLS al reconectar para sincronizar. Separado de la vida
/// de la sesión: acota sólo el establecimiento, no la sesión ya viva.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

// ── Descubrimiento ───────────────────────────────────────────────────────────

/// Empieza a navegar por mDNS. Idempotente: si ya hay un demonio, no abre otro.
#[tauri::command]
fn discovery_start(app: AppHandle, state: State<'_, ChannelState>) -> Result<(), String> {
    let receiver = {
        let mut inner = state.inner.lock().map_err(|_| "estado envenenado")?;
        if inner.daemon.is_some() {
            return Ok(());
        }
        let daemon = ServiceDaemon::new().map_err(|e| e.to_string())?;
        let receiver = daemon.browse(SERVICE_TYPE).map_err(|e| e.to_string())?;
        inner.daemon = Some(daemon);
        receiver
    };

    let app = app.clone();
    std::thread::spawn(move || {
        // `recv` falla cuando el demonio se apaga (`discovery_stop`) y cierra el
        // canal: ahí el hilo termina solo.
        while let Ok(event) = receiver.recv() {
            let Some(state) = app.try_state::<ChannelState>() else {
                break;
            };
            // Recuperar un candado envenenado en vez de `expect`: paniquear acá
            // mataría el hilo del browse y el descubrimiento se apagaría en silencio.
            let cambio = {
                let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                apply_event(&mut inner, event)
            };
            if cambio {
                let list = {
                    let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                    snapshot(&inner)
                };
                let _ = app.emit(PEERS_CHANGED, list);
            }
        }
    });
    Ok(())
}

/// Deja de navegar y olvida lo visto. Apagar el demonio cierra el browse y su hilo.
#[tauri::command]
fn discovery_stop(app: AppHandle, state: State<'_, ChannelState>) -> Result<(), String> {
    {
        let mut inner = state.inner.lock().map_err(|_| "estado envenenado")?;
        if let Some(daemon) = inner.daemon.take() {
            let _ = daemon.shutdown();
        }
        inner.peers.clear();
    }
    let _ = app.emit(PEERS_CHANGED, Vec::<PeerInfo>::new());
    Ok(())
}

/// La lista actual de escritorios vistos, para pedirla al montar sin esperar un
/// evento.
#[tauri::command]
fn discovered_peers(state: State<'_, ChannelState>) -> Result<Vec<PeerInfo>, String> {
    let inner = state.inner.lock().map_err(|_| "estado envenenado")?;
    Ok(snapshot(&inner))
}

// ── Pareo ────────────────────────────────────────────────────────────────────

/// La identidad TLS del teléfono: la del caché, o se carga/crea del disco y se
/// cachea. No tiene `.await` con el candado tomado.
async fn identity_for(
    app: &AppHandle,
    state: &State<'_, ChannelState>,
) -> Result<Arc<Identity>, String> {
    if let Some(id) = state
        .inner
        .lock()
        .map_err(|_| "estado envenenado")?
        .identity
        .clone()
    {
        return Ok(id);
    }
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    let id = Arc::new(
        identity::load_or_create(&dir)
            .await
            .map_err(|e| e.to_string())?,
    );
    state
        .inner
        .lock()
        .map_err(|_| "estado envenenado")?
        .identity = Some(id.clone());
    Ok(id)
}

/// Las capacidades que anuncia este teléfono en su `PeerInfo`. Fuente única del
/// conjunto, usada en el pareo y en la reconexión para sincronizar.
///
/// El teléfono anuncia `Input`: el escritorio gatea `Message::Input` por capacidad,
/// así que sin anunciarla le rechazaría la entrada del KVM.
fn phone_capabilities() -> BTreeSet<Capability> {
    BTreeSet::from([Capability::Input])
}

/// Libera el pareo en curso (guardia + canal de confirmación). Se llama al terminar
/// y en cualquier salida temprana después de haberlo reservado.
fn release_pairing(state: &State<'_, ChannelState>) {
    if let Ok(mut inner) = state.inner.lock() {
        inner.pairing_active = false;
        inner.pending_confirm = None;
    }
}

/// Lo que viaja en el evento [`PAIRING_RESULT`].
#[derive(Clone, Serialize)]
struct PairingResultPayload {
    device_id: String,
    /// `paired`, `rejected_local`, `rejected_peer`, `aborted` o `error`.
    status: &'static str,
    message: Option<String>,
}

/// Pide parear con un escritorio descubierto. Arranca una tarea que abre el TLS y
/// corre el pareo; la interfaz sigue por los eventos [`PAIRING_SAS`] y
/// [`PAIRING_RESULT`]. Devuelve ya, sin esperar a que termine.
#[tauri::command]
async fn pair_request(
    app: AppHandle,
    state: State<'_, ChannelState>,
    device_id: String,
) -> Result<(), String> {
    let (addr, expected_fingerprint) = {
        let inner = state.inner.lock().map_err(|_| "estado envenenado")?;
        inner
            .peers
            .get(&device_id)
            .map(|d| (d.addr, d.peer.fingerprint.clone()))
    }
    .ok_or("ese escritorio ya no está en la lista")?;

    // Reservar el pareo ANTES de cargar la identidad: dos pedidos en frío no pueden
    // generar y persistir dos identidades distintas (C5), ni pisarse el guardia (C6).
    {
        let mut inner = state.inner.lock().map_err(|_| "estado envenenado")?;
        if inner.pairing_active {
            return Err("ya hay un pareo en curso".to_string());
        }
        inner.pairing_active = true;
    }

    let identity = match identity_for(&app, &state).await {
        Ok(id) => id,
        Err(e) => {
            release_pairing(&state);
            return Err(e);
        }
    };
    let own = PeerInfo {
        device_id: identity.device_id.clone(),
        name: SELF_NAME.to_string(),
        kind: DeviceKind::Phone,
        protocol_version: PROTOCOL_VERSION,
        fingerprint: identity.fingerprint.clone(),
        capabilities: phone_capabilities(),
    };

    let (confirm_tx, confirm_rx) = oneshot::channel::<bool>();
    {
        state
            .inner
            .lock()
            .map_err(|_| "estado envenenado")?
            .pending_confirm = Some(confirm_tx);
    }

    // El SAS se reenvía como evento en una tarea que se puede esperar, para que el
    // resultado nunca salga antes que un SAS ya encolado (C13).
    let (sas_tx, mut sas_rx) = mpsc::unbounded_channel::<String>();
    let app_sas = app.clone();
    let forwarder = tauri::async_runtime::spawn(async move {
        while let Some(code) = sas_rx.recv().await {
            let _ = app_sas.emit(PAIRING_SAS, code);
        }
    });

    let dir = match app.path().app_local_data_dir() {
        Ok(dir) => dir,
        Err(e) => {
            release_pairing(&state);
            return Err(e.to_string());
        }
    };
    let app_task = app.clone();
    tauri::async_runtime::spawn(async move {
        // Con tope de tiempo: un par que acepta el TCP pero no completa (o se queda
        // callado) no bloquea el canal para siempre (C10). Al vencer, `pair_session`
        // se descarta y su guard `AbortWorkers` corta las tareas lectora/escritora.
        let outcome = match tokio::time::timeout(
            PAIRING_TIMEOUT,
            pair_session(
                addr,
                expected_fingerprint,
                identity,
                own,
                sas_tx,
                confirm_rx,
            ),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err("el escritorio no respondió a tiempo".to_string()),
        };
        // `pair_session` ya soltó su `sas_tx`, así que el reenviador terminó: se lo
        // espera antes de emitir el resultado para que no llegue un SAS después.
        let _ = forwarder.await;
        finish_pairing(&app_task, &dir, &device_id, outcome).await;
    });

    Ok(())
}

/// Aborta las tareas lectora y escritora al soltarse. Soltar un `JoinHandle`
/// **desacopla** la tarea (no la frena): sin esto, cuando `pair_session` termina o
/// se descarta por el tope de tiempo, la tarea lectora quedaría colgada en
/// `read_frame` esperando a un escritorio callado, reteniendo la tarea y el socket.
struct AbortWorkers(
    tauri::async_runtime::JoinHandle<()>,
    tauri::async_runtime::JoinHandle<()>,
);

impl Drop for AbortWorkers {
    fn drop(&mut self) {
        self.0.abort();
        self.1.abort();
    }
}

/// Abre el TLS, parte la sesión en una tarea lectora y una escritora, y corre el
/// pareo sobre los canales que las conectan.
async fn pair_session(
    addr: SocketAddr,
    expected_fingerprint: String,
    identity: Arc<Identity>,
    own: PeerInfo,
    sas_tx: mpsc::UnboundedSender<String>,
    confirm_rx: oneshot::Receiver<bool>,
) -> Result<pairing::Outcome, String> {
    let session = Session::connect(addr, &identity)
        .await
        .map_err(|e| e.to_string())?;
    let peer_fingerprint = session.peer_fingerprint().to_string();
    // La huella del certificado TLS tiene que ser la que el escritorio anunció por
    // mDNS. Si no, se abandona el pareo: el `device_id` que se guardaría (derivado
    // del certificado) no casaría con el de la fila descubierta, y un par que
    // anuncia una huella y presenta otra no es con quien la persona quiso vincular.
    // La seguridad del pareo la da igual el SAS; esto corta antes y mantiene
    // coherente descubrimiento↔pareo↔almacén.
    if peer_fingerprint != expected_fingerprint {
        return Err("el certificado del escritorio no coincide con el que anunció".to_string());
    }
    let (read_half, write_half) = session.split();

    let (in_tx, in_rx) = mpsc::channel::<Result<Message, SessionError>>(16);
    let (out_tx, out_rx) = mpsc::channel::<Message>(16);
    // El guard aborta las dos tareas al salir de esta función —termine, falle o la
    // descarte el tope de tiempo—, para no dejar a la lectora colgada en una lectura
    // de un escritorio callado.
    let _workers = AbortWorkers(
        tauri::async_runtime::spawn(transport::reader_loop(read_half, in_tx)),
        tauri::async_runtime::spawn(transport::writer_loop(write_half, out_rx)),
    );

    pairing::run(&peer_fingerprint, &own, in_rx, out_tx, sas_tx, confirm_rx)
        .await
        .map_err(|e| e.to_string())
}

/// Cierra un pareo: libera el guardia, persiste el par si se fijó, y avisa a la
/// interfaz cómo terminó.
async fn finish_pairing(
    app: &AppHandle,
    dir: &Path,
    device_id: &str,
    outcome: Result<pairing::Outcome, String>,
) {
    // Persistir (si se fijó) y emitir el resultado ANTES de liberar el guardia: así
    // un pareo nuevo no puede empezar durante la persistencia/emisión, ni el
    // resultado de éste cerrar el diálogo de otro que arrancó en el medio.
    let payload = match outcome {
        Ok(pairing::Outcome::Paired(peer)) => {
            let message = store::add(dir, peer).await.err().map(|e| e.to_string());
            PairingResultPayload {
                device_id: device_id.to_string(),
                // Si falló persistir, el par quedó fijado en memoria pero no en
                // disco: se reporta como error para que la persona reintente.
                status: if message.is_some() { "error" } else { "paired" },
                message,
            }
        }
        Ok(pairing::Outcome::RejectedLocally) => PairingResultPayload {
            device_id: device_id.to_string(),
            status: "rejected_local",
            message: None,
        },
        Ok(pairing::Outcome::RejectedByPeer) => PairingResultPayload {
            device_id: device_id.to_string(),
            status: "rejected_peer",
            message: None,
        },
        Ok(pairing::Outcome::Aborted) => PairingResultPayload {
            device_id: device_id.to_string(),
            status: "aborted",
            message: None,
        },
        Err(error) => PairingResultPayload {
            device_id: device_id.to_string(),
            status: "error",
            message: Some(error),
        },
    };
    let _ = app.emit(PAIRING_RESULT, payload);

    if let Some(state) = app.try_state::<ChannelState>() {
        if let Ok(mut inner) = state.inner.lock() {
            inner.pairing_active = false;
            inner.pending_confirm = None;
        }
    }
}

/// La decisión de la persona sobre el SAS en curso. Falla si no hay un pareo
/// esperando.
#[tauri::command]
fn pair_confirm(state: State<'_, ChannelState>, accept: bool) -> Result<(), String> {
    let tx = {
        let mut inner = state.inner.lock().map_err(|_| "estado envenenado")?;
        inner.pending_confirm.take()
    }
    .ok_or("no hay un pareo esperando confirmación")?;
    tx.send(accept).map_err(|_| "el pareo ya había terminado")?;
    Ok(())
}

/// Los escritorios ya pareados y persistidos.
#[tauri::command]
async fn paired_peers(app: AppHandle) -> Result<Vec<PairedPeer>, String> {
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    Ok(store::load(&dir).await)
}

/// Lo que viaja en el evento [`SYNC_STATUS`].
#[derive(Clone, Serialize)]
struct SyncStatusPayload {
    device_id: String,
    connected: bool,
    /// ¿El escritorio soporta KVM? Sale de la capacidad `Input` que anunció en su
    /// `Hello` (ver [`sync::handshake`]). La interfaz lo usa para habilitar o mostrar
    /// «no disponible» el touchpad. Al desconectar viaja en `false`; la interfaz lo tipa
    /// como opcional (`kvm_available?`) por robustez: si llegara ausente, se trata como
    /// sin KVM, porque sin sesión no hay KVM que ofrecer.
    kvm_available: bool,
}

/// El portapapeles real del teléfono, para que [`sync::run_loop`] sincronice sin
/// conocer Tauri. Envuelve el plugin `clipboard-manager` con el `AppHandle`.
/// `read` trata el portapapeles vacío o ilegible como «nada» (`None`); `write` es
/// de mejor esfuerzo: un fallo del plugin no debe cortar la sesión.
///
/// Límite de plataforma: en Android 10+ el sistema sólo deja leer el portapapeles
/// con la app en primer plano, así que la dirección teléfono→escritorio funciona
/// mientras la app está al frente. El soporte en segundo plano necesitaría un
/// servicio de accesibilidad y queda para un PR siguiente.
struct AppClipboard {
    app: AppHandle,
}

impl sync::Clipboard for AppClipboard {
    fn read(&self) -> Option<sync::ClipItem> {
        self.app
            .clipboard()
            .read_text()
            .ok()
            .filter(|t| !t.is_empty())
            .map(|text| sync::ClipItem {
                text,
                // Limitación del plugin: `clipboard-manager` sólo entrega el texto,
                // no la marca `EXTRA_IS_SENSITIVE` del `ClipDescription` de Android.
                // Leerla de verdad necesita acceso nativo (Kotlin/JNI a
                // `ClipboardManager.getPrimaryClipDescription()`), que excede este
                // cambio y queda para un seguimiento. Hasta cablearlo se informa
                // `false`: la plomería ya está, así que en cuanto el impl devuelva
                // `sensitive: true` el bucle deja de empujar ese ítem al escritorio,
                // sin tocar nada más.
                sensitive: false,
            })
    }
    fn write(&self, text: &str) -> bool {
        self.app.clipboard().write_text(text.to_string()).is_ok()
    }
}

/// Conecta con un escritorio **ya pareado y descubierto** y mantiene viva la sesión
/// (keepalive) hasta que se cae. Es un comando de larga duración: su promesa queda
/// pendiente mientras la sesión está viva y se resuelve al cortarse, así la interfaz
/// sabe cuándo reconectar sin que el backend administre tareas ni estado.
#[tauri::command]
async fn sync_connect(
    app: AppHandle,
    state: State<'_, ChannelState>,
    device_id: String,
) -> Result<(), String> {
    let addr = {
        let inner = state.inner.lock().map_err(|_| "estado envenenado")?;
        inner.peers.get(&device_id).map(|d| d.addr)
    }
    .ok_or("ese escritorio ya no está en la lista")?;

    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    let pinned = store::load(&dir)
        .await
        .into_iter()
        .find(|p| p.device_id == device_id)
        .map(|p| p.fingerprint)
        .ok_or("ese escritorio no está vinculado")?;

    let identity = identity_for(&app, &state).await?;
    let own = PeerInfo {
        device_id: identity.device_id.clone(),
        name: SELF_NAME.to_string(),
        kind: DeviceKind::Phone,
        protocol_version: PROTOCOL_VERSION,
        fingerprint: identity.fingerprint.clone(),
        capabilities: phone_capabilities(),
    };

    // Con tope de tiempo: un escritorio que acepta el TCP pero no completa el TLS no
    // puede dejar el intento colgado (ni a la interfaz esperándolo).
    let session =
        match tokio::time::timeout(CONNECT_TIMEOUT, Session::connect(addr, &identity)).await {
            Ok(result) => result.map_err(|e| e.to_string())?,
            Err(_) => return Err("el escritorio no respondió al conectar".to_string()),
        };
    let peer_fingerprint = session.peer_fingerprint().to_string();
    let (read_half, write_half) = session.split();
    let (in_tx, mut in_rx) = mpsc::channel::<Result<Message, SessionError>>(16);
    let (out_tx, out_rx) = mpsc::channel::<Message>(16);
    // El guard aborta las tareas al volver (termine o falle la sesión), igual que en
    // el pareo: nada queda colgado leyendo de un escritorio callado.
    let _workers = AbortWorkers(
        tauri::async_runtime::spawn(transport::reader_loop(read_half, in_tx)),
        tauri::async_runtime::spawn(transport::writer_loop(write_half, out_rx)),
    );

    // Establecer la sesión (pinning + Hello, con tope de tiempo). Si falla, se vuelve
    // sin avisar «conectado»: la interfaz no muestra un estado falso. Devuelve si el
    // escritorio anunció la capacidad `Input` (soporta KVM), para gatear el touchpad.
    let kvm_available = sync::handshake(&peer_fingerprint, &pinned, &own, &mut in_rx, &out_tx)
        .await
        .map_err(|e| e.to_string())?;

    // Id único de esta sesión: marca su emisor y sus lectores de segunda pantalla para
    // que, al cortarse, se limpien SÓLO sus recursos. Antes, caerse cualquier sesión
    // abortaba todos los lectores y borraba el emisor publicado, que podía ser el de
    // otra sesión todavía viva.
    let session_id = state.next_session.fetch_add(1, Ordering::Relaxed);

    // Se registra el emisor de la sesión para que los comandos de segunda pantalla
    // (`second_screen_start`/`stop`) puedan inyectarle mensajes salientes sin ser
    // dueños del socket. El guard garantiza que, al soltarse —corte ordenado, error, o
    // cancelación/panic de esta future—, se retire el emisor de la tabla, se aborten
    // los lectores de segunda pantalla de esta sesión y se avise «desconectado». Antes
    // esa limpieza era una sentencia al final, que no corría si la future se cancelaba
    // o paniqueaba después de registrar, dejando una entrada stale en `live` (#26).
    //
    // El aviso «conectado» lo emite ahora el propio `register`, bajo el mismo lock de la
    // tabla que la inserción (recién con la sesión establecida, tras el handshake). Antes
    // se emitía acá, antes de registrar y fuera de todo lock: una reconexión del mismo
    // escritorio podía colar su «conectado» entre el «desconectado» de la sesión saliente
    // y su baja de la tabla, dejando la interfaz en «desconectado» con una sesión viva
    // (#28). Serializar los dos avisos bajo el lock de la tabla cierra esa carrera.
    let _session = SessionGuard::register(
        state.sessions.clone(),
        state.screencast.clone(),
        session_id,
        device_id.clone(),
        kvm_available,
        out_tx.clone(),
        Some(app.clone()),
    );

    // El sumidero de la segunda pantalla: al llegar un ofrecimiento abre el
    // side-stream contra la misma IP del escritorio y el `payload_port` ofrecido,
    // con la misma identidad y el mismo pinning que la sesión de control, y empuja
    // cada JPEG al webview. Comparte el registro de flujos con el estado para poder
    // cortarlos desde un comando, y lleva el id de sesión y su emisor para marcar sus
    // lectores y poder pedirle al escritorio que corte una oferta tardía.
    let screencast = SessionScreencast {
        app: app.clone(),
        session: session_id,
        peer_ip: addr.ip(),
        identity: identity.clone(),
        pinned: pinned.clone(),
        out: out_tx.clone(),
        manager: state.screencast.clone(),
    };

    // El interruptor del usuario: el bucle lo consulta en vivo. Se sembró desde las
    // preferencias persistidas una sola vez al arrancar (ver `init`) y lo mantiene al
    // día `set_clipboard_sync_enabled`; acá sólo se toma la referencia compartida. No
    // se vuelve a leer del disco al conectar, para no pisar con un valor viejo un
    // cambio que la persona haya hecho en el ínterin.
    let clipboard_enabled = state.clipboard_enabled.clone();
    let clipboard = AppClipboard { app: app.clone() };
    let result = sync::run_loop(
        &mut in_rx,
        &out_tx,
        &clipboard,
        &clipboard_enabled,
        &screencast,
    )
    .await;

    // La sesión se cayó (o `run_loop` volvió): `_session` se suelta al salir de alcance
    // —acá o en una cancelación/panic— y su `Drop` hace toda la limpieza: retira el
    // emisor de la tabla, aborta SÓLO los recursos de segunda pantalla de ESTA sesión
    // avisando «inactivo» de cada uno, y emite «desconectado». Los de otra sesión viva
    // quedan intactos.
    result.map_err(|e| e.to_string())
}

// ── Control del puntero (touchpad) ───────────────────────────────────────────

/// Un evento de puntero del touchpad, tal como lo manda la interfaz. Es un subconjunto
/// del contrato `InputEvent`: el teclado queda para un segundo corte, así que no se
/// puede mandar por acá.
// Los nombres de variante comparten el prefijo `Pointer` a propósito: espejan los tags
// serde `pointer_*` del contrato con la interfaz. Sacarles el prefijo rompería ese
// contrato, así que se silencia el lint que lo propondría.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum PointerInput {
    PointerMotion {
        dx: i32,
        dy: i32,
    },
    PointerButton {
        button: PointerButton,
        pressed: bool,
    },
    PointerScroll {
        dx: i32,
        dy: i32,
    },
}

impl From<PointerInput> for InputEvent {
    fn from(p: PointerInput) -> Self {
        match p {
            PointerInput::PointerMotion { dx, dy } => InputEvent::PointerMotion { dx, dy },
            PointerInput::PointerButton { button, pressed } => {
                InputEvent::PointerButton { button, pressed }
            }
            PointerInput::PointerScroll { dx, dy } => InputEvent::PointerScroll { dx, dy },
        }
    }
}

/// Manda un lote de eventos de puntero al escritorio por la sesión pareada viva. El
/// lote entra entero o no entra (un clic no se parte). Falla con un código estable:
/// `no_session` si no hay sesión (la interfaz avisa «sin conexión») o `dropped` si
/// la cola está llena (se descarta sin esperar y la interfaz lo ignora).
#[tauri::command]
fn send_input(state: State<'_, ChannelState>, events: Vec<PointerInput>) -> Result<(), String> {
    send_input_batch(&state, events)
}

/// El cuerpo de `send_input`, sin el envoltorio de Tauri para poder probarlo.
fn send_input_batch(state: &ChannelState, events: Vec<PointerInput>) -> Result<(), String> {
    // El destino es la sesión viva de la tabla —la actual si su canal sigue abierto, si
    // no la de mayor id que lo tenga—, así el touchpad sigue andando mientras quede
    // alguna sesión viva y una que se cae no se lleva el destino de otra. Se usa
    // `current_live` (no `current`) para saltear un emisor ya cerrado cuyo `remove`
    // todavía no corrió: si no, el touchpad tiraría a un canal muerto y daría `Dropped`
    // habiendo otra sesión en pie. Se recupera un candado envenenado (`into_inner`)
    // porque es un camino caliente: un envenenamiento transitorio no debe dejar el
    // touchpad muerto. Se clona el emisor y se suelta el candado antes de encolar (sin
    // `.await` con el candado tomado).
    let current = state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current_live();
    match current {
        Some((_, tx)) => try_send_inputs(&tx, events.into_iter().map(InputEvent::from).collect())
            .map_err(|e| e.code().to_string()),
        None => Err(InputError::NoSession.code().to_string()),
    }
}

// ── Segunda pantalla ───────────────────────────────────────────────────────────

/// Lo que viaja en el evento [`SECOND_SCREEN_FRAME`]: un marco listo para pintar.
#[derive(Clone, Serialize)]
pub(crate) struct ScreencastFramePayload {
    /// El id del flujo, para que la capa Vue sepa a qué display pertenece.
    id: String,
    /// `data:image/jpeg;base64,…`, directo al `src` de un `<img>`.
    data_url: String,
}

/// Lo que viaja en el evento [`SECOND_SCREEN_STATE`]: cambió el estado de un flujo.
#[derive(Clone, Serialize)]
pub(crate) struct ScreencastStatePayload {
    /// A qué se refiere el evento: el id del flujo (lo asigna el escritorio) una vez
    /// que arrancó —el mismo que trae cada marco y el que se pasa a
    /// `second_screen_stop` para cortarlo— o, cuando el pedido falla antes de arrancar
    /// (no llegó oferta, se cayó la sesión), el `request_id` del pedido.
    id: String,
    /// El `request_id` del pedido que originó el flujo, cuando se conoce, para que el
    /// front pueda confirmar que un `active` es el de SU pedido e ignorar uno tardío
    /// de un pedido ya cancelado. `None` en cortes iniciados por el escritorio.
    request_id: Option<String>,
    /// `true` cuando el flujo arrancó y llegan marcos; `false` al cortarse o fallar.
    active: bool,
    /// El motivo cuando se cortó por un error (códec no soportado, caída del
    /// side-stream, falta de marcos); `None` en un corte ordenado.
    message: Option<String>,
}

/// Una sesión de sincronización viva: su emisor saliente y el `device_id` del
/// escritorio con el que está. El `device_id` se guarda para que la tabla sepa
/// cuántas sesiones hay de un mismo escritorio: una recarga del webview puede dejar
/// dos sesiones vivas del mismo `device_id`, y el estado «desconectado» no se debe
/// avisar hasta que caiga la última (ver [`SessionTable::remove`]).
struct LiveSession {
    out: mpsc::Sender<Message>,
    device_id: String,
}

/// Las sesiones de sincronización vivas y cuál es la actual, con su emisor saliente.
/// Los comandos de segunda pantalla toman el emisor de la sesión actual para pedir o
/// cortar un flujo. Reemplaza al slot único de emisor: al caerse una sesión se
/// remueve SÓLO la suya, y si era la actual se elige otra viva en vez de dejar el
/// canal sin destino mientras quede alguna en pie. Se comparte por [`ChannelState`].
///
/// Además es **consciente del `device_id`**: lleva cuántas sesiones vivas hay por
/// escritorio para no avisar «desconectado» mientras quede otra del mismo escritorio
/// (#28).
#[derive(Default)]
pub(crate) struct SessionTable {
    live: HashMap<SessionId, LiveSession>,
    current: Option<SessionId>,
}

impl SessionTable {
    /// Anota una sesión viva —con el escritorio al que pertenece— y la deja como
    /// actual: la última en conectar es el destino por omisión de la segunda pantalla.
    fn register(&mut self, id: SessionId, device_id: String, out: mpsc::Sender<Message>) {
        self.live.insert(id, LiveSession { out, device_id });
        self.current = Some(id);
    }

    /// Remueve una sesión que se cayó. Si era la actual, elige la viva más reciente
    /// (el `SessionId` mayor) para no dejar los comandos sin destino mientras quede
    /// alguna en pie, de forma determinística: la última en conectar, no una cualquiera
    /// del orden arbitrario del `HashMap`. «Id mayor = más reciente» vale porque los ids
    /// los entrega `next_session` de forma monótona, en el orden en que las sesiones
    /// arrancan a conectar.
    ///
    /// Devuelve `true` cuando con esta baja el conteo de sesiones vivas del mismo
    /// `device_id` llegó a cero —el escritorio quedó realmente desconectado— y `false`
    /// si queda otra sesión suya viva (o si la sesión no estaba en la tabla). El guard
    /// usa ese veredicto para emitir `connected: false` SÓLO cuando el escritorio ya no
    /// tiene ninguna sesión, y no cuando se cae una de dos del mismo escritorio (#28).
    fn remove(&mut self, id: SessionId) -> bool {
        match self.live.remove(&id) {
            Some(gone) => {
                if self.current == Some(id) {
                    self.current = self.live.keys().max().copied();
                }
                !self.live.values().any(|s| s.device_id == gone.device_id)
            }
            None => false,
        }
    }

    /// La sesión actual y un clon de su emisor, si hay alguna viva.
    fn current(&self) -> Option<(SessionId, mpsc::Sender<Message>)> {
        let id = self.current?;
        self.live.get(&id).map(|s| (id, s.out.clone()))
    }

    /// El emisor de una sesión concreta, si sigue viva. Lo usa `second_screen_stop`
    /// para rutear el `ScreencastStop` al escritorio DUEÑO del flujo —el que lo está
    /// transmitiendo—, no a la sesión «actual»: con dos escritorios pareados la actual
    /// puede no ser la que abrió el flujo, y mandarle el corte a ella dejaría al dueño
    /// transmitiendo y, si hay colisión de id, cortaría el flujo equivocado (#18).
    fn sender_for(&self, id: SessionId) -> Option<mpsc::Sender<Message>> {
        self.live.get(&id).map(|s| s.out.clone())
    }

    /// Como `current`, pero saltea un emisor ya cerrado: si la sesión actual sigue con
    /// su canal abierto la devuelve; si no, elige la viva de mayor id cuyo emisor siga
    /// abierto. Es para el camino de envío del touchpad: el writer de la sesión actual
    /// puede salir y dejar su canal cerrado antes de que `remove` corra (hasta el
    /// próximo keepalive de `run_loop`), y encolar ahí daría `Dropped` habiendo otra
    /// sesión viva. No muta `current` (eso es tarea de `remove`): sólo elige destino.
    // NOTA(#25): la selección es ciega a la capacidad Input. Con dos escritorios
    // conectados (uno con KVM, otro sin), puede elegir el escritorio sin Input, que
    // rechaza la entrada (la UI ofrece el touchpad porque alguna sesión tiene KVM). El
    // ruteo capability-aware / la selección explícita de escritorio se trackean en #25.
    fn current_live(&self) -> Option<(SessionId, mpsc::Sender<Message>)> {
        if let Some((id, out)) = self.current() {
            if !out.is_closed() {
                return Some((id, out));
            }
        }
        self.live
            .iter()
            .filter(|(_, s)| !s.out.is_closed())
            .max_by_key(|(id, _)| **id)
            .map(|(id, s)| (*id, s.out.clone()))
    }
}

/// Dueño del ciclo de vida de una sesión de sincronización en la [`SessionTable`].
/// Registra el emisor de la sesión al construirse y, al soltarse, retira su entrada
/// de la tabla, aborta sus lectores de segunda pantalla y avisa «desconectado» a la
/// interfaz —**pase lo que pase** con la future de `sync_connect`: corte ordenado,
/// error, o cancelación/panic entre `register` y el final—.
///
/// Antes esa limpieza era una sentencia al final de `sync_connect`, que no corría si
/// la future se cancelaba o paniqueaba después de `register`, dejando una entrada
/// *stale* en `live` (y lectores de segunda pantalla huérfanos). Un `Drop` la vuelve
/// cancel-safe, y cubre por igual a los tres consumidores de la tabla —touchpad,
/// segunda pantalla y screencast— que comparten esta misma propiedad del ciclo de
/// vida. Ancla: #26.
struct SessionGuard {
    sessions: Arc<Mutex<SessionTable>>,
    screencast: Arc<ScreencastManager>,
    id: SessionId,
    /// El escritorio de esta sesión. Va en el guard —no sólo en `notify`— para que la
    /// tabla lo registre y sepa contar sesiones por escritorio incluso en las pruebas,
    /// que corren con `notify: None`.
    device_id: String,
    /// El `AppHandle` con el que avisarle a la interfaz al soltarse (el evento
    /// [`SYNC_STATUS`] «desconectado» y los de segunda pantalla). `None` en las pruebas,
    /// que ejercen sólo la limpieza de las estructuras (el núcleo del bug) sin una app.
    notify: Option<AppHandle>,
}

impl SessionGuard {
    /// Anota el emisor de la sesión en la tabla —con su `device_id`— y devuelve el guard
    /// que la limpiará al salir de alcance. El candado envenenado se saltea igual que en
    /// el resto del canal: la sesión simplemente no se publica.
    ///
    /// Avisa «conectado» a la interfaz **bajo el mismo lock de la tabla** que la
    /// inserción, para que el estado conectado/desconectado quede serializado con las
    /// altas y bajas: una reconexión del mismo escritorio no puede intercalar su
    /// «conectado» con el «desconectado» de la sesión saliente (#28).
    fn register(
        sessions: Arc<Mutex<SessionTable>>,
        screencast: Arc<ScreencastManager>,
        id: SessionId,
        device_id: String,
        kvm_available: bool,
        out: mpsc::Sender<Message>,
        notify: Option<AppHandle>,
    ) -> Self {
        if let Ok(mut table) = sessions.lock() {
            table.register(id, device_id.clone(), out);
            if let Some(app) = &notify {
                let _ = app.emit(
                    SYNC_STATUS,
                    SyncStatusPayload {
                        device_id: device_id.clone(),
                        connected: true,
                        // Si el escritorio anunció la capacidad `Input`, la interfaz
                        // habilita el touchpad; si no, lo muestra «no disponible».
                        kvm_available,
                    },
                );
            }
        }
        SessionGuard {
            sessions,
            screencast,
            id,
            device_id,
            notify,
        }
    }

    /// Avisa «desconectado» a la interfaz, si hay con qué. Lo llama el `Drop` cuando la
    /// baja de esta sesión dejó al escritorio sin ninguna viva.
    fn emit_disconnected(&self) {
        if let Some(app) = &self.notify {
            let _ = app.emit(
                SYNC_STATUS,
                SyncStatusPayload {
                    device_id: self.device_id.clone(),
                    connected: false,
                    // Sin sesión no hay KVM: la interfaz esconde el touchpad al desconectar.
                    kvm_available: false,
                },
            );
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        // Limpiar SÓLO los recursos de segunda pantalla de ESTA sesión —sus lectores
        // abiertos y sus pedidos armados que nunca recibieron oferta— y avisar
        // «inactivo» por cada uno para que el webview no se quede con el último cuadro
        // congelado ni esperando para siempre un arranque que ya no llega. Los de otra
        // sesión viva quedan intactos.
        let cleanup = self.screencast.abort_session(self.id);
        if let Some(app) = &self.notify {
            for id in cleanup.streams {
                emit_state(
                    app,
                    &id,
                    None,
                    false,
                    Some("la sesión con el escritorio se cortó".to_string()),
                );
            }
            for request_id in cleanup.requests {
                emit_state(
                    app,
                    &request_id,
                    Some(&request_id),
                    false,
                    Some("la sesión con el escritorio se cortó".to_string()),
                );
            }
        }
        // Retirar el emisor de la tabla y, si con esta baja el escritorio quedó sin
        // ninguna sesión viva, avisar «desconectado» **bajo el mismo lock** que la baja.
        // Serializar el aviso con la mutación de la tabla cierra la carrera con una
        // reconexión del mismo escritorio: ésta emite «conectado» también bajo el lock, al
        // registrarse, así que los dos avisos no pueden intercalarse —gane quien gane el
        // lock, el estado final coincide con las sesiones vivas— (#28). Sólo se avisa
        // cuando no quedó otra viva del mismo `device_id`: tras una recarga del webview
        // pueden coexistir dos sesiones de un escritorio, y la caída de una no debe
        // marcarlo desconectado mientras la otra siga en pie. El lock de la tabla se toma
        // y se suelta aparte del de screencast (más arriba): no se anidan.
        match self.sessions.lock() {
            Ok(mut table) => {
                if table.remove(self.id) {
                    self.emit_disconnected();
                }
            }
            // Candado envenenado: no se pudo consultar la tabla. Se avisa igual
            // «desconectado» para no dejar la interfaz pegada en «conectado».
            Err(_) => self.emit_disconnected(),
        }
    }
}

/// Los recursos de segunda pantalla que dejó una sesión que se cayó, para que
/// `sync_connect` emita su estado «inactivo»: los flujos abiertos que se abortaron
/// (por su id de flujo) y los pedidos armados que nunca recibieron oferta (por su
/// `request_id`). Si no se avisara, el webview se quedaría con el último cuadro
/// congelado o esperando para siempre un arranque que ya no llega.
struct SessionCleanup {
    streams: Vec<String>,
    requests: Vec<String>,
}

/// El lector de un flujo abierto: su `JoinHandle` y el `request_id` del pedido que lo
/// originó, para que `second_screen_stop(request_id)` lo aborte aunque el mapa lo
/// indexe por su id de flujo (el único id que el front conserva cuando el pedido ya
/// venció). La sesión que lo abrió es la primera mitad de su clave en `streams`
/// —`(SessionId, id de flujo)`—, así que cortar o limpiar sólo los de una sesión es
/// mirar la clave, no un campo.
struct StreamReader {
    handle: tauri::async_runtime::JoinHandle<()>,
    request_id: String,
}

/// Le pide al escritorio que corte un flujo que no vamos a leer (oferta tardía,
/// códec no soportado, o el pedido se desarmó mientras el lector arrancaba). Es NO
/// BLOQUEANTE y mejor esfuerzo: un `try_send` que no arma una tarea ni espera lugar
/// en el canal, así una ráfaga de ofertas espurias de un par pareado no genera tareas
/// sin límite ni puede fijar recursos compartidos esperando un canal con
/// backpressure. Si el canal está lleno se descarta el aviso —la oferta era espuria
/// igual, y el escritorio corta solo por su propio tope entre marcos— (#18).
fn reject_unwanted_offer(out: &mpsc::Sender<Message>, id: String) {
    let _ = out.try_send(Message::ScreencastStop { id });
}

/// El registro de la segunda pantalla: los flujos abiertos y los pedidos de arranque
/// armados que todavía no recibieron su oferta. Lo comparten (vía `Arc` en
/// [`ChannelState`]) el sumidero que corre en el bucle y los comandos.
#[derive(Default)]
pub(crate) struct ScreencastManager {
    inner: Mutex<ScreencastState>,
}

#[derive(Default)]
struct ScreencastState {
    /// Lectores de side-stream abiertos, clavados por `(sesión, id de flujo)`: el id de
    /// flujo lo asigna el escritorio en su `ScreencastOffer`, así que por sí solo no es
    /// único entre escritorios pareados (dos pueden asignar el mismo). La sesión en la
    /// clave acota cada lector a su dueño: un `register`, un corte o una limpieza de una
    /// sesión nunca tocan el lector de otra que comparta el id (#18).
    streams: HashMap<(SessionId, String), StreamReader>,
    /// Pedidos de arranque armados pero sin oferta todavía, por `request_id` (lo
    /// genera el front), con la sesión a la que se le mandó el pedido. Una oferta que
    /// llega sin un pedido armado es tardía —el pedido se canceló— y se descarta.
    armed: HashMap<String, SessionId>,
}

impl ScreencastManager {
    /// Consume el pedido armado de `session` identificado por `request_id` y, bajo el
    /// MISMO lock, anota el lector del flujo que abrió, clavado por `(session, id de
    /// flujo)`. Devuelve `true` si el pedido seguía armado (handoff exitoso); `false`
    /// si ya no estaba —`second_screen_stop` lo desarmó mientras el lector arrancaba—,
    /// en cuyo caso aborta el lector naciente y no anota nada, para no dejar un lector
    /// huérfano que el corte ya no alcanza. Consumir y anotar en un solo lock cierra la
    /// ventana entre ambos: en todo instante el pedido está armado (y el corte lo
    /// desarma) o su lector está anotado (y el corte lo aborta por su `request_id`). Si
    /// ya había un lector de ESTA sesión con ese id de flujo (un reofrecimiento), se
    /// aborta el viejo antes de reemplazarlo: nunca quedan dos leyendo el mismo. Un
    /// reofrecimiento de OTRA sesión con el mismo id de flujo cae en otra clave y no
    /// toca este lector (#18).
    fn register_armed(
        &self,
        request_id: &str,
        session: SessionId,
        stream_id: String,
        handle: tauri::async_runtime::JoinHandle<()>,
    ) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.armed.remove(request_id).is_none() {
            handle.abort();
            return false;
        }
        if let Some(old) = st.streams.insert(
            (session, stream_id),
            StreamReader {
                handle,
                request_id: request_id.to_string(),
            },
        ) {
            old.handle.abort();
        }
        true
    }

    /// Saca del mapa el lector de un flujo de `session` que terminó solo (EOF o error),
    /// sin abortarlo: lo llama la propia tarea al salir, para no dejar `JoinHandle`
    /// muertos acumulándose. Un lector abortado no llega acá (abort cancela la tarea
    /// antes de su cola), así que esto sólo corre para cierres naturales. Va clavado por
    /// `(session, id)`: sólo retira el lector de la sesión que lo abrió.
    fn finish(&self, session: SessionId, id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .streams
            .remove(&(session, id.to_string()));
    }

    /// Aborta un lector cortado desde el FRONT local por `key`, lo busque en la sesión
    /// que lo busque. `key` puede ser el id de flujo —lo conoce el front cuando el flujo
    /// llegó a `active`— o el `request_id` del pedido que lo abrió: cuando la oferta se
    /// consumió después de que el front venció el pedido, el lector quedó anotado por su
    /// id de flujo y el `request_id` es el único id que el front conserva para cortarlo.
    /// Devuelve `(sesión dueña, id de flujo real)` para que el llamador rutee el
    /// `ScreencastStop` al escritorio que lo transmite —no a la sesión «actual»—, o
    /// `None` si no había ninguno. Prefiere el calce exacto por id de flujo antes que
    /// por `request_id`, como el corte dirigido. El front es de confianza (es la propia
    /// UI del teléfono) y no lleva la sesión, por eso busca en todas; el corte DIRIGIDO
    /// por el escritorio, en cambio, va acotado a su dueño en [`Self::abort_owned`].
    fn abort(&self, key: &str) -> Option<(SessionId, String)> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let found = st
            .streams
            .keys()
            .find(|(_, id)| id == key)
            .cloned()
            .or_else(|| {
                st.streams
                    .iter()
                    .find(|(_, r)| r.request_id == key)
                    .map(|(k, _)| k.clone())
            })?;
        let reader = st.streams.remove(&found)?;
        reader.handle.abort();
        Some(found)
    }

    /// Aborta un lector de `session` cortado por el ESCRITORIO (`ScreencastStop{id}`),
    /// acotado a su dueño: un corte de una sesión jamás alcanza el lector de otra que
    /// comparta el id de flujo —una colisión de id entre dos escritorios pareados, o un
    /// segundo escritorio que manda un `Stop` adivinando el id del primero, ya no corta
    /// nada ajeno— (#18). `key` es el id de flujo que asignó el escritorio; por simetría
    /// con [`Self::abort`] también se resuelve como `request_id`, siempre dentro de la
    /// sesión. Devuelve el id de flujo real que cortó, o `None` si esta sesión no tenía
    /// ninguno con ese id.
    fn abort_owned(&self, session: SessionId, key: &str) -> Option<String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let full = (session, key.to_string());
        let found = if st.streams.contains_key(&full) {
            full
        } else {
            st.streams
                .iter()
                .find(|((s, _), r)| *s == session && r.request_id == key)
                .map(|(k, _)| k.clone())?
        };
        let reader = st.streams.remove(&found)?;
        reader.handle.abort();
        Some(found.1)
    }

    /// Arma un pedido de arranque para una sesión: lo registra para reconocer la
    /// oferta que llegue después. Lo llama `second_screen_start` antes de mandar el
    /// `ScreencastRequest`.
    fn arm(&self, request_id: String, session: SessionId) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .armed
            .insert(request_id, session);
    }

    /// Cancela un pedido armado. Devuelve la sesión a la que estaba armado si lo había
    /// —para rutearle a ESE escritorio el corte de un pedido todavía sin oferta—, o
    /// `None` si no estaba armado. Tras esto, la oferta tardía que llegue se descartará
    /// por no estar armada.
    fn disarm(&self, request_id: &str) -> Option<SessionId> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .armed
            .remove(request_id)
    }

    /// Busca el `request_id` del pedido armado de una sesión SIN consumirlo, para que
    /// el sumidero conozca el pedido antes de arrancar el lector y lo consuma recién al
    /// anotarlo —atómicamente, en [`ScreencastManager::register_armed`]—. `None` si no
    /// hay pedido armado: la oferta es tardía (el pedido se canceló) y el llamador la
    /// descarta.
    fn peek_armed(&self, session: SessionId) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .armed
            .iter()
            .find(|(_, &s)| s == session)
            .map(|(k, _)| k.clone())
    }

    /// Resuelve a QUÉ pedido armado de `session` responde una oferta, SIN consumirlo
    /// (lo consume [`Self::register_armed`] al anotar el lector, bajo el mismo lock).
    ///
    /// - `offered = Some(rid)`: el escritorio eco el `request_id` de nuestro pedido.
    ///   Devuelve `Some(rid)` sólo si ese pedido sigue armado PARA ESTA sesión; `None`
    ///   si ya no está (se canceló) o quedó armado a otra sesión. Así, con dos pedidos
    ///   armados de la misma sesión, cada oferta se casa con el SUYO —y no con un
    ///   armado cualquiera del mapa, como hacía [`Self::peek_armed`]—.
    /// - `offered = None`: un escritorio viejo (anterior al eco) no identifica el
    ///   pedido; se cae al apareo por sesión ([`Self::peek_armed`]), el comportamiento
    ///   de antes. Con un solo pedido armado por sesión —el caso normal— coincide con
    ///   el calce exacto, así que el escritorio viejo sigue andando.
    fn peek_matching(&self, session: SessionId, offered: Option<&str>) -> Option<String> {
        match offered {
            Some(rid) => {
                let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                (st.armed.get(rid) == Some(&session)).then(|| rid.to_string())
            }
            None => self.peek_armed(session),
        }
    }

    /// Limpia los recursos de una sesión que se cayó: aborta sus lectores que sigan
    /// vivos y descarta sus pedidos armados. Devuelve los ids para que el llamador
    /// emita «inactivo» de cada uno. Los lectores que ya habían terminado solos no se
    /// reportan —su estado ya se emitió al cerrarse— ni se abortan. Los de OTRAS
    /// sesiones quedan intactos.
    fn abort_session(&self, session: SessionId) -> SessionCleanup {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let owned: Vec<String> = st
            .streams
            .keys()
            .filter(|(s, _)| *s == session)
            .map(|(_, id)| id.clone())
            .collect();
        let mut streams = Vec::new();
        for id in owned {
            if let Some(reader) = st.streams.remove(&(session, id.clone())) {
                if !reader.handle.inner().is_finished() {
                    reader.handle.abort();
                    streams.push(id);
                }
            }
        }
        let requests: Vec<String> = st
            .armed
            .iter()
            .filter(|(_, &s)| s == session)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &requests {
            st.armed.remove(key);
        }
        SessionCleanup { streams, requests }
    }
}

/// El sumidero de segunda pantalla de una sesión viva. Lleva lo que hace falta para
/// abrir el side-stream (IP del escritorio, identidad TLS, huella fijada) y el
/// `AppHandle` para emitir al webview. Vive en `sync_connect` mientras la sesión
/// está en pie y lo invoca el bucle de sincronización.
struct SessionScreencast {
    app: AppHandle,
    session: SessionId,
    peer_ip: IpAddr,
    identity: Arc<Identity>,
    pinned: String,
    out: mpsc::Sender<Message>,
    manager: Arc<ScreencastManager>,
}

impl ScreencastSink for SessionScreencast {
    fn start(&self, stream: ScreencastStream) {
        // ¿Esta oferta responde a un pedido armado de esta sesión? Si no, es tardía
        // —el pedido se canceló tras un timeout— y se descarta sin abrir el flujo: se
        // le pide al escritorio que corte, en vez de pintar algo que la persona ya no
        // espera. El `request_id` recuperado se arrastra a los eventos para que el
        // front confirme que el flujo es el de SU pedido. Si la oferta trae el
        // `request_id` que el escritorio eco de nuestro pedido, se casa con ESE pedido
        // armado (no con uno cualquiera de la sesión): con dos pedidos armados a la vez,
        // cada oferta abre el flujo de su propio pedido.
        let request_id = match self
            .manager
            .peek_matching(self.session, stream.request_id.as_deref())
        {
            Some(request_id) => request_id,
            None => {
                reject_unwanted_offer(&self.out, stream.id);
                return;
            }
        };
        // En este corte sólo MJPEG: cada marco es un JPEG que la capa Vue pinta en un
        // `<img>`. Otro códec se informa como no soportado en vez de abrir un flujo
        // que no se podría mostrar (el enum tiene H264 reservado para más adelante).
        if stream.codec != ScreencastCodec::Mjpeg {
            // No se abrirá flujo para este pedido: se consume el pedido armado (el
            // `peek` no lo sacó) para no dejarlo colgado esperando una oferta válida.
            self.manager.disarm(&request_id);
            emit_state(
                &self.app,
                &stream.id,
                Some(&request_id),
                false,
                Some(format!("códec no soportado: {}", stream.codec.as_str())),
            );
            return;
        }
        let side_addr = SocketAddr::new(self.peer_ip, stream.payload_port);
        let app = self.app.clone();
        let identity = self.identity.clone();
        let pinned = self.pinned.clone();
        let id = stream.id.clone();
        let request_id_task = request_id.clone();
        let manager = self.manager.clone();
        let session = self.session;
        // Se lee en una tarea aparte para no bloquear el bucle de sincronización.
        let handle = tauri::async_runtime::spawn(async move {
            let outcome =
                receive_stream(&app, side_addr, &identity, &pinned, &id, &request_id_task).await;
            // Cierre del flujo: EOF limpio (`Ok`) o un motivo. En los dos casos se
            // avisa «inactivo» para que la interfaz oculte el display.
            emit_state(&app, &id, Some(&request_id_task), false, outcome.err());
            // Y se saca del registro —por `(session, id)`— para no dejar el `JoinHandle`
            // muerto. Un abort no llega acá (cancela la tarea antes de esta línea), así
            // que sólo los cierres naturales se auto-remueven.
            manager.finish(session, &id);
        });
        // Consumir el pedido armado y anotar el lector en un solo lock. Si el front
        // venció el pedido y `second_screen_stop` lo desarmó mientras el lector
        // arrancaba, `register_armed` ya abortó el lector naciente: se le pide al
        // escritorio que corte el flujo y se sale, para no dejarlo transmitiendo una
        // pantalla que el teléfono descartó.
        if !self
            .manager
            .register_armed(&request_id, self.session, stream.id.clone(), handle)
        {
            reject_unwanted_offer(&self.out, stream.id);
        }
    }

    fn stop(&self, id: &str) {
        // Lo cortó el escritorio (`ScreencastStop`): se aborta el lector —que no
        // correrá su cierre— y se avisa «inactivo» acá. El corte va ACOTADO a esta
        // sesión (`abort_owned`): un `Stop` de un escritorio nunca alcanza el lector de
        // otra sesión que comparta el id de flujo —colisión de id o un segundo
        // escritorio adivinando el id del primero— (#18). El escritorio manda su id de
        // flujo, así que el abort lo encuentra directo dentro de su sesión. Sólo se
        // avisa «inactivo» si ESTA sesión era dueña del flujo: un `Stop` para un id que
        // sólo tiene OTRA sesión devuelve `None` y no debe ocultarle el display al dueño
        // real —su lector sigue vivo— (#18).
        if self.manager.abort_owned(self.session, id).is_some() {
            emit_state(&self.app, id, None, false, None);
        }
    }
}

/// Abre el side-stream, verifica el pinning y bombea los marcos al webview hasta que
/// el escritorio cierra el flujo. `Ok` es un cierre limpio (EOF); el error es el
/// motivo del corte.
async fn receive_stream(
    app: &AppHandle,
    side_addr: SocketAddr,
    identity: &Identity,
    pinned: &str,
    id: &str,
    request_id: &str,
) -> Result<(), String> {
    // Con tope de tiempo, igual que la sesión de control: un escritorio que acepta el
    // TCP pero no completa el TLS no puede dejar el intento colgado (y con él el
    // estado `starting` en el webview para siempre).
    let session = match tokio::time::timeout(CONNECT_TIMEOUT, Session::connect(side_addr, identity))
        .await
    {
        Ok(result) => result.map_err(|e| e.to_string())?,
        Err(_) => return Err("el escritorio no respondió al abrir la segunda pantalla".to_string()),
    };
    // El side-stream tiene que presentar el MISMO certificado fijado al parear: es el
    // mismo escritorio. Si no, se abandona (igual que en la sesión de control).
    if evaluate_peer_cert(session.peer_fingerprint(), Some(pinned)) != TrustDecision::Trusted {
        return Err("el certificado del side-stream no es el del par fijado".to_string());
    }
    let (mut read_half, _write_half) = session.split();
    // `active=true` se emite recién con el PRIMER marco completo, no al conectar: un
    // escritorio que completa el TLS pero no manda ningún JPEG no deja el overlay en
    // blanco para siempre. `pump_stream` corta por falta de marcos (tope entre marcos
    // completos) y el llamador avisa «inactivo»; el stop manual aborta la tarea igual.
    let mut announced = false;
    screencast::pump_stream(&mut read_half, |frame| {
        if !announced {
            announced = true;
            emit_state(app, id, Some(request_id), true, None);
        }
        emit_frame(app, id, frame);
    })
    .await
    .map_err(|e| e.to_string())
}

/// Emite un marco al webview como data-URL base64. Mejor esfuerzo: un fallo de
/// emisión no corta el flujo.
fn emit_frame(app: &AppHandle, id: &str, jpeg: &[u8]) {
    let data_url = format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(jpeg)
    );
    let _ = app.emit(
        SECOND_SCREEN_FRAME,
        ScreencastFramePayload {
            id: id.to_string(),
            data_url,
        },
    );
}

/// Emite el cambio de estado de un flujo al webview. `request_id` se incluye cuando
/// se conoce el pedido que originó el flujo, para que el front correlacione.
fn emit_state(
    app: &AppHandle,
    id: &str,
    request_id: Option<&str>,
    active: bool,
    message: Option<String>,
) {
    let _ = app.emit(
        SECOND_SCREEN_STATE,
        ScreencastStatePayload {
            id: id.to_string(),
            request_id: request_id.map(|r| r.to_string()),
            active,
            message,
        },
    );
}

/// Pide una segunda pantalla al escritorio con la geometría del teléfono (la capa
/// Vue, que conoce el tamaño del display, la pasa). El front genera un `request_id`
/// para identificar SU pedido: se arma con él antes de mandar el `ScreencastRequest`
/// por la sesión actual, así la oferta que llegue después se reconoce como respuesta
/// a este pedido (y una oferta tardía de un pedido cancelado se descarta). El
/// escritorio contesta con un `ScreencastOffer` que el bucle convierte en un flujo
/// (eventos [`SECOND_SCREEN_STATE`]/[`SECOND_SCREEN_FRAME`]). Falla si no hay una
/// sesión activa.
#[tauri::command]
async fn second_screen_start(
    state: State<'_, ChannelState>,
    request_id: String,
    width: u32,
    height: u32,
    refresh_mhz: u32,
    density: u32,
) -> Result<(), String> {
    let (session_id, out) = {
        let table = state.sessions.lock().map_err(|_| "estado envenenado")?;
        table.current()
    }
    .ok_or("no hay una sesión activa con un escritorio")?;
    // Armar ANTES de mandar: si la oferta vuelve enseguida, el sumidero ya la
    // reconoce como respuesta a este pedido.
    state.screencast.arm(request_id.clone(), session_id);
    if out
        .send(Message::ScreencastRequest(ScreencastRequest {
            request_id: request_id.clone(),
            width,
            height,
            refresh_mhz,
            density,
        }))
        .await
        .is_err()
    {
        // La sesión se cerró entre medio: se desarma para no dejar el pedido colgado.
        state.screencast.disarm(&request_id);
        return Err("la sesión se cerró antes de pedir la segunda pantalla".to_string());
    }
    Ok(())
}

/// Corta la segunda pantalla identificada por `id`. El `id` puede ser el id de flujo
/// de un `active` (corta el flujo abierto) o el `request_id` de un pedido todavía sin
/// oferta (lo cancela, para que una oferta tardía se descarte al llegar). Aborta el
/// lector local y desarma el pedido ya, y le avisa al escritorio (mejor esfuerzo) que
/// deje de transmitir. No espera el eco del escritorio.
#[tauri::command]
async fn second_screen_stop(
    app: AppHandle,
    state: State<'_, ChannelState>,
    id: String,
) -> Result<(), String> {
    // Cancelar un pedido pendiente con este id (si lo es) y cortar un flujo abierto
    // con este id (si lo es): se intentan los dos, son no-ops si no aplican. `disarm`
    // devuelve la sesión a la que el pedido estaba armado; `abort` resuelve `id` como id
    // de flujo o como `request_id` de una oferta ya consumida y devuelve el DUEÑO del
    // flujo y su id de flujo real.
    let armed_session = state.screencast.disarm(&id);
    let aborted = state.screencast.abort(&id);
    // Para avisarle al escritorio hay que usar el id de flujo real: el escritorio no
    // conoce el `request_id`. Si se cortó un flujo, se usa su id; si no (pedido sin
    // oferta), se usa el `id` tal cual —el escritorio lo ignora y una oferta tardía se
    // descarta al llegar—.
    let stop_id = aborted
        .as_ref()
        .map(|(_, s)| s.clone())
        .unwrap_or_else(|| id.clone());
    // El corte se rutea SÓLO al escritorio DUEÑO del flujo (o del pedido armado), nunca
    // a la sesión «actual»: con dos escritorios pareados la actual puede no ser la que lo
    // transmite, y mandarle el `Stop` a ella dejaría al dueño transmitiendo y, con
    // colisión de id, cortaría el flujo equivocado o avisaría a un tercero (#18). Si el
    // dueño ya no está vivo (se cayó entre el abort y tomar el lock), o no se encontró
    // lector ni pedido que diera un dueño, el flujo ya quedó cortado localmente: se omite
    // el `Stop` de red en vez de mandárselo a una sesión ajena.
    let owner = aborted.as_ref().map(|(s, _)| *s).or(armed_session);
    emit_state(&app, &stop_id, None, false, None);
    let out = {
        let table = state.sessions.lock().map_err(|_| "estado envenenado")?;
        owner.and_then(|s| table.sender_for(s))
    };
    if let Some(out) = out {
        // Si la sesión ya se cayó, el flujo igual quedó cortado localmente.
        let _ = out.send(Message::ScreencastStop { id: stop_id }).await;
    }
    Ok(())
}

// ── Preferencias ───────────────────────────────────────────────────────────────

/// Si la sincronización del portapapeles está encendida (preferencia persistida).
/// La interfaz la lee al montar para mostrar el interruptor en su estado real.
#[tauri::command]
async fn clipboard_sync_enabled(app: AppHandle) -> Result<bool, String> {
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    Ok(prefs::load(&dir).await.clipboard_sync_enabled)
}

/// Cambia el interruptor de la sincronización del portapapeles y lo persiste.
/// Toma efecto en vivo sobre una sesión abierta: el bucle consulta el átomo
/// compartido en cada sondeo y en cada mensaje entrante.
#[tauri::command]
async fn set_clipboard_sync_enabled(
    app: AppHandle,
    state: State<'_, ChannelState>,
    enabled: bool,
) -> Result<(), String> {
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    // Persistir primero: si el guardado falla, el interruptor no cambia de estado
    // (ni en disco ni en la sesión viva), así los dos quedan siempre coherentes.
    prefs::save(
        &dir,
        &prefs::Prefs {
            clipboard_sync_enabled: enabled,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    state.clipboard_enabled.store(enabled, Ordering::Relaxed);
    Ok(())
}

/// Registra el estado del canal y sus comandos en el `Builder`.
///
/// Concreto a `Wry` a propósito: `generate_handler!` resuelve `AppHandle`
/// (= `AppHandle<Wry>`) contra un runtime concreto; en una función genérica no
/// casaría. La app usa `Wry` (ver `construir_app`).
pub fn init(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    builder
        .manage(ChannelState::default())
        // Se siembra el interruptor del portapapeles desde las preferencias
        // persistidas UNA sola vez, al arrancar: el átomo arranca en encendido y acá
        // toma el valor guardado. Después lo mantiene al día `set_clipboard_sync_enabled`
        // (escribe disco y átomo juntos), así que no hace falta releer al conectar. La
        // lectura es un JSON diminuto; `block_on` en el `setup` (hilo principal, antes
        // del bucle de eventos) es inofensivo. Si el dir o la lectura fallan, queda el
        // default encendido.
        .setup(|app| {
            if let Ok(dir) = app.path().app_local_data_dir() {
                let saved = tauri::async_runtime::block_on(prefs::load(&dir));
                app.state::<ChannelState>()
                    .clipboard_enabled
                    .store(saved.clipboard_sync_enabled, Ordering::Relaxed);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            discovery_start,
            discovery_stop,
            discovered_peers,
            pair_request,
            pair_confirm,
            paired_peers,
            sync_connect,
            clipboard_sync_enabled,
            set_clipboard_sync_enabled,
            send_input,
            second_screen_start,
            second_screen_stop
        ])
}

#[cfg(test)]
mod pointer_tests {
    use super::*;

    fn parse(json: &str) -> PointerInput {
        serde_json::from_str(json).expect("el JSON de la interfaz debería parsear")
    }

    #[test]
    fn el_movimiento_de_la_interfaz_se_convierte_en_pointer_motion() {
        let e: InputEvent = parse(r#"{"event":"pointer_motion","dx":3,"dy":-4}"#).into();
        assert_eq!(e, InputEvent::PointerMotion { dx: 3, dy: -4 });
    }

    #[test]
    fn el_boton_de_la_interfaz_se_convierte_en_pointer_button() {
        let e: InputEvent =
            parse(r#"{"event":"pointer_button","button":"right","pressed":true}"#).into();
        assert_eq!(
            e,
            InputEvent::PointerButton {
                button: PointerButton::Right,
                pressed: true
            }
        );
    }

    #[test]
    fn el_scroll_de_la_interfaz_se_convierte_en_pointer_scroll() {
        let e: InputEvent = parse(r#"{"event":"pointer_scroll","dx":0,"dy":-2}"#).into();
        assert_eq!(e, InputEvent::PointerScroll { dx: 0, dy: -2 });
    }

    #[test]
    fn la_interfaz_no_puede_mandar_teclado_por_el_touchpad() {
        let r = serde_json::from_str::<PointerInput>(r#"{"event":"key","code":30,"pressed":true}"#);
        assert!(r.is_err());
    }

    #[test]
    fn un_evento_sin_etiqueta_o_con_boton_desconocido_se_rechaza() {
        assert!(serde_json::from_str::<PointerInput>(r#"{"dx":1,"dy":1}"#).is_err());
        assert!(serde_json::from_str::<PointerInput>(
            r#"{"event":"pointer_button","button":"laser","pressed":true}"#
        )
        .is_err());
    }

    fn mov(dx: i32) -> PointerInput {
        PointerInput::PointerMotion { dx, dy: 0 }
    }

    #[test]
    fn sin_sesion_el_envio_falla_con_el_codigo_no_session() {
        let state = ChannelState::default();
        assert_eq!(
            send_input_batch(&state, vec![mov(1)]),
            Err("no_session".to_string())
        );
    }

    #[test]
    fn con_la_cola_llena_el_envio_falla_con_el_codigo_dropped() {
        let state = ChannelState::default();
        let (tx, mut rx) = mpsc::channel(1);
        state
            .sessions
            .lock()
            .unwrap()
            .register(1, "esc-a".into(), tx);
        assert_eq!(
            send_input_batch(&state, vec![mov(1), mov(2)]),
            Err("dropped".to_string())
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn con_sesion_el_lote_llega_convertido_y_en_orden() {
        let state = ChannelState::default();
        let (tx, mut rx) = mpsc::channel(4);
        state
            .sessions
            .lock()
            .unwrap()
            .register(1, "esc-a".into(), tx);
        send_input_batch(&state, vec![mov(1), mov(2)]).unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            Message::Input(InputEvent::PointerMotion { dx: 1, dy: 0 })
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            Message::Input(InputEvent::PointerMotion { dx: 2, dy: 0 })
        );
    }

    #[test]
    fn al_caerse_la_sesion_actual_el_touchpad_sigue_por_la_sobreviviente() {
        let state = ChannelState::default();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        {
            let mut tabla = state.sessions.lock().unwrap();
            tabla.register(1, "esc-a".into(), tx_a);
            tabla.register(2, "esc-b".into(), tx_b); // B, la más reciente, es la actual.
            tabla.remove(2); // Se cae la actual.
        }
        send_input_batch(&state, vec![mov(9)]).unwrap();
        assert_eq!(
            rx_a.try_recv().unwrap(),
            Message::Input(InputEvent::PointerMotion { dx: 9, dy: 0 })
        );
        assert!(rx_b.try_recv().is_err());
    }

    #[test]
    fn si_el_canal_de_la_actual_se_cerro_el_touchpad_va_por_la_viva() {
        let state = ChannelState::default();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, rx_b) = mpsc::channel(4);
        {
            let mut tabla = state.sessions.lock().unwrap();
            tabla.register(1, "esc-a".into(), tx_a);
            tabla.register(2, "esc-b".into(), tx_b); // B, la más reciente, es la actual.
        }
        // El writer de B salió pero su `remove` todavía no corrió: la tabla la sigue
        // teniendo como actual con el emisor ya cerrado.
        drop(rx_b);
        send_input_batch(&state, vec![mov(7)]).unwrap();
        assert_eq!(
            rx_a.try_recv().unwrap(),
            Message::Input(InputEvent::PointerMotion { dx: 7, dy: 0 })
        );
    }

    #[test]
    fn si_todos_los_canales_se_cerraron_el_touchpad_da_no_session() {
        let state = ChannelState::default();
        let (tx_a, rx_a) = mpsc::channel(4);
        let (tx_b, rx_b) = mpsc::channel(4);
        {
            let mut tabla = state.sessions.lock().unwrap();
            tabla.register(1, "esc-a".into(), tx_a);
            tabla.register(2, "esc-b".into(), tx_b);
        }
        drop(rx_a);
        drop(rx_b);
        assert_eq!(
            send_input_batch(&state, vec![mov(1)]),
            Err("no_session".to_string())
        );
    }

    #[test]
    fn el_touchpad_manda_a_la_sesion_mas_reciente() {
        let state = ChannelState::default();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        {
            let mut tabla = state.sessions.lock().unwrap();
            tabla.register(1, "esc-a".into(), tx_a);
            tabla.register(2, "esc-b".into(), tx_b);
        }
        send_input_batch(&state, vec![mov(1)]).unwrap();
        assert!(rx_b.try_recv().is_ok());
        assert!(rx_a.try_recv().is_err());
    }

    #[test]
    fn al_caerse_la_ultima_sesion_el_touchpad_da_no_session() {
        let state = ChannelState::default();
        let (tx, _rx) = mpsc::channel(4);
        {
            let mut tabla = state.sessions.lock().unwrap();
            tabla.register(1, "esc-a".into(), tx);
            tabla.remove(1);
        }
        assert_eq!(
            send_input_batch(&state, vec![mov(1)]),
            Err("no_session".to_string())
        );
    }

    #[test]
    fn al_caerse_la_actual_la_tabla_elige_la_mayor_de_las_vivas() {
        // El orden de un `HashMap` cambia con cada instancia (semilla aleatoria): se
        // repite con tablas nuevas para que un `keys().next()` no pase por suerte.
        for _ in 0..64 {
            let mut tabla = SessionTable::default();
            for id in 1..=3 {
                tabla.register(id, format!("esc-{id}"), mpsc::channel(1).0);
            }
            assert_eq!(tabla.current().map(|(id, _)| id), Some(3));
            tabla.remove(3);
            assert_eq!(tabla.current().map(|(id, _)| id), Some(2));
            tabla.remove(2);
            assert_eq!(tabla.current().map(|(id, _)| id), Some(1));
        }
    }

    #[test]
    fn quitar_una_sesion_que_no_es_la_actual_no_cambia_la_actual() {
        let mut tabla = SessionTable::default();
        for id in 1..=3 {
            tabla.register(id, format!("esc-{id}"), mpsc::channel(1).0);
        }
        tabla.remove(1);
        assert_eq!(tabla.current().map(|(id, _)| id), Some(3));
    }

    #[test]
    fn el_touchpad_elige_la_viva_de_mayor_id_salteando_las_cerradas() {
        // Con ids 1..=4 y la 4 (la actual) y la 3 cerradas, el destino es la 2, la
        // mayor entre las vivas. Se repite con tablas nuevas: un `keys().next()` en
        // la selección, con la semilla aleatoria del `HashMap`, elegiría a veces la 1.
        for _ in 0..64 {
            let mut tabla = SessionTable::default();
            let mut receptores = Vec::new();
            for id in 1..=4u64 {
                let (tx, rx) = mpsc::channel(1);
                tabla.register(id, format!("esc-{id}"), tx);
                receptores.push(rx);
            }
            receptores.truncate(2); // Se cierran los canales de las sesiones 3 y 4.
            assert_eq!(tabla.current_live().map(|(id, _)| id), Some(2));
        }
    }

    #[test]
    fn tras_el_reload_del_webview_el_touchpad_sigue_y_solo_la_ultima_baja_avisa_desconectado() {
        // Dos sesiones del MISMO escritorio (reload): el touchpad rutea a la más
        // reciente; al caerse ésta sigue por la sobreviviente sin avisar desconectado,
        // y recién la baja de la última sí lo avisa.
        for _ in 0..64 {
            let mut tabla = SessionTable::default();
            let (tx_a, _rx_a) = mpsc::channel(1);
            let (tx_b, _rx_b) = mpsc::channel(1);
            tabla.register(1, "esc-a".into(), tx_a);
            tabla.register(2, "esc-a".into(), tx_b);
            assert_eq!(tabla.current_live().map(|(id, _)| id), Some(2));

            assert!(!tabla.remove(2), "queda la sesión 1 del mismo escritorio");
            assert_eq!(tabla.current_live().map(|(id, _)| id), Some(1));

            assert!(tabla.remove(1), "cayó la última: se avisa desconectado");
            assert!(tabla.current_live().is_none());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_telefono_anuncia_el_control_de_entrada() {
        assert!(phone_capabilities().contains(&Capability::Input));
    }

    /// Un lector que nunca termina solo: sólo sale si lo abortan.
    fn lector_colgado() -> tauri::async_runtime::JoinHandle<()> {
        tauri::async_runtime::spawn(std::future::pending::<()>())
    }

    /// Anota un lector como lo hace el sumidero: arma el pedido y lo consume al registrar.
    fn register_reader(
        manager: &ScreencastManager,
        stream_id: &str,
        session: SessionId,
        request_id: &str,
        handle: tauri::async_runtime::JoinHandle<()>,
    ) {
        manager.arm(request_id.into(), session);
        assert!(
            manager.register_armed(request_id, session, stream_id.into(), handle),
            "el pedido armado debía poder consumirse al anotar el lector"
        );
    }

    fn emisor() -> mpsc::Sender<Message> {
        mpsc::channel::<Message>(1).0
    }

    #[tokio::test]
    async fn un_stop_del_escritorio_de_otra_sesion_no_aborta_el_lector_con_el_mismo_id_de_flujo() {
        let manager = ScreencastManager::default();
        let (a, b) = (lector_colgado(), lector_colgado());
        let (tarea_a, tarea_b) = (a.inner().abort_handle(), b.inner().abort_handle());
        register_reader(&manager, "flujo-x", 1, "pedido-a", a);
        register_reader(&manager, "flujo-x", 2, "pedido-b", b);

        assert_eq!(
            manager.abort_owned(2, "flujo-x"),
            Some("flujo-x".to_string())
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(tarea_b.is_finished(), "el lector de B debía cortarse");
        assert!(
            !tarea_a.is_finished(),
            "el Stop de B no debía abortar el lector de A"
        );
        // El de A sigue anotado y sólo su sesión lo corta.
        assert_eq!(
            manager.abort_owned(1, "flujo-x"),
            Some("flujo-x".to_string())
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(tarea_a.is_finished());
    }

    #[tokio::test]
    async fn un_stop_de_una_sesion_sin_lector_con_ese_id_no_corta_nada_ajeno() {
        let manager = ScreencastManager::default();
        let a = lector_colgado();
        let tarea_a = a.inner().abort_handle();
        register_reader(&manager, "flujo-x", 1, "pedido-a", a);

        assert_eq!(manager.abort_owned(2, "flujo-x"), None);
        // Tampoco por el request_id de otra sesión.
        assert_eq!(manager.abort_owned(2, "pedido-a"), None);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(!tarea_a.is_finished(), "el lector de A no debía tocarse");
        manager.abort_owned(1, "flujo-x");
    }

    #[tokio::test]
    async fn el_stop_dirigido_tambien_resuelve_el_request_id_pero_dentro_de_la_sesion() {
        let manager = ScreencastManager::default();
        register_reader(&manager, "flujo-x", 1, "pedido-a", lector_colgado());

        assert_eq!(
            manager.abort_owned(1, "pedido-a"),
            Some("flujo-x".to_string())
        );
        assert_eq!(manager.abort_owned(1, "flujo-x"), None);
    }

    #[tokio::test]
    async fn registrar_un_flujo_de_otra_sesion_con_un_id_ya_en_uso_no_reemplaza_ni_aborta_el_lector(
    ) {
        let manager = ScreencastManager::default();
        let (a, b) = (lector_colgado(), lector_colgado());
        let (tarea_a, tarea_b) = (a.inner().abort_handle(), b.inner().abort_handle());
        register_reader(&manager, "flujo-x", 1, "pedido-a", a);
        register_reader(&manager, "flujo-x", 2, "pedido-b", b);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            !tarea_a.is_finished(),
            "la oferta de B no debía abortar el lector de A"
        );
        assert!(!tarea_b.is_finished(), "el lector de B debía quedar vivo");
        // Conviven: cada uno se corta por su sesión.
        assert!(manager.abort_owned(1, "flujo-x").is_some());
        assert!(manager.abort_owned(2, "flujo-x").is_some());
    }

    #[tokio::test]
    async fn reofrecer_el_mismo_flujo_en_la_misma_sesion_aborta_el_lector_viejo() {
        let manager = ScreencastManager::default();
        let (viejo, nuevo) = (lector_colgado(), lector_colgado());
        let (tarea_viejo, tarea_nuevo) =
            (viejo.inner().abort_handle(), nuevo.inner().abort_handle());
        register_reader(&manager, "flujo-x", 1, "pedido-1", viejo);
        register_reader(&manager, "flujo-x", 1, "pedido-2", nuevo);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(tarea_viejo.is_finished(), "el lector viejo debía abortarse");
        assert!(!tarea_nuevo.is_finished(), "el nuevo debía quedar vivo");
        manager.abort_owned(1, "flujo-x");
    }

    #[tokio::test]
    async fn cortar_desde_el_front_devuelve_la_sesion_duena_del_flujo() {
        let manager = ScreencastManager::default();
        register_reader(&manager, "flujo-a", 1, "pedido-a", lector_colgado());
        register_reader(&manager, "flujo-b", 2, "pedido-b", lector_colgado());

        assert_eq!(manager.abort("flujo-b"), Some((2, "flujo-b".to_string())));
        assert_eq!(manager.abort("pedido-a"), Some((1, "flujo-a".to_string())));
        assert_eq!(manager.abort("flujo-a"), None);
    }

    #[tokio::test]
    async fn desarmar_un_pedido_devuelve_la_sesion_a_la_que_estaba_armado() {
        let manager = ScreencastManager::default();
        manager.arm("pedido-a".into(), 1);
        manager.arm("pedido-b".into(), 2);

        assert_eq!(manager.disarm("pedido-b"), Some(2));
        assert_eq!(manager.disarm("pedido-b"), None);
        assert_eq!(manager.disarm("pedido-a"), Some(1));
    }

    #[tokio::test]
    async fn caerse_una_sesion_no_aborta_el_lector_de_otra_sesion_viva() {
        let manager = ScreencastManager::default();
        register_reader(&manager, "flujo-a", 1, "pedido-a", lector_colgado());
        register_reader(&manager, "flujo-b", 2, "pedido-b", lector_colgado());

        let limpieza = manager.abort_session(1);

        assert_eq!(limpieza.streams, vec!["flujo-a".to_string()]);
        // El de B sigue registrado y vivo: se puede cortar por su id.
        assert!(
            manager.abort("flujo-b").is_some(),
            "el lector de B se perdió"
        );
        // El de A ya se había sacado del mapa.
        assert!(manager.abort("flujo-a").is_none());
    }

    #[tokio::test]
    async fn caerse_una_sesion_no_descarta_los_pedidos_armados_de_otra() {
        let manager = ScreencastManager::default();
        manager.arm("pedido-a".into(), 1);
        manager.arm("pedido-b".into(), 2);

        let limpieza = manager.abort_session(1);

        assert_eq!(limpieza.requests, vec!["pedido-a".to_string()]);
        assert_eq!(manager.peek_armed(2), Some("pedido-b".to_string()));
        assert_eq!(manager.peek_armed(1), None);
    }

    #[test]
    fn la_oferta_se_casa_con_su_propio_pedido_aunque_haya_dos_armados_en_la_sesion() {
        let manager = ScreencastManager::default();
        manager.arm("A".into(), 1);
        manager.arm("B".into(), 1);

        assert_eq!(manager.peek_matching(1, Some("B")), Some("B".to_string()));
        assert_eq!(manager.peek_matching(1, Some("A")), Some("A".to_string()));
    }

    #[test]
    fn la_oferta_no_se_casa_con_un_pedido_armado_a_otra_sesion() {
        let manager = ScreencastManager::default();
        manager.arm("A".into(), 1);

        assert_eq!(manager.peek_matching(2, Some("A")), None);
    }

    #[test]
    fn la_oferta_de_un_pedido_ya_cancelado_no_se_casa_con_otro_armado_de_la_sesion() {
        let manager = ScreencastManager::default();
        manager.arm("A".into(), 1);
        manager.arm("B".into(), 1);
        manager.disarm("A");

        assert_eq!(manager.peek_matching(1, Some("A")), None);
    }

    #[test]
    fn la_oferta_sin_request_id_de_un_escritorio_viejo_cae_al_apareo_por_sesion() {
        let manager = ScreencastManager::default();
        manager.arm("A".into(), 1);

        assert_eq!(manager.peek_matching(1, None), Some("A".to_string()));
        assert_eq!(manager.peek_matching(2, None), None);
    }

    #[test]
    fn resolver_la_oferta_no_consume_el_pedido_armado() {
        let manager = ScreencastManager::default();
        manager.arm("A".into(), 1);

        assert_eq!(manager.peek_matching(1, Some("A")), Some("A".to_string()));
        assert_eq!(manager.peek_matching(1, Some("A")), Some("A".to_string()));
        assert_eq!(manager.peek_matching(1, None), Some("A".to_string()));
    }

    #[tokio::test]
    async fn los_lectores_de_una_sesion_abortada_quedan_cancelados_y_los_de_otra_no() {
        let manager = ScreencastManager::default();
        let (a, b) = (lector_colgado(), lector_colgado());
        // Se conservan los handles internos para mirar el estado de las tareas.
        let (tarea_a, tarea_b) = (a.inner().abort_handle(), b.inner().abort_handle());
        register_reader(&manager, "flujo-a", 1, "pedido-a", a);
        register_reader(&manager, "flujo-b", 2, "pedido-b", b);

        manager.abort_session(1);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(tarea_a.is_finished(), "el lector de A debía abortarse");
        assert!(!tarea_b.is_finished(), "el lector de B no debía tocarse");
        manager.abort("flujo-b");
    }

    #[tokio::test]
    async fn cortar_por_el_pedido_aborta_el_lector_anotado_bajo_otro_id_de_flujo() {
        // Carrera de #19: la oferta se consumió (lector anotado por el id de flujo que
        // puso el escritorio) y el front sólo conserva el `request_id` para cortar.
        let manager = ScreencastManager::default();
        let lector = lector_colgado();
        let tarea = lector.inner().abort_handle();
        register_reader(&manager, "flujo-xyz", 1, "pedido-1", lector);

        assert_eq!(
            manager.abort("pedido-1"),
            Some((1, "flujo-xyz".to_string())),
            "cortar por request_id debía alcanzar al lector anotado por id de flujo"
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            tarea.is_finished(),
            "el lector quedó huérfano tras el corte"
        );
        assert!(
            manager.abort("flujo-xyz").is_none(),
            "el lector ya no debía estar anotado"
        );
    }

    #[tokio::test]
    async fn anotar_un_lector_con_el_pedido_ya_desarmado_lo_aborta_y_no_lo_anota() {
        let manager = ScreencastManager::default();
        manager.arm("p".into(), 1);
        assert!(manager.disarm("p").is_some());
        let lector = lector_colgado();
        let tarea = lector.inner().abort_handle();

        let anotado = manager.register_armed("p", 1, "flujo".into(), lector);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(!anotado, "el pedido ya no estaba armado: no debía anotarse");
        // (`disarm` devuelve la sesión del pedido; acá ya se consumió.)
        assert!(tarea.is_finished(), "el lector naciente debía abortarse");
        assert!(
            manager.abort("flujo").is_none(),
            "no debía quedar anotado por flujo"
        );
        assert!(
            manager.abort("p").is_none(),
            "no debía quedar anotado por pedido"
        );
    }

    #[tokio::test]
    async fn mirar_el_pedido_armado_no_lo_consume() {
        let manager = ScreencastManager::default();
        manager.arm("pedido-1".into(), 1);

        assert_eq!(manager.peek_armed(1), Some("pedido-1".to_string()));
        assert_eq!(
            manager.peek_armed(1),
            Some("pedido-1".to_string()),
            "mirar el pedido no debía consumirlo"
        );
    }

    #[tokio::test]
    async fn cortar_por_un_pedido_deja_vivo_el_lector_de_otro_pedido() {
        let manager = ScreencastManager::default();
        let (a, b) = (lector_colgado(), lector_colgado());
        let (tarea_a, tarea_b) = (a.inner().abort_handle(), b.inner().abort_handle());
        register_reader(&manager, "flujo-a", 1, "pedido-a", a);
        register_reader(&manager, "flujo-b", 1, "pedido-b", b);

        assert_eq!(manager.abort("pedido-a"), Some((1, "flujo-a".to_string())));
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            tarea_a.is_finished(),
            "el lector del pedido cortado sigue vivo"
        );
        assert!(
            !tarea_b.is_finished(),
            "el lector del otro pedido no debía tocarse"
        );
        assert_eq!(manager.abort("pedido-b"), Some((1, "flujo-b".to_string())));
    }

    #[tokio::test]
    async fn reofrecer_el_mismo_flujo_aborta_el_lector_viejo_y_actualiza_el_pedido() {
        let manager = ScreencastManager::default();
        let (viejo, nuevo) = (lector_colgado(), lector_colgado());
        let (tarea_vieja, tarea_nueva) =
            (viejo.inner().abort_handle(), nuevo.inner().abort_handle());
        register_reader(&manager, "flujo-x", 1, "pedido-1", viejo);
        register_reader(&manager, "flujo-x", 1, "pedido-2", nuevo);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(tarea_vieja.is_finished(), "el lector viejo debía abortarse");
        assert!(
            !tarea_nueva.is_finished(),
            "el lector nuevo debía seguir vivo"
        );
        assert!(
            manager.abort("pedido-1").is_none(),
            "el pedido viejo ya no debía apuntar a ningún lector"
        );
        assert_eq!(
            manager.abort("pedido-2"),
            Some((1, "flujo-x".to_string())),
            "el lector debía quedar anotado con el pedido nuevo"
        );
    }

    #[test]
    fn al_caerse_la_sesion_actual_se_elige_otra_viva_como_actual() {
        let mut tabla = SessionTable::default();
        tabla.register(1, "esc-a".into(), emisor());
        tabla.register(2, "esc-b".into(), emisor());
        assert_eq!(tabla.current().map(|(id, _)| id), Some(2));

        tabla.remove(2);

        assert_eq!(tabla.current().map(|(id, _)| id), Some(1));
    }

    #[test]
    fn caerse_una_sesion_que_no_es_la_actual_no_mueve_la_actual() {
        let mut tabla = SessionTable::default();
        tabla.register(1, "esc-a".into(), emisor());
        tabla.register(2, "esc-b".into(), emisor());

        tabla.remove(1);

        assert_eq!(tabla.current().map(|(id, _)| id), Some(2));
    }

    #[test]
    fn sin_sesiones_vivas_no_hay_sesion_actual() {
        let mut tabla = SessionTable::default();
        assert!(tabla.current().is_none());
        tabla.register(1, "esc-a".into(), emisor());
        tabla.remove(1);
        assert!(tabla.current().is_none());
    }

    #[test]
    fn caerse_una_de_dos_sesiones_del_mismo_escritorio_no_lo_marca_desconectado() {
        // Tras recargar el webview coexisten dos sesiones del mismo escritorio.
        let mut tabla = SessionTable::default();
        tabla.register(1, "esc-a".into(), emisor());
        tabla.register(2, "esc-a".into(), emisor());

        assert!(
            !tabla.remove(1),
            "queda otra sesión viva del mismo escritorio: no se debe avisar desconectado"
        );
        assert!(
            tabla.remove(2),
            "cayó la última sesión del escritorio: se debe avisar desconectado"
        );
    }

    #[test]
    fn el_conteo_de_sesiones_es_por_escritorio_y_no_global() {
        let mut tabla = SessionTable::default();
        tabla.register(1, "esc-a".into(), emisor());
        tabla.register(2, "esc-b".into(), emisor());

        assert!(
            tabla.remove(1),
            "esc-a quedó sin sesiones aunque esc-b siga viva"
        );
    }

    #[tokio::test]
    async fn cancelar_la_future_de_la_sesion_limpia_la_tabla_y_aborta_los_lectores() {
        let sessions = Arc::new(Mutex::new(SessionTable::default()));
        let screencast = Arc::new(ScreencastManager::default());
        let lector = lector_colgado();
        let tarea_lector = lector.inner().abort_handle();
        register_reader(&screencast, "flujo-a", 1, "pedido-a", lector);

        // Cuerpo de `sync_connect` posterior a `register`: nunca termina solo.
        let cuerpo = {
            let guard = SessionGuard::register(
                sessions.clone(),
                screencast.clone(),
                1,
                "esc-a".into(),
                false,
                emisor(),
                None,
            );
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            }
        };
        assert!(
            sessions.lock().unwrap().current().is_some(),
            "la sesión debía quedar registrada"
        );

        // Se cancela la future (se la dropea) sin que llegue al final.
        let resultado = tokio::time::timeout(Duration::from_millis(10), cuerpo).await;
        assert!(resultado.is_err(), "la future debía cancelarse por timeout");

        assert!(
            sessions.lock().unwrap().current().is_none(),
            "quedó una entrada stale en la tabla de sesiones"
        );
        // El Drop no sólo saca al lector del registro: lo aborta. Se espera a que el
        // runtime procese la cancelación y se afirma sobre el handle guardado, para
        // que un retiro-sin-aborto no pase la prueba en silencio.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            tarea_lector.is_finished(),
            "el lector de segunda pantalla quedó huérfano"
        );
    }
}
