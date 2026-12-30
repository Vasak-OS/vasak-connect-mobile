//! La segunda pantalla del lado del teléfono: recibir el flujo de video que el
//! escritorio transmite de una salida headless y empujarlo al webview.
//!
//! El teléfono es un **display tonto** (decisión 11 del diseño, ancla
//! `vasak-connect#28`): pide la segunda pantalla con su propia geometría, el
//! escritorio crea una salida headless de ese tamaño, la captura y la transmite
//! como video; acá sólo se despaquetizan los marcos y se pintan. En este corte el
//! códec es MJPEG ([`vasak_connect_protocol::wire::ScreencastCodec::Mjpeg`]): cada
//! marco es un JPEG completo y autocontenido, así que el display real es un `<img>`
//! en el WebView (lo hace la capa Vue), sin decodificación nativa ni por hardware.
//!
//! Lo que vive acá se parte en dos: la **despaquetización pura**
//! ([`FrameDepacketizer`]) —dado un buffer, extrae los marcos completos por el
//! prefijo de largo de 4 bytes big-endian, maneja marcos partidos entre lecturas y
//! no reserva memoria por un largo enorme— que es la parte probable sin red ni
//! Tauri; y el **sumidero** ([`ScreencastSink`]) que el bucle de sincronización
//! invoca al llegar un ofrecimiento, cuya implementación real (abrir el side-stream,
//! leer, emitir el evento) vive en `commands.rs`, la capa que la puerta de cobertura
//! excluye.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use vasak_connect_protocol::wire::ScreencastCodec;

/// Tope de un marco de video, en bytes. Un marco que anuncie más se rechaza sin
/// reservar la memoria que pide: así un escritorio (o algo que se haga pasar por
/// uno) no tira la app anunciando un largo enorme.
///
/// A diferencia del tope de los mensajes de control
/// ([`vasak_connect_protocol::pure::MAX_FRAME`], 1 MiB), un marco de video es una
/// imagen de pantalla completa: un JPEG de 4K con buena calidad puede pasar el
/// mega. 16 MiB deja lugar de sobra para eso y sigue acotando la memoria.
pub const MAX_SCREENCAST_FRAME: usize = 16 * 1024 * 1024;

/// Cuánto se lee del socket de una. No cambia la semántica —la despaquetización
/// reensambla marcos partidos entre lecturas—, sólo cuántas llamadas al socket.
const READ_CHUNK: usize = 64 * 1024;

/// Cuánto se espera, como mucho, cada marco COMPLETO antes de dar el flujo por
/// muerto. Acota el primer marco (un escritorio que completa el TLS pero no manda
/// ningún JPEG no deja el overlay en blanco para siempre) y también los siguientes
/// (un escritorio que deja de emitir no congela el último cuadro indefinidamente). El
/// escritorio transmite MJPEG a la cadencia pedida (decenas de marcos por segundo),
/// así que un hueco de este orden sólo pasa si el flujo murió; el plazo se reinicia
/// con cada marco completo. Al vencer, `pump_stream` corta con [`ScreencastError::Timeout`].
const FRAME_DEADLINE: Duration = Duration::from_secs(10);

/// Por qué no se pudo despaquetizar el flujo. Todo es dato de red: la respuesta es
/// cortar el flujo, nunca entrar en pánico.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepacketizeError {
    /// El marco anuncia más que [`MAX_SCREENCAST_FRAME`].
    TooLarge(usize),
    /// Un marco de largo cero: no hay JPEG que entregar. Es una violación del
    /// contrato (cada marco es un JPEG completo), así que se corta.
    Empty,
}

impl std::fmt::Display for DepacketizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DepacketizeError::TooLarge(len) => write!(
                f,
                "el marco anuncia {len} bytes, más que el tope de {MAX_SCREENCAST_FRAME}"
            ),
            DepacketizeError::Empty => write!(f, "marco de video de largo cero"),
        }
    }
}

impl std::error::Error for DepacketizeError {}

/// Reensambla los marcos de video del side-stream a partir de los trozos que se
/// leen del socket.
///
/// El flujo es una secuencia de marcos, cada uno con un prefijo de largo de 4 bytes
/// **big-endian** seguido de ese tanto de bytes (un JPEG completo cuando el códec es
/// MJPEG). Una lectura del socket puede traer medio marco, un marco justo, o varios
/// y el principio del siguiente: esto acumula lo que llega y entrega los marcos
/// completos a medida que se arman, guardando el resto para la próxima lectura.
///
/// Es puro: no toca la red ni Tauri, así se prueba alimentándolo con trozos y
/// mirando qué marcos devuelve.
pub struct FrameDepacketizer {
    /// Lo leído que todavía no completó un marco.
    buffer: Vec<u8>,
    max_frame: usize,
}

impl FrameDepacketizer {
    /// Con el tope por omisión ([`MAX_SCREENCAST_FRAME`]).
    pub fn new() -> Self {
        Self::with_max_frame(MAX_SCREENCAST_FRAME)
    }

    /// Con un tope de marco a medida (para las pruebas, que no quieren armar 16 MiB
    /// para ver el rechazo).
    pub fn with_max_frame(max_frame: usize) -> Self {
        FrameDepacketizer {
            buffer: Vec::new(),
            max_frame,
        }
    }

    /// Alimenta un trozo recién leído del socket y devuelve los marcos JPEG
    /// completos que quedaron disponibles: cero (el marco todavía no terminó de
    /// llegar), uno, o varios (la lectura trajo más de uno). Lo que sobra de un
    /// marco a medio llegar queda guardado para la próxima llamada.
    ///
    /// Un largo anunciado inválido (cero, o por encima del tope) corta: devuelve el
    /// error y deja el acumulador listo para descartarse junto con el flujo.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, DepacketizeError> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();
        // Se avanza un cursor sobre el acumulado y se vacía una sola vez al final,
        // en lugar de recortar el frente por cada marco.
        let mut consumed = 0;
        loop {
            let available = self.buffer.len() - consumed;
            // Sin la cabecera completa todavía no se sabe el largo: se espera a la
            // próxima lectura.
            if available < 4 {
                break;
            }
            let header = [
                self.buffer[consumed],
                self.buffer[consumed + 1],
                self.buffer[consumed + 2],
                self.buffer[consumed + 3],
            ];
            let len = u32::from_be_bytes(header) as usize;
            if len == 0 {
                self.buffer.drain(0..consumed);
                return Err(DepacketizeError::Empty);
            }
            if len > self.max_frame {
                self.buffer.drain(0..consumed);
                return Err(DepacketizeError::TooLarge(len));
            }
            // El cuerpo todavía no llegó entero: se espera.
            if available - 4 < len {
                break;
            }
            let start = consumed + 4;
            frames.push(self.buffer[start..start + len].to_vec());
            consumed = start + len;
        }
        self.buffer.drain(0..consumed);
        Ok(frames)
    }
}

impl Default for FrameDepacketizer {
    fn default() -> Self {
        Self::new()
    }
}

/// El ofrecimiento de segunda pantalla ya aceptado: a dónde conectarse y con qué
/// códec llega el video. Se arma del [`vasak_connect_protocol::wire::Message::ScreencastOffer`]
/// que manda el escritorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreencastStream {
    /// Identifica el flujo, para casar el ofrecimiento con el corte
    /// ([`vasak_connect_protocol::wire::Message::ScreencastStop`]).
    pub id: String,
    /// Puerto TCP del side-stream, en la misma dirección que la sesión de control.
    pub payload_port: u16,
    pub codec: ScreencastCodec,
    /// El `request_id` que el escritorio eco de nuestro `ScreencastRequest`, cuando lo
    /// trae: identifica a CUÁL de los pedidos armados de la sesión responde esta oferta.
    /// `None` contra un escritorio viejo (anterior al eco) o una oferta sin pedido del
    /// teléfono; en ese caso el sumidero cae al apareo por sesión, sin correlación.
    pub request_id: Option<String>,
}

/// Qué hace el bucle de sincronización con los mensajes de segunda pantalla que
/// llegan del escritorio. Detrás de un trait para que [`super::sync::run_loop`] sea
/// probable sin red ni Tauri: las pruebas pasan un doble que anota las llamadas, y
/// `commands.rs` pasa el sumidero real que abre el side-stream y emite al webview.
///
/// Las dos operaciones son de mejor esfuerzo y no bloquean el bucle: un fallo al
/// abrir el flujo no cae la sesión de sincronización.
pub trait ScreencastSink {
    /// El escritorio ofreció un flujo (llegó un `ScreencastOffer`): abrirlo y
    /// empezar a recibir los marcos.
    fn start(&self, stream: ScreencastStream);
    /// Cortar el flujo con este id (lo pidió el escritorio con un `ScreencastStop`,
    /// o se cortó localmente).
    fn stop(&self, id: &str);
}

/// Sumidero nulo: descarta los ofrecimientos. Lo usan los contextos que no
/// consumen la segunda pantalla —las pruebas del portapapeles, que no la ejercen—
/// para no tener que armar un doble.
impl ScreencastSink for () {
    fn start(&self, _stream: ScreencastStream) {}
    fn stop(&self, _id: &str) {}
}

/// Por qué terminó el bombeo del side-stream.
#[derive(Debug)]
pub enum ScreencastError {
    Io(std::io::Error),
    Depacketize(DepacketizeError),
    /// No llegó un marco completo dentro de [`FRAME_DEADLINE`]: el escritorio no
    /// manda video (nunca empezó, o dejó de hacerlo). Se corta el flujo.
    Timeout,
}

impl std::fmt::Display for ScreencastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScreencastError::Io(err) => write!(f, "{err}"),
            ScreencastError::Depacketize(err) => write!(f, "{err}"),
            ScreencastError::Timeout => write!(
                f,
                "el escritorio no mandó un marco de video a tiempo ({} s)",
                FRAME_DEADLINE.as_secs()
            ),
        }
    }
}

impl std::error::Error for ScreencastError {}

/// Lee el side-stream de principio a fin, despaquetiza los marcos y entrega cada
/// JPEG completo a `on_frame`. Termina `Ok(())` cuando el escritorio cierra el flujo
/// (EOF limpio) y con error ante un corte de red o un marco inválido.
///
/// Genérico sobre el lector para probarlo con un `duplex` en memoria, sin TLS: la
/// despaquetización ya es pura, y esto es el bucle fino que la alimenta desde el
/// socket. La emisión al webview la pone quien llama en `on_frame`, así esta función
/// no conoce Tauri.
pub async fn pump_stream<R, F>(reader: &mut R, mut on_frame: F) -> Result<(), ScreencastError>
where
    R: AsyncRead + Unpin,
    F: FnMut(&[u8]),
{
    let mut depacketizer = FrameDepacketizer::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        // Cada marco completo tiene un plazo acotado: una lectura que no completa
        // ninguno sigue dentro del mismo plazo, y el plazo se reinicia recién al
        // entregar un marco. Así un escritorio que completa el TLS pero no manda video
        // (ni el primer marco ni los siguientes) no bloquea para siempre.
        let batch = match tokio::time::timeout(
            FRAME_DEADLINE,
            next_frames(reader, &mut depacketizer, &mut chunk),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => return Err(ScreencastError::Timeout),
        };
        match batch {
            // EOF: el escritorio cerró el flujo. Cierre limpio.
            None => return Ok(()),
            Some(frames) => {
                for frame in frames {
                    on_frame(&frame);
                }
            }
        }
    }
}

/// Lee del socket hasta completar al menos un marco (los devuelve en `Some`) o hasta
/// EOF (`None`). Una lectura que todavía no completa ningún marco no termina la
/// espera: se sigue leyendo, para que el plazo de [`pump_stream`] mida el tiempo
/// hasta el próximo marco COMPLETO, no entre lecturas sueltas.
async fn next_frames<R>(
    reader: &mut R,
    depacketizer: &mut FrameDepacketizer,
    chunk: &mut [u8],
) -> Result<Option<Vec<Vec<u8>>>, ScreencastError>
where
    R: AsyncRead + Unpin,
{
    loop {
        let read = reader.read(chunk).await.map_err(ScreencastError::Io)?;
        if read == 0 {
            return Ok(None);
        }
        let frames = depacketizer
            .push(&chunk[..read])
            .map_err(ScreencastError::Depacketize)?;
        if !frames.is_empty() {
            return Ok(Some(frames));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// Un marco con su prefijo de largo big-endian, como lo transmite el escritorio.
    fn framed(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn un_marco_justo_entra_entero() {
        let mut dep = FrameDepacketizer::new();
        let frames = dep.push(&framed(b"jpeg-uno")).unwrap();
        assert_eq!(frames, vec![b"jpeg-uno".to_vec()]);
    }

    #[test]
    fn el_prefijo_de_largo_es_big_endian() {
        // 0x0000_0102 = 258 bytes; en little-endian sería 0x0201_0000 y no entraría.
        let body = vec![7u8; 258];
        let mut wire = vec![0, 0, 1, 2];
        wire.extend_from_slice(&body);
        let frames = FrameDepacketizer::new().push(&wire).unwrap();
        assert_eq!(frames, vec![body]);
    }

    #[test]
    fn varios_marcos_en_una_sola_lectura_salen_en_orden() {
        let mut wire = framed(b"a");
        wire.extend(framed(b"bb"));
        wire.extend(framed(b"ccc"));
        let frames = FrameDepacketizer::new().push(&wire).unwrap();
        assert_eq!(frames, vec![b"a".to_vec(), b"bb".to_vec(), b"ccc".to_vec()]);
    }

    #[test]
    fn un_marco_partido_en_dos_lecturas_se_reensambla() {
        let wire = framed(b"0123456789");
        let (a, b) = wire.split_at(8);
        let mut dep = FrameDepacketizer::new();
        assert!(dep.push(a).unwrap().is_empty());
        assert_eq!(dep.push(b).unwrap(), vec![b"0123456789".to_vec()]);
    }

    #[test]
    fn la_cabecera_partida_entre_lecturas_se_reensambla() {
        let wire = framed(b"hola");
        let mut dep = FrameDepacketizer::new();
        // Dos bytes de cabecera, luego uno, luego el resto: nunca hay 4 de una vez.
        assert!(dep.push(&wire[..2]).unwrap().is_empty());
        assert!(dep.push(&wire[2..3]).unwrap().is_empty());
        assert_eq!(dep.push(&wire[3..]).unwrap(), vec![b"hola".to_vec()]);
    }

    #[test]
    fn un_marco_llegado_byte_a_byte_se_reensambla() {
        let wire = framed(b"xyz");
        let mut dep = FrameDepacketizer::new();
        let mut out = Vec::new();
        for byte in &wire {
            out.extend(dep.push(std::slice::from_ref(byte)).unwrap());
        }
        assert_eq!(out, vec![b"xyz".to_vec()]);
    }

    #[test]
    fn un_largo_cero_es_error_de_marco_vacio() {
        let err = FrameDepacketizer::new().push(&[0, 0, 0, 0]).unwrap_err();
        assert_eq!(err, DepacketizeError::Empty);
    }

    #[test]
    fn un_largo_sobre_el_tope_es_error_sin_reservar_memoria() {
        let mut dep = FrameDepacketizer::with_max_frame(8);
        let err = dep.push(&9u32.to_be_bytes()).unwrap_err();
        assert_eq!(err, DepacketizeError::TooLarge(9));
    }

    #[test]
    fn un_largo_justo_en_el_tope_se_acepta() {
        let mut dep = FrameDepacketizer::with_max_frame(4);
        assert_eq!(dep.push(&framed(b"abcd")).unwrap(), vec![b"abcd".to_vec()]);
    }

    #[test]
    fn un_largo_enorme_anunciado_se_rechaza_con_el_tope_por_omision() {
        let err = FrameDepacketizer::new()
            .push(&u32::MAX.to_be_bytes())
            .unwrap_err();
        assert_eq!(err, DepacketizeError::TooLarge(u32::MAX as usize));
    }

    #[test]
    fn con_la_cola_de_otro_marco_se_entrega_el_completo_y_se_guarda_el_resto() {
        let mut wire = framed(b"uno");
        let segundo = framed(b"dos-dos");
        wire.extend_from_slice(&segundo[..6]); // cabecera + 2 bytes del segundo
        let mut dep = FrameDepacketizer::new();
        assert_eq!(dep.push(&wire).unwrap(), vec![b"uno".to_vec()]);
        // El resto del segundo llega después y completa lo guardado.
        assert_eq!(dep.push(&segundo[6..]).unwrap(), vec![b"dos-dos".to_vec()]);
    }

    #[test]
    fn tras_un_marco_valido_un_largo_invalido_en_otra_lectura_corta() {
        let mut dep = FrameDepacketizer::with_max_frame(8);
        assert_eq!(dep.push(&framed(b"ok")).unwrap(), vec![b"ok".to_vec()]);
        assert_eq!(
            dep.push(&100u32.to_be_bytes()).unwrap_err(),
            DepacketizeError::TooLarge(100)
        );
    }

    #[tokio::test]
    async fn el_bombeo_entrega_los_marcos_y_cierra_ok_en_eof_limpio() {
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut wire = framed(b"uno");
        wire.extend(framed(b"dos"));
        tx.write_all(&wire).await.unwrap();
        drop(tx); // EOF limpio

        let mut recibidos: Vec<Vec<u8>> = Vec::new();
        let res = pump_stream(&mut rx, |f| recibidos.push(f.to_vec())).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(recibidos, vec![b"uno".to_vec(), b"dos".to_vec()]);
    }

    #[tokio::test]
    async fn el_bombeo_reensambla_un_marco_escrito_en_trozos() {
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let wire = framed(b"partido");
        let escritor = tokio::spawn(async move {
            for trozo in wire.chunks(3) {
                tx.write_all(trozo).await.unwrap();
                tx.flush().await.unwrap();
            }
        });
        let mut recibidos: Vec<Vec<u8>> = Vec::new();
        pump_stream(&mut rx, |f| recibidos.push(f.to_vec()))
            .await
            .unwrap();
        escritor.await.unwrap();
        assert_eq!(recibidos, vec![b"partido".to_vec()]);
    }

    #[tokio::test]
    async fn el_bombeo_con_marco_de_largo_cero_es_error() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&[0, 0, 0, 0]).await.unwrap();
        let mut n = 0;
        let res = pump_stream(&mut rx, |_| n += 1).await;
        assert!(matches!(
            res,
            Err(ScreencastError::Depacketize(DepacketizeError::Empty))
        ));
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn el_bombeo_con_largo_sobre_el_tope_es_error() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        let res = pump_stream(&mut rx, |_| {}).await;
        assert!(matches!(
            res,
            Err(ScreencastError::Depacketize(DepacketizeError::TooLarge(_)))
        ));
    }

    #[tokio::test]
    async fn el_bombeo_con_un_marco_invalido_en_la_misma_lectura_corta_sin_entregar() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        let mut wire = framed(b"bueno");
        wire.extend_from_slice(&[0, 0, 0, 0]);
        tx.write_all(&wire).await.unwrap();
        let mut recibidos: Vec<Vec<u8>> = Vec::new();
        let res = pump_stream(&mut rx, |f| recibidos.push(f.to_vec())).await;
        // El marco bueno y el vacío llegan en la misma lectura: el vacío corta antes
        // de entregar, así que se documenta que no se entrega nada de esa lectura.
        assert!(res.is_err());
        assert!(recibidos.is_empty());
    }

    #[test]
    fn el_tope_por_omision_es_de_16_mib_y_un_marco_justo_en_el_tope_no_se_rechaza() {
        assert_eq!(MAX_SCREENCAST_FRAME, 16 * 1024 * 1024);
        let mut dep = FrameDepacketizer::new();
        let largo = (MAX_SCREENCAST_FRAME as u32).to_be_bytes();
        // Un largo justo en el tope no es error: sólo espera el cuerpo.
        assert!(dep.push(&largo).unwrap().is_empty());
        let mut dep = FrameDepacketizer::new();
        let err = dep
            .push(&((MAX_SCREENCAST_FRAME as u32) + 1).to_be_bytes())
            .unwrap_err();
        assert_eq!(err, DepacketizeError::TooLarge(MAX_SCREENCAST_FRAME + 1));
    }

    #[test]
    fn una_lectura_vacia_no_entrega_nada_ni_rompe_lo_acumulado() {
        let wire = framed(b"abc");
        let mut dep = FrameDepacketizer::new();
        assert!(dep.push(&wire[..5]).unwrap().is_empty());
        assert!(dep.push(&[]).unwrap().is_empty());
        assert_eq!(dep.push(&wire[5..]).unwrap(), vec![b"abc".to_vec()]);
    }

    #[test]
    fn el_marco_siguiente_a_uno_completo_se_arma_en_lecturas_posteriores() {
        let mut dep = FrameDepacketizer::new();
        let mut wire = framed(b"1");
        wire.extend_from_slice(&[0, 0]); // media cabecera del siguiente
        assert_eq!(dep.push(&wire).unwrap(), vec![b"1".to_vec()]);
        assert_eq!(dep.push(&[0, 2, b'h', b'i']).unwrap(), vec![b"hi".to_vec()]);
    }

    #[test]
    fn los_mensajes_de_error_dicen_que_paso() {
        assert!(DepacketizeError::Empty.to_string().contains("largo cero"));
        let msg = DepacketizeError::TooLarge(99).to_string();
        assert!(msg.contains("99"), "{msg}");
        let io = ScreencastError::Io(std::io::Error::other("se cayo la red"));
        assert!(io.to_string().contains("se cayo la red"));
        let dep = ScreencastError::Depacketize(DepacketizeError::Empty);
        assert!(dep.to_string().contains("largo cero"));
    }

    #[test]
    fn el_sumidero_nulo_descarta_ofrecimientos_y_cortes() {
        let sink = ();
        sink.start(ScreencastStream {
            id: "x".to_string(),
            payload_port: 1,
            codec: ScreencastCodec::Mjpeg,
            request_id: None,
        });
        sink.stop("x");
    }

    #[tokio::test]
    async fn el_bombeo_con_eof_a_mitad_de_marco_cierra_ok_sin_entregar_el_incompleto() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        let mut wire = framed(b"entero");
        wire.extend_from_slice(&framed(b"cortado")[..6]);
        tx.write_all(&wire).await.unwrap();
        drop(tx);
        let mut recibidos: Vec<Vec<u8>> = Vec::new();
        let res = pump_stream(&mut rx, |f| recibidos.push(f.to_vec())).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(recibidos, vec![b"entero".to_vec()]);
    }

    #[tokio::test]
    async fn el_bombeo_sin_datos_cierra_ok_sin_marcos() {
        let (tx, mut rx) = tokio::io::duplex(8);
        drop(tx);
        let mut n = 0;
        pump_stream(&mut rx, |_| n += 1).await.unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn el_bombeo_propaga_el_error_de_lectura_como_io() {
        struct Roto;
        impl AsyncRead for Roto {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::other("reset")))
            }
        }
        let res = pump_stream(&mut Roto, |_| {}).await;
        assert!(matches!(res, Err(ScreencastError::Io(_))), "{res:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn un_lector_que_conecta_y_no_manda_nada_termina_en_timeout_al_vencer_el_plazo() {
        // El extremo escritor queda vivo: no hay EOF ni datos, sólo silencio. Con el
        // reloj pausado el plazo corre en tiempo virtual, sin colgar la suite 10 s.
        let (_tx, mut rx) = tokio::io::duplex(64);
        let inicio = tokio::time::Instant::now();
        let mut marcos = 0;
        let res = pump_stream(&mut rx, |_| marcos += 1).await;
        assert!(matches!(res, Err(ScreencastError::Timeout)), "{res:?}");
        assert_eq!(marcos, 0);
        assert_eq!(inicio.elapsed(), FRAME_DEADLINE);
    }

    #[tokio::test(start_paused = true)]
    async fn un_marco_a_medias_no_reinicia_el_plazo_y_termina_en_timeout() {
        // Llega la cabecera de un marco de 100 bytes y nada más: sin marco completo
        // el plazo no se reinicia.
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&100u32.to_be_bytes()).await.unwrap();
        let res = pump_stream(&mut rx, |_| {}).await;
        assert!(matches!(res, Err(ScreencastError::Timeout)), "{res:?}");
    }
}
