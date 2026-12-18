//! Las preferencias del canal, persistidas en el teléfono.
//!
//! Por ahora una sola: si la sincronización del portapapeles está encendida. Es
//! un interruptor del usuario, así que tiene que sobrevivir al reinicio de la app;
//! se guarda en un JSON del directorio privado (sandbox de la app), con el mismo
//! patrón atómico que [`super::store`] —escribir un temporal entero y renombrarlo
//! sobre el archivo real—, para que un corte a mitad de escritura no deje el
//! archivo truncado.
//!
//! No guarda nada sensible (sólo un booleano de preferencia), así que no necesita
//! cifrado.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Las preferencias del canal. Los campos llevan su valor por omisión al faltar,
/// para que una versión vieja del archivo (sin un campo nuevo) siga cargando.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    /// Si el portapapeles se sincroniza con el escritorio. Por omisión encendido:
    /// el comportamiento de siempre. Apagado, el bucle de sincronización no sondea
    /// ni empuja el portapapeles propio ni escribe el que llega del escritorio.
    #[serde(default = "default_enabled")]
    pub clipboard_sync_enabled: bool,
}

/// El valor por omisión de `clipboard_sync_enabled`: encendido.
fn default_enabled() -> bool {
    true
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            clipboard_sync_enabled: default_enabled(),
        }
    }
}

const FILE: &str = "prefs.json";
/// El temporal de la escritura atómica. Se escribe entero y recién después se
/// renombra sobre `prefs.json`.
const FILE_TMP: &str = "prefs.json.tmp";

/// Carga las preferencias. Si el archivo no está, no se puede leer o no parsea,
/// devuelve las de por omisión (portapapeles encendido): una preferencia ilegible
/// no debe impedir arrancar.
///
/// Es «falla al default», igual que [`super::store`]. Para una preferencia de
/// privacidad se consideró lo contrario —caer a «apagado» ante un archivo
/// ilegible—, pero se descartó: con la escritura atómica (`write` + `rename`) el
/// archivo no queda corrupto a mitad de camino, así que el caso realista es un
/// error de lectura transitorio, y caer a «apagado» ahí dejaría a quien tiene el
/// sync encendido sin sincronizar y sin saber por qué. El default encendido
/// coincide con el de primer arranque y con la convención del repo. (El riesgo
/// simétrico —quien lo apagó lo recupera encendido tras una corrupción— es, por lo
/// anterior, improbable.)
pub async fn load(dir: &Path) -> Prefs {
    match tokio::fs::read(dir.join(FILE)).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Prefs::default(),
    }
}

/// Persiste las preferencias de forma atómica: escribe un temporal completo y lo
/// renombra sobre el archivo real. El `rename` en el mismo directorio es atómico,
/// así que `load` ve o las viejas enteras o las nuevas enteras, nunca a medias.
pub async fn save(dir: &Path, prefs: &Prefs) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(prefs).expect("Prefs siempre serializa");
    tokio::fs::create_dir_all(dir).await?;
    let tmp = dir.join(FILE_TMP);
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, dir.join(FILE)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(nombre: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vcm-prefs-{nombre}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn sin_archivo_el_portapapeles_viene_encendido() {
        let dir = temp_dir("none");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let prefs = load(&dir).await;
        assert!(prefs.clipboard_sync_enabled);
        assert_eq!(prefs, Prefs::default());
    }

    #[tokio::test]
    async fn guardar_apagado_y_volver_a_leer_conserva_el_apagado() {
        let dir = temp_dir("rw");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        save(
            &dir,
            &Prefs {
                clipboard_sync_enabled: false,
            },
        )
        .await
        .unwrap();
        assert!(!load(&dir).await.clipboard_sync_enabled);
        // Y volver a encender también persiste.
        save(&dir, &Prefs::default()).await.unwrap();
        assert!(load(&dir).await.clipboard_sync_enabled);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn un_archivo_corrupto_se_lee_como_el_default() {
        let dir = temp_dir("corrupt");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join(FILE), b"{ esto no es json")
            .await
            .unwrap();
        assert!(load(&dir).await.clipboard_sync_enabled);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn un_archivo_sin_el_campo_se_lee_encendido() {
        let dir = temp_dir("empty-obj");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join(FILE), b"{}").await.unwrap();
        assert!(load(&dir).await.clipboard_sync_enabled);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
