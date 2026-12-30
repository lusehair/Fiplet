//! Configuration for the light version: the Radio France open API token, the
//! last station and the fip-server, persisted in `settings.json`.

use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// GraphQL endpoint of the Radio France open API. The token is sent in the
/// `x-token` header (never in the URL, which ends up in proxy/server logs).
pub const GRAPHQL_ENDPOINT: &str = "https://openapi.radiofrance.fr/v1/graphql";

/// Settings persisted in `settings.json`.
#[derive(Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub token: String,
    /// Index (in `stations::STATIONS`) of the last station the user selected,
    /// restored on the next launch. Defaults to 0 (FIP).
    #[serde(default)]
    pub last_station: usize,
    /// IP or URL of the fip-server, and its `API_KEY` (see `server.rs`). Builds
    /// that don't use them keep them.
    #[serde(default)]
    pub server_address: String,
    #[serde(default)]
    pub server_token: String,
}

/// Data directory of the light app (independent from the full version):
/// `~/Library/Application Support/fip-menubar-light`. Never falls back to the
/// current directory (which is `/` for an app bundle).
pub fn data_dir() -> PathBuf {
    let base = dirs::data_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Library/Application Support")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("fip-menubar-light");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

/// Path to the JSON file of liked tracks.
pub fn likes_json_path() -> PathBuf {
    data_dir().join("likes.json")
}

/// True on the very first launch (as long as `settings.json` does not exist).
/// Used to open the Settings window (API key entry) only once: as soon as the
/// user saves, the file exists and the window no longer reopens.
pub fn needs_onboarding() -> bool {
    !settings_path().exists()
}

/// Current settings (default values if there are none, or if unreadable).
pub fn load_settings() -> Settings {
    read_settings().unwrap_or_else(|e| {
        log!("settings: failed to read: {e}");
        Settings::default()
    })
}

fn read_settings() -> io::Result<Settings> {
    Ok(read_json(&settings_path())?.unwrap_or_default())
}

/// Reads a JSON file; `None` if there isn't any.
///
/// A file that makes no sense also counts as none, but it is moved aside first:
/// the next save would otherwise destroy what the user may still want to
/// recover. An `Err` means that the file is there but cannot be read right now:
/// don't write over it.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Some(value)),
        Err(e) => {
            let aside = path.with_extension(format!("corrupt-{}.json", now_secs()));
            std::fs::rename(path, &aside)?;
            log!("{}: {e}; kept as {}", path.display(), aside.display());
            Ok(None)
        }
    }
}

/// Unix timestamp, in seconds.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn save_settings(settings: &Settings) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(settings)?;
    write_atomic(&settings_path(), &json)
}

/// Writes `bytes` to `path` atomically (temp file + rename, so a crash never
/// leaves a truncated file) and readable by the owner only (0600: the settings
/// hold the API token).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    // Tighten an existing file created before this permission policy.
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
    std::fs::rename(&tmp, path)
}

/// Index of the last station the user selected (0/FIP if unset).
pub fn last_station() -> usize {
    load_settings().last_station
}

/// Persists the last selected station, preserving the rest of the settings
/// (notably the API token). No-op if unchanged.
pub fn save_last_station(index: usize) {
    let saved = read_settings().and_then(|mut settings| {
        if settings.last_station == index {
            return Ok(());
        }
        settings.last_station = index;
        save_settings(&settings)
    });
    if let Err(e) = saved {
        log!("settings: failed to save the station: {e}");
    }
}

/// API token: settings > environment variable > none (empty string).
///
/// The key is optional: track info comes from the unauthenticated `livemeta`
/// API by default. The key only serves FIP Cultes (not on `livemeta`) and as
/// a fallback when `livemeta` fails.
pub fn api_token() -> String {
    let from_settings = load_settings().token;
    if !from_settings.trim().is_empty() {
        return from_settings.trim().to_string();
    }
    std::env::var("RADIOFRANCE_TOKEN")
        .map(|t| t.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn settings_tolerate_missing_fields() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.token, "");
        assert_eq!(s.last_station, 0);
        let s: Settings = serde_json::from_str(r#"{"token":"abc"}"#).unwrap();
        assert_eq!(s.token, "abc");
    }

    #[test]
    fn write_atomic_is_private_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("fiplet-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        write_atomic(&path, b"{\"token\":\"x\"}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"token\":\"x\"}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!path.with_extension("tmp").exists());
        // Overwrite keeps the file private and replaces the content wholesale.
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_files_are_kept_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("fiplet-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("likes.json");
        assert!(read_json::<Vec<u32>>(&path).unwrap().is_none());

        std::fs::write(&path, "[1, 2").unwrap();
        assert!(read_json::<Vec<u32>>(&path).unwrap().is_none());
        assert!(!path.exists());
        let kept: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(kept[0].path()).unwrap(), b"[1, 2");

        write_atomic(&path, b"[3]").unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap().unwrap(), [3]);

        // There, but unreadable: an error, so that callers don't replace it.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read_json::<Vec<u32>>(&path).is_err());
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
