//! Persistent file-backed token storage for servers.
//!
//! The desktop build uses the OS keyring. A headless Linux server has no
//! Secret Service/DBus session, so the portal token pair is stored as one
//! owner-only JSON file (`portal-session.json`) inside the config directory.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
pub struct StoreError(pub &'static str);

pub type StoreResult<T> = Result<T, StoreError>;

pub trait TokenStore: Send + Sync {
    fn load(&self) -> StoreResult<Option<String>>;
    fn save(&self, value: &str) -> StoreResult<()>;
    fn clear(&self) -> StoreResult<()>;
}

fn session_path() -> PathBuf {
    crate::config::Store::config_dir().join("portal-session.json")
}

fn restrict_permissions(path: &std::path::Path) -> StoreResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|_| StoreError("portal_session_chmod_failed"))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub struct FileTokenStore {
    path: PathBuf,
}

impl FileTokenStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_store() -> Self {
        Self::new(session_path())
    }
}

impl TokenStore for FileTokenStore {
    fn load(&self) -> StoreResult<Option<String>> {
        match fs::read_to_string(&self.path) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(StoreError("portal_session_read_failed")),
        }
    }

    fn save(&self, value: &str) -> StoreResult<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|_| StoreError("portal_session_write_failed"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        fs::write(&self.path, value).map_err(|_| StoreError("portal_session_write_failed"))?;
        restrict_permissions(&self.path)
    }

    fn clear(&self) -> StoreResult<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(StoreError("portal_session_delete_failed")),
        }
    }
}

pub struct MemoryTokenStore {
    value: Mutex<Option<String>>,
}

impl Default for MemoryTokenStore {
    fn default() -> Self {
        Self {
            value: Mutex::new(None),
        }
    }
}

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TokenStore for MemoryTokenStore {
    fn load(&self) -> StoreResult<Option<String>> {
        Ok(self
            .value
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }

    fn save(&self, value: &str) -> StoreResult<()> {
        *self
            .value
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(value.to_string());
        Ok(())
    }

    fn clear(&self) -> StoreResult<()> {
        *self
            .value
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        Ok(())
    }
}

pub struct StoreHandle {
    pub store: Arc<dyn TokenStore>,
    /// True only when credentials survive a process restart.
    pub persistent: bool,
}

pub fn default_store() -> StoreHandle {
    StoreHandle {
        store: Arc::new(FileTokenStore::default_store()),
        persistent: true,
    }
}

pub fn memory_store() -> StoreHandle {
    StoreHandle {
        store: Arc::new(MemoryTokenStore::new()),
        persistent: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trip() {
        let store = MemoryTokenStore::new();
        assert!(store.load().unwrap().is_none());
        store.save("{\"access\":\"a\"}").unwrap();
        assert_eq!(store.load().unwrap().as_deref(), Some("{\"access\":\"a\"}"));
        store.clear().unwrap();
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn memory_store_clear_is_idempotent() {
        let store = MemoryTokenStore::new();
        store.clear().unwrap();
        store.clear().unwrap();
    }
}
