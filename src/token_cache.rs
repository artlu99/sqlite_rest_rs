use crate::error::{AppResult, ServerError};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// Reload token file contents when mtime changes (parity with Go `readFileWithStatCache`).
pub struct TokenFileCache {
    path: PathBuf,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    mod_time: Option<SystemTime>,
    content: Vec<u8>,
}

impl TokenFileCache {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            state: Mutex::new(CacheState::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> AppResult<Vec<u8>> {
        // A token file that cannot be read is a server fault, not a bad
        // request: report it as such so clients get a 500 and monitoring sees
        // it, instead of a 401 that looks like bad credentials.
        let meta = fs::metadata(&self.path).map_err(|err| {
            ServerError::internal(format!("failed to stat auth token file: {err}"))
        })?;
        let mod_time = meta.modified().ok();

        {
            let guard = self
                .state
                .lock()
                .map_err(|_| ServerError::internal("token cache lock poisoned"))?;
            if guard.mod_time.is_some() && guard.mod_time == mod_time && !guard.content.is_empty() {
                return Ok(guard.content.clone());
            }
        }

        let content = fs::read(&self.path).map_err(|err| {
            ServerError::internal(format!("failed to read auth token file: {err}"))
        })?;

        let mut guard = self
            .state
            .lock()
            .map_err(|_| ServerError::internal("token cache lock poisoned"))?;
        // Re-check in case another task refreshed first.
        let meta = fs::metadata(&self.path).ok();
        let latest = meta.and_then(|m| m.modified().ok());
        if guard.mod_time.is_some() && guard.mod_time == latest && !guard.content.is_empty() {
            return Ok(guard.content.clone());
        }
        guard.mod_time = latest.or(mod_time);
        guard.content = content.clone();
        Ok(content)
    }
}
