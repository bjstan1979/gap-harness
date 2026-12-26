use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

/// 5-minute skew before expiration (matching Pi's resolveStoredOAuth).
pub const REFRESH_SKEW_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthEntry {
    #[serde(rename = "type")]
    pub auth_type: String,
    pub access: String,
    pub refresh: String,
    pub expires: i64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl OAuthEntry {
    pub fn is_expiring(&self, now_ms: i64) -> bool {
        self.expires <= now_ms + REFRESH_SKEW_MS
    }
}

#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl AuthStore {
    pub fn default_path() -> Result<Self> {
        if let Ok(override_path) = std::env::var("GAP_AUTH_PATH") {
            let trimmed = override_path.trim();
            if !trimmed.is_empty() {
                return Ok(Self::new(PathBuf::from(trimmed)));
            }
        }
        let home = crate::agent::home_dir()
            .ok_or_else(|| anyhow!("Could not determine home directory"))?;
        Ok(Self::new(home.join(".gap-harness/auth.json")))
    }

    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_raw(&self) -> Result<Map<String, Value>> {
        if !self.path.exists() {
            return Ok(Map::new());
        }
        let text = fs::read_to_string(&self.path)
            .with_context(|| format!("Failed to read {}", self.path.display()))?;
        let val: Value = serde_json::from_str(&text)
            .with_context(|| format!("Invalid JSON in {}", self.path.display()))?;
        val.as_object()
            .cloned()
            .ok_or_else(|| anyhow!("{} root must be a JSON object", self.path.display()))
    }

    pub fn get_oauth(&self, provider: &str) -> Result<Option<OAuthEntry>> {
        let map = self.read_raw()?;
        let Some(val) = map.get(provider) else {
            return Ok(None);
        };
        let entry: OAuthEntry = serde_json::from_value(val.clone())
            .with_context(|| format!("Provider '{provider}' is not a valid OAuth entry"))?;
        Ok(Some(entry))
    }

    /// Reads Codex OAuth credentials, checking `openai-codex` first and falling back to `openai`.
    /// Skip unreadable entries so the fallback key still gets a chance.
    pub fn get_codex_oauth(&self) -> Option<(String, OAuthEntry)> {
        for key in ["openai-codex", "openai"] {
            if let Ok(Some(entry)) = self.get_oauth(key) {
                return Some((key.to_string(), entry));
            }
        }
        None
    }

    /// Atomically updates a single provider entry while preserving all other providers & fields.
    pub async fn upsert_oauth(&self, provider: &str, entry: &OAuthEntry) -> Result<()> {
        let _guard = self.lock.lock().await;
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        map.insert(provider.to_string(), serde_json::to_value(entry)?);
        write_json_atomic_0600(&self.path, &Value::Object(map))
    }

    /// Double-checked locked refresh helper: if another task already refreshed on disk,
    /// returns the fresh entry without invoking `refresh_fn`.
    pub async fn ensure_fresh_oauth<F, Fut>(
        &self,
        provider: &str,
        refresh_fn: F,
    ) -> Result<OAuthEntry>
    where
        F: FnOnce(OAuthEntry) -> Fut,
        Fut: std::future::Future<Output = Result<OAuthEntry>>,
    {
        let now = now_epoch_ms();
        if let Some(entry) = self.get_oauth(provider)? {
            if !entry.is_expiring(now) {
                return Ok(entry);
            }
        }
        self.renew(provider, None, refresh_fn).await
    }

    /// Replace a token the server refused although it had not expired. If
    /// another process already did so, its token is returned instead.
    pub async fn replace_oauth<F, Fut>(
        &self,
        provider: &str,
        refused_access: &str,
        refresh_fn: F,
    ) -> Result<OAuthEntry>
    where
        F: FnOnce(OAuthEntry) -> Fut,
        Fut: std::future::Future<Output = Result<OAuthEntry>>,
    {
        self.renew(provider, Some(refused_access), refresh_fn).await
    }

    async fn renew<F, Fut>(
        &self,
        provider: &str,
        refused_access: Option<&str>,
        refresh_fn: F,
    ) -> Result<OAuthEntry>
    where
        F: FnOnce(OAuthEntry) -> Fut,
        Fut: std::future::Future<Output = Result<OAuthEntry>>,
    {
        let _guard = self.lock.lock().await;
        // Refresh tokens may be single use. Parallel agents must not spend the same one.
        let _file = self.lock_file().await?;
        let current = self
            .get_oauth(provider)?
            .ok_or_else(|| anyhow!("No OAuth credentials found for '{provider}'"))?;
        let usable = !current.is_expiring(now_epoch_ms());
        if usable && refused_access.is_none_or(|refused| refused != current.access) {
            return Ok(current);
        }
        let still_valid = refused_access.is_none() && current.expires > now_epoch_ms();
        let refreshed = match refresh_fn(current.clone()).await {
            Ok(entry) => entry,
            // Refreshing starts minutes early; until then a failure costs nothing.
            Err(_) if still_valid => return Ok(current),
            Err(e) => return Err(e),
        };
        let mut map = self.read_raw()?;
        map.insert(provider.to_string(), serde_json::to_value(&refreshed)?);
        write_json_atomic_0600(&self.path, &Value::Object(map))?;
        Ok(refreshed)
    }

    /// Never spend a single-use refresh token without the cross-process lock.
    async fn lock_file(&self) -> Result<fs::File> {
        self.lock_file_with_retries(600).await
    }

    async fn lock_file_with_retries(&self, retries: usize) -> Result<fs::File> {
        let path = self.path.with_extension("json.gap-lock");
        let lock_error = || {
            format!(
                "Failed to acquire auth lock {}; retry later",
                path.display()
            )
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(lock_error)?;
        }
        let mut opts = fs::OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(&path).with_context(lock_error)?;
        for attempt in 0..=retries {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) if attempt < retries => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(fs::TryLockError::WouldBlock) => break,
                Err(fs::TryLockError::Error(e)) => return Err(e).with_context(lock_error),
            }
        }
        Err(anyhow!(
            "Timed out acquiring auth lock {}; retry later",
            path.display()
        ))
    }
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn write_json_atomic_0600(target: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(value)?;

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?
    };
    #[cfg(not(unix))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;

    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn lock_open_failure_prevents_refresh_and_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let store = AuthStore::new(path.clone());
        let original = r#"{"p":{"type":"oauth","access":"old","refresh":"r","expires":0}}"#;
        fs::write(&path, original).unwrap();
        fs::create_dir(path.with_extension("json.gap-lock")).unwrap();
        let err = store
            .ensure_fresh_oauth("p", |_| async {
                panic!("must not spend refresh token without lock")
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("retry later"));
        let mut entry = store.get_oauth("p").unwrap().unwrap();
        entry.access = "new".into();
        let err = store.upsert_oauth("p", &entry).await.unwrap_err();
        assert!(err.to_string().contains("retry later"));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[tokio::test]
    async fn lock_contention_times_out_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let holder = store.lock_file().await.unwrap();
        let err = store.lock_file_with_retries(1).await.unwrap_err();
        assert!(err.to_string().contains("Timed out"));
        assert!(err.to_string().contains("retry later"));
        drop(holder);
        store.lock_file_with_retries(5).await.unwrap();
    }

    #[tokio::test]
    async fn preserves_unknown_providers_and_extra_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "deepseek": { "type": "api", "key": "dk-test" },
                "openai-codex": { "type": "incomplete" },
                "openai": {
                    "type": "oauth",
                    "access": "old-acc",
                    "refresh": "old-ref",
                    "expires": 1000,
                    "clientId": "app_test",
                    "scopes": ["openid"]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let store = AuthStore::new(path.clone());
        let (key, mut codex) = store.get_codex_oauth().unwrap();
        assert_eq!(key, "openai");
        assert!(codex.is_expiring(now_epoch_ms()));

        codex.access = "new-acc".into();
        codex.expires = now_epoch_ms() + 3_600_000;
        store.upsert_oauth(&key, &codex).await.unwrap();

        let raw = store.read_raw().unwrap();
        assert_eq!(raw["deepseek"]["key"], "dk-test");
        assert_eq!(raw["openai"]["access"], "new-acc");
        assert_eq!(raw["openai"]["clientId"], "app_test");
    }

    #[tokio::test]
    async fn refresh_failure_is_harmless_until_real_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let mut entry = OAuthEntry {
            auth_type: "oauth".into(),
            access: "a".into(),
            refresh: "r".into(),
            expires: now_epoch_ms() + REFRESH_SKEW_MS / 2,
            extra: Map::new(),
        };
        let fail = |_| async { Err(anyhow!("offline")) };
        store.upsert_oauth("p", &entry).await.unwrap();
        assert_eq!(
            store.ensure_fresh_oauth("p", fail).await.unwrap().access,
            "a"
        );
        entry.expires = now_epoch_ms() - 1;
        store.upsert_oauth("p", &entry).await.unwrap();
        assert!(store.ensure_fresh_oauth("p", fail).await.is_err());
    }

    #[tokio::test]
    async fn refused_token_already_replaced_elsewhere_is_not_refreshed_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let entry = OAuthEntry {
            auth_type: "oauth".into(),
            access: "new".into(),
            refresh: "r".into(),
            expires: now_epoch_ms() + 10 * REFRESH_SKEW_MS,
            extra: Map::new(),
        };
        store.upsert_oauth("p", &entry).await.unwrap();
        let unexpected = |_| async { Err(anyhow!("must not refresh")) };
        let got = store.replace_oauth("p", "old", unexpected).await.unwrap();
        assert_eq!(got.access, "new");
        assert!(store.replace_oauth("p", "new", unexpected).await.is_err());
    }

    #[tokio::test]
    async fn default_path_is_independent_and_creates_private_files() {
        if std::env::var_os("GAP_AUTH_PATH").is_none() {
            let store = AuthStore::default_path().unwrap();
            assert!(
                store.path().ends_with(".gap-harness/auth.json"),
                "unexpected default auth path: {}",
                store.path().display()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh-dir/auth.json");
        let store = AuthStore::new(path.clone());
        let entry = OAuthEntry {
            auth_type: "oauth".into(),
            access: "tok".into(),
            refresh: "ref".into(),
            expires: now_epoch_ms() + 60_000,
            extra: Map::new(),
        };
        store.upsert_oauth("openai-codex", &entry).await.unwrap();
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let lock_mode = fs::metadata(path.with_extension("json.gap-lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(lock_mode, 0o600);
        }
    }
}
