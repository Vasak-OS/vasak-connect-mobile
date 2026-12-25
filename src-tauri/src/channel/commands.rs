//! La capa Tauri del canal: los comandos que invoca la interfaz y la orquestación
//! del pareo (abrir el TLS, correr el handshake, persistir, avisar).
//!
//! Es I/O y `AppHandle` de punta a punta —se verifica contra el servicio real, no
//! con pruebas unitarias—, por eso la puerta de cobertura excluye los
//! `commands.rs`. La lógica que SÍ se prueba vive en los otros módulos del canal
//! (framing, pareo, identidad, almacén, descubrimiento) y en `super`.

use std::collections::HashMap;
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
    DeviceKind, Message, PeerInfo, ScreencastCodec, ScreencastRequest, PROTOCOL_VERSION,
    SERVICE_TYPE,
};

use super::identity::{self, Identity};
use super::prefs;
use super::screencast::{self, ScreencastSink, ScreencastStream};
use super::store::{self, PairedPeer};
use super::transport::{self, Session, SessionError};
use super::{
    apply_event, pairing, snapshot, sync, ChannelState, PAIRING_RESULT, PAIRING_SAS, PEERS_CHANGED,
    SECOND_SCREEN_FRAME, SECOND_SCREEN_STATE, SELF_NAME, SYNC_STATUS,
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
    // sin avisar «conectado»: la interfaz no muestra un estado falso.
    sync::handshake(&peer_fingerprint, &pinned, &own, &mut in_rx, &out_tx)
        .await
        .map_err(|e| e.to_string())?;

    // Recién con la sesión establecida se avisa «conectado».
    let _ = app.emit(
        SYNC_STATUS,
        SyncStatusPayload {
            device_id: device_id.clone(),
            connected: true,
        },
    );
    // Se publica el emisor de la sesión para que los comandos de segunda pantalla
    // (`second_screen_start`/`stop`) puedan inyectarle mensajes salientes sin ser
    // dueños del socket. Se quita al cortarse la sesión (más abajo).
    if let Ok(mut slot) = state.session_out.lock() {
        *slot = Some(out_tx.clone());
    }

    // El sumidero de la segunda pantalla: al llegar un ofrecimiento abre el
    // side-stream contra la misma IP del escritorio y el `payload_port` ofrecido,
    // con la misma identidad y el mismo pinning que la sesión de control, y empuja
    // cada JPEG al webview. Comparte el registro de flujos con el estado para poder
    // cortarlos desde un comando.
    let screencast = SessionScreencast {
        app: app.clone(),
        peer_ip: addr.ip(),
        identity: identity.clone(),
        pinned: pinned.clone(),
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

    // La sesión se cayó: se abortan los lectores de segunda pantalla que hayan
    // quedado vivos y se retira el emisor publicado, para que un comando posterior no
    // crea que hay sesión. Antes de avisar «desconectado». Se emite «inactivo» por
    // cada flujo abortado para que el webview limpie el overlay y no se quede con el
    // último cuadro congelado.
    for id in state.screencast.abort_all() {
        emit_state(
            &app,
            &id,
            false,
            Some("la sesión con el escritorio se cortó".to_string()),
        );
    }
    if let Ok(mut slot) = state.session_out.lock() {
        *slot = None;
    }
    let _ = app.emit(
        SYNC_STATUS,
        SyncStatusPayload {
            device_id,
            connected: false,
        },
    );
    result.map_err(|e| e.to_string())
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
    id: String,
    /// `true` cuando el flujo arrancó y llegan marcos; `false` al cortarse o fallar.
    active: bool,
    /// El motivo cuando se cortó por un error (códec no soportado, caída del
    /// side-stream); `None` en un corte ordenado.
    message: Option<String>,
}

/// El registro de los flujos de segunda pantalla activos, por id. Guarda el
/// `JoinHandle` del lector de cada side-stream para poder abortarlo cuando el
/// escritorio o la persona cortan, o cuando se cae la sesión. Lo comparten (vía
/// `Arc` en [`ChannelState`]) el sumidero que corre en el bucle y los comandos.
#[derive(Default)]
pub(crate) struct ScreencastManager {
    tasks: Mutex<HashMap<String, tauri::async_runtime::JoinHandle<()>>>,
}

impl ScreencastManager {
    /// Anota el lector de un flujo. Si ya había uno con ese id (un reofrecimiento),
    /// se aborta el viejo antes de reemplazarlo: nunca quedan dos leyendo el mismo.
    fn register(&self, id: String, handle: tauri::async_runtime::JoinHandle<()>) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = tasks.insert(id, handle) {
            old.abort();
        }
    }

    /// Saca del mapa el lector de un flujo que terminó solo (EOF o error), sin
    /// abortarlo: lo llama la propia tarea al salir, para no dejar `JoinHandle`
    /// muertos acumulándose. Un lector abortado no llega acá (abort cancela la tarea
    /// antes de su cola), así que esto sólo corre para cierres naturales.
    fn finish(&self, id: &str) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Aborta el lector del flujo con este id, si lo hay. Devuelve `true` si había
    /// uno en el mapa.
    fn abort(&self, id: &str) -> bool {
        let handle = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        match handle {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }

    /// Aborta todos los lectores que sigan vivos (al caerse la sesión) y devuelve sus
    /// ids, para que el llamador emita el estado «inactivo» de cada uno: si no, el
    /// webview se queda con el último cuadro congelado. Los que ya habían terminado
    /// solos no se reportan —su estado ya se emitió al cerrarse— ni se abortan.
    fn abort_all(&self) -> Vec<String> {
        let drained: Vec<(String, tauri::async_runtime::JoinHandle<()>)> = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        let mut aborted = Vec::new();
        for (id, handle) in drained {
            if !handle.inner().is_finished() {
                handle.abort();
                aborted.push(id);
            }
        }
        aborted
    }
}

/// El sumidero de segunda pantalla de una sesión viva. Lleva lo que hace falta para
/// abrir el side-stream (IP del escritorio, identidad TLS, huella fijada) y el
/// `AppHandle` para emitir al webview. Vive en `sync_connect` mientras la sesión
/// está en pie y lo invoca el bucle de sincronización.
struct SessionScreencast {
    app: AppHandle,
    peer_ip: IpAddr,
    identity: Arc<Identity>,
    pinned: String,
    manager: Arc<ScreencastManager>,
}

impl ScreencastSink for SessionScreencast {
    fn start(&self, stream: ScreencastStream) {
        // En este corte sólo MJPEG: cada marco es un JPEG que la capa Vue pinta en un
        // `<img>`. Otro códec se informa como no soportado en vez de abrir un flujo
        // que no se podría mostrar (el enum tiene H264 reservado para más adelante).
        if stream.codec != ScreencastCodec::Mjpeg {
            emit_state(
                &self.app,
                &stream.id,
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
        let manager = self.manager.clone();
        // Se lee en una tarea aparte para no bloquear el bucle de sincronización.
        let handle = tauri::async_runtime::spawn(async move {
            let outcome = receive_stream(&app, side_addr, &identity, &pinned, &id).await;
            // Cierre del flujo: EOF limpio (`Ok`) o un motivo. En los dos casos se
            // avisa «inactivo» para que la interfaz oculte el display.
            emit_state(&app, &id, false, outcome.err());
            // Y se saca del registro para no dejar el `JoinHandle` muerto. Un abort no
            // llega acá (cancela la tarea antes de esta línea), así que sólo los
            // cierres naturales se auto-remueven.
            manager.finish(&id);
        });
        self.manager.register(stream.id, handle);
    }

    fn stop(&self, id: &str) {
        // Lo cortó el escritorio (`ScreencastStop`): se aborta el lector —que no
        // correrá su cierre— y se avisa «inactivo» acá.
        self.manager.abort(id);
        emit_state(&self.app, id, false, None);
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
    // Ya conectado y verificado: el flujo arrancó.
    emit_state(app, id, true, None);
    screencast::pump_stream(&mut read_half, |frame| emit_frame(app, id, frame))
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

/// Emite el cambio de estado de un flujo al webview.
fn emit_state(app: &AppHandle, id: &str, active: bool, message: Option<String>) {
    let _ = app.emit(
        SECOND_SCREEN_STATE,
        ScreencastStatePayload {
            id: id.to_string(),
            active,
            message,
        },
    );
}

/// Pide una segunda pantalla al escritorio con la geometría del teléfono (la capa
/// Vue, que conoce el tamaño del display, la pasa). Manda un `ScreencastRequest` por
/// la sesión viva; el escritorio contesta con un `ScreencastOffer` que el bucle
/// convierte en un flujo (eventos [`SECOND_SCREEN_STATE`]/[`SECOND_SCREEN_FRAME`]).
/// Falla si no hay una sesión activa.
#[tauri::command]
async fn second_screen_start(
    state: State<'_, ChannelState>,
    width: u32,
    height: u32,
    refresh_mhz: u32,
    density: u32,
) -> Result<(), String> {
    let out = {
        let slot = state.session_out.lock().map_err(|_| "estado envenenado")?;
        slot.clone()
    }
    .ok_or("no hay una sesión activa con un escritorio")?;
    out.send(Message::ScreencastRequest(ScreencastRequest {
        width,
        height,
        refresh_mhz,
        density,
    }))
    .await
    .map_err(|_| "la sesión se cerró antes de pedir la segunda pantalla".to_string())
}

/// Corta la segunda pantalla con este id. Aborta el lector local ya y le avisa al
/// escritorio (mejor esfuerzo) que deje de transmitir.
#[tauri::command]
async fn second_screen_stop(
    app: AppHandle,
    state: State<'_, ChannelState>,
    id: String,
) -> Result<(), String> {
    // Cortar el lector local primero: no se espera el eco del escritorio.
    state.screencast.abort(&id);
    emit_state(&app, &id, false, None);
    let out = {
        let slot = state.session_out.lock().map_err(|_| "estado envenenado")?;
        slot.clone()
    };
    if let Some(out) = out {
        // Si la sesión ya se cayó, el flujo igual quedó cortado localmente.
        let _ = out.send(Message::ScreencastStop { id }).await;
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
            second_screen_start,
            second_screen_stop
        ])
}
