use crate::error::{AppResult, ServerError};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

/// Reload token file contents when mtime changes (parity with Go `readFileWithStatCache`).
pub struct TokenFileCache {
    path: PathBuf,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    mod_time: Option<SystemTime>,
    content: Arc<[u8]>,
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

    /// The token file's bytes, read again whenever the file's mtime changes.
    /// Readers share one copy instead of each taking its own.
    pub fn read(&self) -> AppResult<Arc<[u8]>> {
        // A token file that cannot be read is a server fault, not a bad
        // request: report it as such so clients get a 500 and monitoring sees
        // it, instead of a 401 that looks like bad credentials.
        let meta = fs::metadata(&self.path).map_err(|err| {
            ServerError::internal(format!("failed to stat auth token file: {err}"))
        })?;
        // The startup check only sees the file as it is then. A file replaced
        // since by one other local users can read is refused here, where the
        // stat is done anyway.
        ensure_private(&self.path, &meta)?;
        let mod_time = meta.modified().ok();

        {
            let guard = self.lock();
            if guard.mod_time.is_some() && guard.mod_time == mod_time && !guard.content.is_empty() {
                return Ok(Arc::clone(&guard.content));
            }
        }

        let content: Arc<[u8]> = fs::read(&self.path)
            .map_err(|err| ServerError::internal(format!("failed to read auth token file: {err}")))?
            .into();

        // Store the mtime observed *before* the read. If the file changed
        // between stat and read we hold newer content under an older mtime;
        // the next request sees a newer mtime and self-corrects. Re-statting
        // here could pair a fresh mtime with stale content and mask rotation.
        let mut guard = self.lock();
        guard.mod_time = mod_time;
        guard.content = Arc::clone(&content);
        Ok(content)
    }

    /// The lock guards two fields that are always written together and never
    /// read under user code, so a panic elsewhere cannot leave them half
    /// updated; a poisoned lock is ignored instead of failing every request.
    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Refuse a token file that would make authentication meaningless: an empty
/// file is an empty HMAC key, and a file readable by group or others lets any
/// local user mint tokens. Applied at startup and again on every read.
pub(crate) fn ensure_private(path: &Path, meta: &fs::Metadata) -> AppResult<()> {
    if meta.len() == 0 {
        return Err(ServerError::internal(format!(
            "--auth-token-file {} is empty: an empty secret lets anyone mint tokens",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        if mode & 0o077 != 0 {
            return Err(ServerError::internal(format!(
                "--auth-token-file {} is group/world-readable (mode {:o}): \
                 chmod 600 it so other local users cannot mint tokens",
                path.display(),
                mode & 0o777
            )));
        }
    }
    Ok(())
}

/// Fail fast on a token file that would make authentication meaningless:
/// missing, empty, or group/world-readable files are all fatal at startup.
pub(crate) fn check_token_file(path: &Path) -> AppResult<()> {
    match fs::metadata(path) {
        Ok(meta) => ensure_private(path, &meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(ServerError::internal(format!(
                "--auth-token-file {} does not exist: requests cannot be authenticated until it is provisioned",
                path.display()
            )))
        }
        Err(err) => Err(ServerError::internal(format!(
            "--auth-token-file {}: {err}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(content: &[u8]) -> (tempfile::NamedTempFile, TokenFileCache) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        let cache = TokenFileCache::new(file.path());
        // First read populates the cache.
        cache.read().unwrap();
        (file, cache)
    }

    /// Bump the file's mtime by a second, past any filesystem resolution.
    fn rewrite(file: &tempfile::NamedTempFile, content: &[u8]) {
        std::fs::write(file.path(), content).unwrap();
        let modified = file.as_file().metadata().unwrap().modified().unwrap();
        file.as_file()
            .set_modified(modified + std::time::Duration::from_secs(1))
            .unwrap();
    }

    #[test]
    fn cached_content_is_shared_not_copied() {
        let (_file, cache) = cache(b"topsecret");
        let first = cache.read().unwrap();
        let second = cache.read().unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged file is not re-read"
        );
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let (file, cache) = cache(b"topsecret");
        rewrite(&file, b"rotated");
        assert_eq!(cache.read().unwrap().as_ref(), b"rotated");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_opened_to_others_after_startup_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (file, cache) = cache(b"topsecret");

        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o640)).unwrap();
        let err = cache.read().unwrap_err();
        assert!(
            err.message.contains("group/world-readable"),
            "{}",
            err.message
        );
        assert_eq!(err.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);

        // Locked down again: serving resumes without a restart.
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(cache.read().unwrap().as_ref(), b"topsecret");
    }
}
