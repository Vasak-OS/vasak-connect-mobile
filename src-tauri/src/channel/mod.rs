//! El canal teléfono↔escritorio del lado del teléfono.
//!
//! Dos cosas: **descubrimiento** (navegar por mDNS los escritorios de VasakOS) y
//! **pareo** (abrir el TLS mutuo con uno y fijar su huella tras confirmar el SAS).
//! Toda la lógica que decide —framing, pinning, compromiso, derivación del SAS y
//! la máquina de estados del pareo— es `vasak_connect_protocol::pure`, la misma
//! que corre el daemon; acá vive el I/O (mDNS, TLS, DH, disco) y el puente con la
//! interfaz.
//!
//! Este archivo tiene el **estado** del canal y la lógica que se puede prober sin
//! una ventana ni una red. La capa que toca Tauri y los sockets —los comandos y la
//! orquestación del pareo— vive en [`commands`], que la puerta de cobertura excluye
//! (se verifica contra el servicio real, no con pruebas unitarias).

mod commands;
mod discovery;
mod identity;
mod pairing;
mod prefs;
mod screencast;
mod store;
mod sync;
mod transport;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::sync::{mpsc, oneshot};
use vasak_connect_protocol::wire::{InputEvent, Message, PeerInfo};

use commands::{ScreencastManager, SessionTable};
use discovery::Discovered;
use identity::Identity;

/// El id de una sesión de sincronización viva. Monótono, lo asigna `sync_connect`
/// desde [`ChannelState::next_session`]. Marca el emisor publicado y los lectores de
/// segunda pantalla de cada sesión para poder limpiar sólo los suyos al cortarse.
pub(crate) type SessionId = u64;

pub use commands::init;

/// El nombre con el que el teléfono se presenta al escritorio (lo que la persona
/// ve al confirmar el pareo).
///
/// shortcut: un nombre fijo. El nombre real del aparato (modelo, o el que puso la
/// persona) necesita una API de plataforma (Android/iOS); va cuando el pareo esté
/// andando en dispositivo.
const SELF_NAME: &str = "Teléfono VasakOS";

/// El evento que se emite cada vez que cambia la lista de escritorios vistos. La
/// interfaz lo escucha y vuelve a pintar. El cuerpo es la lista completa (un
/// `Vec<PeerInfo>`), no un delta: redibujar con la lista entera es más simple y
/// la lista es chica.
const PEERS_CHANGED: &str = "peers-changed";

/// El SAS (código de seis dígitos) a mostrarle a la persona durante un pareo. La
/// interfaz lo escucha, lo muestra y espera su confirmación (`pair_confirm`).
const PAIRING_SAS: &str = "pairing-sas";

/// Cómo terminó un pareo. La interfaz lo escucha para cerrar el diálogo del SAS.
const PAIRING_RESULT: &str = "pairing-result";

/// Cambió el estado de la sesión de sincronización con un escritorio (conectada o
/// no). La interfaz lo muestra como «Conectado».
const SYNC_STATUS: &str = "sync-status";

/// Un marco de la segunda pantalla, listo para pintar. El cuerpo es
/// [`commands::ScreencastFramePayload`] (`{ id, data_url }`): `data_url` es un
/// `data:image/jpeg;base64,…` que la capa Vue pone en el `src` de un `<img>`. Se
/// emite uno por marco mientras el flujo está vivo.
const SECOND_SCREEN_FRAME: &str = "second-screen-frame";

/// Cambió el estado de un flujo de segunda pantalla (arrancó, se cortó o falló). El
/// cuerpo es [`commands::ScreencastStatePayload`] (`{ id, active, message }`): la
/// capa Vue muestra u oculta la superficie del display y, si `active` es `false` con
/// un `message`, el motivo del corte.
const SECOND_SCREEN_STATE: &str = "second-screen-state";

/// Estado del canal, administrado por Tauri. El `Mutex` alcanza: las operaciones
/// son cortas (tomar el candado, mutar el mapa, soltar) y no hay `.await` adentro.
pub struct ChannelState {
    inner: Mutex<Inner>,
    /// El interruptor del usuario para la sincronización del portapapeles,
    /// compartido con el bucle de sincronización que lo consulta en vivo. Va fuera
    /// del `Mutex` a propósito: el bucle lo lee en cada sondeo y en cada mensaje
    /// entrante sin tomar el candado, y `set_clipboard_sync_enabled` lo cambia en
    /// vivo. Arranca encendido (el comportamiento de siempre) y se siembra desde
    /// las preferencias persistidas al conectar.
    clipboard_enabled: Arc<AtomicBool>,
    /// Contador monótono de sesiones de sincronización. Cada `sync_connect` toma un
    /// id único ([`SessionId`]) con el que se marcan su emisor y sus lectores de
    /// segunda pantalla.
    next_session: AtomicU64,
    /// Las sesiones de sincronización vivas y cuál es la actual, para inyectarles
    /// mensajes salientes (pedir o cortar la segunda pantalla) desde los comandos sin
    /// que éstos sean dueños del socket. `sync_connect` registra su emisor al conectar
    /// y lo retira al cortarse. Reemplaza al antiguo slot único de emisor, que al
    /// caerse CUALQUIER sesión borraba el emisor de otra que seguía conectada; ahora
    /// una sesión que se cae remueve SÓLO el suyo y, si era la actual, se elige otra
    /// viva. El `Mutex` alcanza: se clona el emisor con el candado y el `.await` del
    /// envío va con el clon ya afuera.
    sessions: Mutex<SessionTable>,
    /// Los flujos de segunda pantalla activos (los lectores del side-stream).
    /// Compartido con el sumidero que corre en el bucle de sincronización, para
    /// poder cortar un flujo desde un comando y abortarlos todos al caerse la
    /// sesión. Va en un `Arc` a propósito: el mismo registro lo ven el sumidero y
    /// los comandos.
    screencast: Arc<ScreencastManager>,
}

impl Default for ChannelState {
    fn default() -> Self {
        ChannelState {
            inner: Mutex::default(),
            clipboard_enabled: Arc::new(AtomicBool::new(true)),
            next_session: AtomicU64::new(0),
            sessions: Mutex::new(SessionTable::default()),
            screencast: Arc::new(ScreencastManager::default()),
        }
    }
}

#[derive(Default)]
struct Inner {
    /// El demonio mDNS mientras el descubrimiento está activo. Soltarlo (o
    /// `shutdown`) cierra el canal del browse y termina su hilo.
    daemon: Option<ServiceDaemon>,
    /// Escritorios vistos, por `device_id`.
    peers: HashMap<String, Discovered>,
    /// La identidad TLS del teléfono, cargada del disco la primera vez que hace
    /// falta y cacheada (generarla es caro y tiene que ser estable entre pareos).
    identity: Option<Arc<Identity>>,
    /// Hay un pareo en curso (de `pair_request` hasta que termina). Es el guardia
    /// de «uno a la vez»: se reserva ANTES de cargar la identidad y se libera recién
    /// al terminar. Se lleva aparte de `pending_confirm` a propósito: `pair_confirm`
    /// consume el `pending_confirm`, pero el pareo sigue vivo esperando al par, así
    /// que el guardia no puede depender de que esa ranura siga ocupada.
    pairing_active: bool,
    /// El canal por el que `pair_confirm` le pasa la decisión de la persona al
    /// pareo en curso. `Some` sólo mientras hay un pareo esperando confirmación.
    pending_confirm: Option<oneshot::Sender<bool>>,
    /// La cola de salida de la sesión de sincronización viva, para que `send_input`
    /// (el touchpad) mande `Message::Input` por el mismo canal pareado. `Some` sólo
    /// mientras hay una sesión establecida: `sync_connect` la publica tras el
    /// handshake y la retira al cortarse.
    session_out: Option<mpsc::Sender<Message>>,
}

impl Inner {
    /// Anota (o reemplaza) un escritorio visto. Devuelve `true` siempre: la lista
    /// que ve la interfaz cambió (apareció o se actualizó un par).
    fn remember(&mut self, d: Discovered) -> bool {
        self.peers.insert(d.peer.device_id.clone(), d);
        true
    }

    /// Olvida el escritorio cuyo servicio mDNS coincide. `true` si sacó algo, para
    /// no reemitir por un evento de salida de algo que no estaba.
    fn forget(&mut self, fullname: &str) -> bool {
        let before = self.peers.len();
        self.peers.retain(|_, d| d.fullname != fullname);
        self.peers.len() != before
    }
}

/// Por qué un evento de entrada no salió hacia el escritorio.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InputError {
    /// No hay sesión establecida con un escritorio.
    NoSession,
    /// La cola de la sesión está llena o la sesión se cerró.
    Dropped,
}

impl InputError {
    /// El código estable que ve la interfaz (`no_session` o `dropped`): no depende
    /// del idioma del mensaje, así la vista distingue «sin conexión» de «cola llena».
    pub(crate) fn code(&self) -> &'static str {
        match self {
            InputError::NoSession => "no_session",
            InputError::Dropped => "dropped",
        }
    }
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InputError::NoSession => f.write_str("no hay una sesión con el escritorio"),
            InputError::Dropped => f.write_str("la sesión no aceptó el evento"),
        }
    }
}

impl Inner {
    /// Encola un lote de eventos de entrada en la sesión viva **sin esperar**: un
    /// motion que llega tarde no sirve, así que con la cola llena se descarta en
    /// vez de bloquear el gesto o acumular latencia. El lote es **todo o nada**: se
    /// reserva lugar para todos antes de mandar el primero, de modo que un par
    /// `press`/`release` nunca se parte (un botón que quedara apretado en la PC).
    fn push_inputs(&self, events: Vec<InputEvent>) -> Result<(), InputError> {
        let tx = self.session_out.as_ref().ok_or(InputError::NoSession)?;
        if events.is_empty() {
            return Ok(());
        }
        let permits = tx
            .try_reserve_many(events.len())
            .map_err(|_| InputError::Dropped)?;
        for (permit, event) in permits.zip(events) {
            permit.send(Message::Input(event));
        }
        Ok(())
    }

    /// Retira la cola de la sesión **sólo si es la `mine`**: una sesión que termina
    /// no borra la de otra más nueva que ya la reemplazó.
    fn retire_session_out(&mut self, mine: &mpsc::Sender<Message>) {
        self.session_out.take_if(|s| s.same_channel(mine));
    }
}

/// La lista que ve la interfaz, derivada del estado. Sólo lo que anuncia cada
/// par; la dirección se queda del lado de Rust.
fn snapshot(inner: &Inner) -> Vec<PeerInfo> {
    inner.peers.values().map(|d| d.peer.clone()).collect()
}

/// Aplica un evento del browse al estado. Devuelve `true` si la lista cambió (hay
/// que reemitir), `false` si el evento no la tocó. Puro sobre el estado: el hilo
/// del browse toma el candado y llama acá.
fn apply_event(inner: &mut Inner, event: ServiceEvent) -> bool {
    match event {
        ServiceEvent::ServiceResolved(info) => match discovery::resolved(&info) {
            Some(d) => inner.remember(d),
            None => false,
        },
        // Los eventos de salida sólo traen el nombre completo del servicio, no el
        // `device_id`: se saca la entrada cuyo `fullname` coincide.
        ServiceEvent::ServiceRemoved(_, fullname) => inner.forget(&fullname),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vasak_connect_protocol::wire::{DeviceKind, PROTOCOL_VERSION};

    fn peer(id: &str) -> PeerInfo {
        PeerInfo {
            device_id: id.to_string(),
            name: format!("Escritorio {id}"),
            kind: DeviceKind::Desktop,
            protocol_version: PROTOCOL_VERSION,
            fingerprint: "AA:BB".to_string(),
            capabilities: Default::default(),
        }
    }

    fn discovered(id: &str, fullname: &str) -> Discovered {
        Discovered {
            peer: peer(id),
            addr: "192.168.1.9:5544".parse().unwrap(),
            fullname: fullname.to_string(),
        }
    }

    #[test]
    fn el_movil_habla_el_protocolo_6_que_el_escritorio_acepta() {
        // El HELLO del móvil se arma con `PROTOCOL_VERSION` (commands.rs): con la
        // 0.9 del crate valía 2 y el daemon lo rechazaba. La 0.14 subió a la 5 (suma
        // la segunda pantalla) y la 0.15 a la 6 (suma el control de entrada del KVM,
        // `Message::Input`); las dos puntas la negocian en el `Hello`.
        assert_eq!(PROTOCOL_VERSION, 6);
        assert!(vasak_connect_protocol::pure::protocol_compatible(
            PROTOCOL_VERSION
        ));
    }

    #[test]
    fn el_snapshot_lista_solo_lo_que_anuncia_cada_par() {
        let mut inner = Inner::default();
        inner.remember(discovered("a", "a.local."));
        inner.remember(discovered("b", "b.local."));
        let list = snapshot(&inner);
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|p| p.protocol_version == PROTOCOL_VERSION));
    }

    #[test]
    fn un_mismo_device_id_no_se_duplica() {
        let mut inner = Inner::default();
        inner.remember(discovered("a", "a.local."));
        // Reaparece con otro nombre de instancia pero el mismo id.
        inner.remember(discovered("a", "a-2.local."));
        assert_eq!(snapshot(&inner).len(), 1);
    }

    #[test]
    fn olvidar_por_fullname_saca_solo_el_que_coincide() {
        let mut inner = Inner::default();
        inner.remember(discovered("a", "a.local."));
        inner.remember(discovered("b", "b.local."));

        assert!(inner.forget("a.local."));
        let list = snapshot(&inner);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_id, "b");
    }

    #[test]
    fn olvidar_algo_que_no_esta_no_cambia_la_lista() {
        let mut inner = Inner::default();
        inner.remember(discovered("a", "a.local."));
        // Un evento de salida de un servicio que nunca se vio: no hay que reemitir.
        assert!(!inner.forget("fantasma.local."));
        assert_eq!(snapshot(&inner).len(), 1);
    }

    #[test]
    fn apply_event_saca_el_par_al_recibir_su_salida() {
        let mut inner = Inner::default();
        inner.remember(discovered("a", "a.local."));
        let cambio = apply_event(
            &mut inner,
            ServiceEvent::ServiceRemoved("_vasakconnect._tcp.local.".into(), "a.local.".into()),
        );
        assert!(cambio);
        assert!(snapshot(&inner).is_empty());
    }

    #[test]
    fn apply_event_ignora_los_eventos_que_no_cambian_la_lista() {
        let mut inner = Inner::default();
        // `SearchStarted` no toca la lista de descubiertos.
        let cambio = apply_event(&mut inner, ServiceEvent::SearchStarted("x".into()));
        assert!(!cambio);
    }

    // ── push_inputs (touchpad) ──────────────────────────────────────────────

    fn motion(dx: i32) -> InputEvent {
        InputEvent::PointerMotion { dx, dy: 0 }
    }

    #[test]
    fn sin_sesion_el_evento_de_entrada_da_error() {
        let inner = Inner::default();
        assert_eq!(
            inner.push_inputs(vec![motion(1)]),
            Err(InputError::NoSession)
        );
    }

    #[test]
    fn con_sesion_el_evento_se_encola_como_mensaje_input() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut inner = Inner::default();
        inner.session_out = Some(tx);
        inner.push_inputs(vec![motion(7)]).unwrap();
        assert_eq!(rx.try_recv().unwrap(), Message::Input(motion(7)));
    }

    #[test]
    fn con_la_cola_llena_el_evento_se_descarta_sin_bloquear() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut inner = Inner::default();
        inner.session_out = Some(tx);
        inner.push_inputs(vec![motion(1)]).unwrap();
        // Sin `await`: si bloqueara, la prueba se colgaría en vez de devolver.
        assert_eq!(inner.push_inputs(vec![motion(2)]), Err(InputError::Dropped));
        // Lo encolado antes sigue ahí, intacto, y lo descartado no entró.
        assert_eq!(rx.try_recv().unwrap(), Message::Input(motion(1)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn con_la_sesion_cerrada_el_evento_se_descarta() {
        let (tx, rx) = mpsc::channel(4);
        let mut inner = Inner::default();
        inner.session_out = Some(tx);
        drop(rx);
        assert_eq!(inner.push_inputs(vec![motion(1)]), Err(InputError::Dropped));
    }

    #[test]
    fn un_lote_que_no_entra_no_encola_nada() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut inner = Inner::default();
        inner.session_out = Some(tx);
        // Hay lugar para uno solo: el lote de dos se descarta entero, no a medias.
        assert_eq!(
            inner.push_inputs(vec![motion(1), motion(2)]),
            Err(InputError::Dropped)
        );
        assert!(rx.try_recv().is_err());
        // Y el lugar no quedó reservado: un evento suelto sigue entrando.
        inner.push_inputs(vec![motion(3)]).unwrap();
        assert_eq!(rx.try_recv().unwrap(), Message::Input(motion(3)));
    }

    #[test]
    fn un_lote_con_lugar_entra_entero_y_en_orden() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut inner = Inner::default();
        inner.session_out = Some(tx);
        inner.push_inputs(vec![motion(1), motion(2)]).unwrap();
        assert_eq!(rx.try_recv().unwrap(), Message::Input(motion(1)));
        assert_eq!(rx.try_recv().unwrap(), Message::Input(motion(2)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn retirar_una_cola_vieja_no_borra_la_de_la_sesion_nueva() {
        let (vieja, _rx_vieja) = mpsc::channel(1);
        let (nueva, mut rx_nueva) = mpsc::channel(1);
        let mut inner = Inner::default();
        inner.session_out = Some(nueva.clone());
        // La sesión vieja termina tarde, cuando la nueva ya publicó la suya.
        inner.retire_session_out(&vieja);
        inner.push_inputs(vec![motion(5)]).unwrap();
        assert_eq!(rx_nueva.try_recv().unwrap(), Message::Input(motion(5)));
    }

    #[test]
    fn retirar_la_cola_propia_deja_la_sesion_sin_destino() {
        let (tx, _rx) = mpsc::channel(1);
        let mut inner = Inner::default();
        inner.session_out = Some(tx.clone());
        inner.retire_session_out(&tx);
        assert!(inner.session_out.is_none());
        assert_eq!(
            inner.push_inputs(vec![motion(1)]),
            Err(InputError::NoSession)
        );
    }

    #[test]
    fn el_codigo_del_error_distingue_sin_sesion_de_cola_llena() {
        assert_eq!(InputError::NoSession.code(), "no_session");
        assert_eq!(InputError::Dropped.code(), "dropped");
    }

    #[test]
    fn los_errores_de_entrada_se_explican_en_castellano() {
        assert_eq!(
            InputError::NoSession.to_string(),
            "no hay una sesión con el escritorio"
        );
        assert_eq!(
            InputError::Dropped.to_string(),
            "la sesión no aceptó el evento"
        );
    }
}
