use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

/// Reserved top-level key in `auth.json` storing named multi-account profiles per provider.
const ACCOUNTS_KEY: &str = "_accounts";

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

    pub fn email(&self) -> Option<String> {
        self.extra
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| jwt_str_pointer(&self.access, "/https:~1~1api.openai.com~1profile/email"))
            .or_else(|| jwt_str_field(&self.access, &["email"]))
    }

    pub fn account_id(&self) -> Option<String> {
        self.extra
            .get("accountId")
            .or_else(|| self.extra.get("userId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                jwt_str_pointer(
                    &self.access,
                    "/https:~1~1api.openai.com~1auth/chatgpt_account_id",
                )
            })
            .or_else(|| jwt_str_field(&self.access, &["user_id", "userId", "uid", "sub"]))
    }

    pub fn plan_type(&self) -> Option<String> {
        self.extra
            .get("planType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                jwt_str_pointer(
                    &self.access,
                    "/https:~1~1api.openai.com~1auth/chatgpt_plan_type",
                )
            })
    }

    // A Codex account ID may identify the workspace rather than its member.
    // Never collapse two known principals just because they share a workspace.
    fn identity_key(&self) -> Option<(Option<String>, Option<String>)> {
        let account = self.account_id();
        let member = jwt_str_pointer(
            &self.access,
            "/https:~1~1api.openai.com~1auth/chatgpt_user_id",
        )
        .or_else(|| jwt_str_field(&self.access, &["sub"]))
        .or_else(|| self.email().map(|email| email.to_ascii_lowercase()));
        (account.is_some() || member.is_some()).then_some((account, member))
    }

    fn default_profile_name(&self) -> String {
        if let Some(email) = self.email() {
            return email;
        }
        if let Some(acc) = self.account_id() {
            return acc.chars().take(24).collect();
        }
        "default".into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSummary {
    pub provider_key: String,
    pub name: String,
    pub active: bool,
    pub email: Option<String>,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub expires: i64,
}

#[derive(Debug, Default, Clone)]
struct ProviderAccounts {
    active: String,
    profiles: BTreeMap<String, OAuthEntry>,
    /// Profiles that cannot be used, because of a hand edit or a newer version.
    /// They may hold the only copy of a refresh token, so every write puts them
    /// back as they were.
    damaged: Map<String, Value>,
    /// Fields of the section other than `active` and `profiles`.
    extra: Map<String, Value>,
}

/// Takes the place of a profile name when a whole section is unusable.
const DAMAGED_SECTION: &str = "(damaged section)";

impl ProviderAccounts {
    fn parse(section: Option<&Value>) -> Self {
        let mut out = Self::default();
        let mut fields = match section {
            None => return out,
            Some(Value::Object(fields)) => fields.clone(),
            Some(other) => {
                out.damaged.insert(DAMAGED_SECTION.into(), other.clone());
                return out;
            }
        };
        if let Some(Value::String(active)) = fields.remove("active") {
            out.active = active;
        }
        match fields.remove("profiles") {
            None => {}
            Some(Value::Object(profiles)) => {
                for (name, raw) in profiles {
                    match serde_json::from_value(raw.clone()) {
                        Ok(entry) => {
                            out.profiles.insert(name, entry);
                        }
                        Err(_) => {
                            out.damaged.insert(name, raw);
                        }
                    }
                }
            }
            Some(other) => {
                out.damaged.insert(DAMAGED_SECTION.into(), other);
            }
        }
        out.extra = fields;
        out
    }

    fn to_value(&self) -> Result<Value> {
        let mut profiles = Map::new();
        for (name, entry) in &self.profiles {
            profiles.insert(name.clone(), serde_json::to_value(entry)?);
        }
        for (name, raw) in &self.damaged {
            // A new login under the same name takes its place.
            profiles.entry(name).or_insert_with(|| raw.clone());
        }
        let mut section = self.extra.clone();
        section.insert("active".into(), self.active.clone().into());
        section.insert("profiles".into(), profiles.into());
        Ok(section.into())
    }

    fn resolve_name(&self, name: &str, provider: &str) -> Result<String> {
        self.profiles
            .get_key_value(name)
            .map(|(key, _)| key)
            .or_else(|| self.profiles.keys().find(|k| k.eq_ignore_ascii_case(name)))
            .cloned()
            .ok_or_else(|| {
                if self.damaged.contains_key(name) {
                    anyhow!("Account '{name}' for {provider} is damaged in auth.json; repair or remove it, or log in again")
                } else {
                    anyhow!("Account '{name}' not found for {provider}")
                }
            })
    }
}

pub fn provider_auth_key(kind: crate::provider::types::ProviderKind) -> Option<&'static str> {
    match kind {
        crate::provider::types::ProviderKind::Codex => Some("openai-codex"),
        crate::provider::types::ProviderKind::CodeBuddy => Some("codebuddy"),
        crate::provider::types::ProviderKind::Custom => None,
    }
}

/// Decodes the JWT payload as JSON without validating the token or its claims.
pub(super) fn decode_jwt_payload(token: &str) -> Option<Value> {
    let part = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn jwt_str_pointer(token: &str, pointer: &str) -> Option<String> {
    decode_jwt_payload(token)?
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn jwt_str_field(token: &str, keys: &[&str]) -> Option<String> {
    let payload = decode_jwt_payload(token)?;
    for key in keys {
        if let Some(s) = payload
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn canonical_provider_key(provider: &str) -> &str {
    if provider == "openai" {
        "openai-codex"
    } else {
        provider
    }
}

fn load_provider_accounts(map: &Map<String, Value>, provider: &str) -> ProviderAccounts {
    let canonical = canonical_provider_key(provider);
    let mut pa = ProviderAccounts::parse(map.get(ACCOUNTS_KEY).and_then(|v| v.get(canonical)));

    // Seed any existing top-level single-account credential so it is never lost.
    let top_keys: &[&str] = if canonical == "openai-codex" {
        &["openai-codex", "openai"]
    } else {
        &[canonical]
    };
    let top_entry = top_keys.iter().find_map(|k| {
        map.get(*k)
            .and_then(|v| serde_json::from_value::<OAuthEntry>(v.clone()).ok())
    });
    if let Some(entry) = top_entry {
        if pa.profiles.is_empty() {
            let name = unique_profile_name(&pa, &entry);
            pa.active = name.clone();
            pa.profiles.insert(name, entry);
        } else if !pa.active.is_empty() && pa.profiles.contains_key(&pa.active) {
            // Keep active profile synced with latest top-level token.
            if let Some(slot) = pa.profiles.get_mut(&pa.active) {
                if slot.identity_key().is_none() || slot.identity_key() == entry.identity_key() {
                    *slot = entry;
                }
            }
        } else {
            // Active pointer missing or invalid: match by identity or insert.
            let matched = entry.identity_key().and_then(|id| {
                pa.profiles
                    .iter()
                    .find(|(_, e)| e.identity_key().as_ref() == Some(&id))
                    .map(|(k, _)| k.clone())
            });
            if let Some(name) = matched {
                pa.active = name.clone();
                pa.profiles.insert(name, entry);
            } else {
                let name = unique_profile_name(&pa, &entry);
                pa.active = name.clone();
                pa.profiles.insert(name, entry);
            }
        }
    }
    pa
}

fn unique_profile_name(existing: &ProviderAccounts, entry: &OAuthEntry) -> String {
    let taken =
        |name: &str| existing.profiles.contains_key(name) || existing.damaged.contains_key(name);
    let base = entry.default_profile_name();
    if !taken(&base) {
        return base;
    }
    if let Some(plan) = entry.plan_type() {
        let with_plan = format!("{base} ({plan})");
        if !taken(&with_plan) {
            return with_plan;
        }
    }
    if let Some(acc) = entry.account_id() {
        let suffix: String = acc
            .chars()
            .rev()
            .take(6)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let with_id = format!("{base}#{suffix}");
        if !taken(&with_id) {
            return with_id;
        }
    }
    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", uuid::Uuid::new_v4().simple())
}

fn store_provider_accounts(
    map: &mut Map<String, Value>,
    provider: &str,
    pa: &ProviderAccounts,
) -> Result<()> {
    let canonical = canonical_provider_key(provider);
    let root = map
        .entry(ACCOUNTS_KEY.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let unusable = (!root.is_object())
        .then(|| std::mem::replace(root, Value::Object(Map::new())))
        .filter(|old| !old.is_null());
    if let Some(obj) = root.as_object_mut() {
        if pa.profiles.is_empty() && pa.damaged.is_empty() {
            obj.remove(canonical);
        } else {
            obj.insert(canonical.to_owned(), pa.to_value()?);
        }
    }
    if let Some(old) = unusable {
        let mut backup = format!("{ACCOUNTS_KEY}_damaged");
        while map.contains_key(&backup) {
            backup.push('_');
        }
        map.insert(backup, old);
    }
    Ok(())
}

fn to_summary(provider_key: &str, name: &str, active: bool, entry: &OAuthEntry) -> AccountSummary {
    AccountSummary {
        provider_key: provider_key.to_owned(),
        name: name.to_owned(),
        active,
        email: entry.email(),
        account_id: entry.account_id(),
        plan_type: entry.plan_type(),
        expires: entry.expires,
    }
}

#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl AuthStore {
    pub fn default_path() -> Result<Self> {
        crate::config::ConfigFile::AUTH
            .path()
            .map(Self::new)
            .ok_or_else(|| anyhow!("Could not determine home directory"))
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
    #[cfg(test)]
    pub async fn upsert_oauth(&self, provider: &str, entry: &OAuthEntry) -> Result<()> {
        let _guard = self.lock.lock().await;
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        map.insert(provider.to_string(), serde_json::to_value(entry)?);
        write_json_atomic_0600(&self.path, &Value::Object(map))
    }

    /// Saves a login as a named account profile (auto-preserving any existing
    /// single-account entry) and makes it the active credential for `provider`.
    pub async fn save_account(
        &self,
        provider: &str,
        explicit_name: Option<&str>,
        entry: &OAuthEntry,
    ) -> Result<String> {
        let _guard = self.lock.lock().await;
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let mut pa = load_provider_accounts(&map, canonical);

        let name = if let Some(raw) = explicit_name.map(str::trim).filter(|s| !s.is_empty()) {
            if raw == DAMAGED_SECTION && pa.damaged.contains_key(raw) {
                bail!("Choose another account name; '{raw}' contains recovered data");
            }
            raw.to_owned()
        } else if let Some(id) = entry.identity_key() {
            pa.profiles
                .iter()
                .find(|(_, existing)| existing.identity_key().as_ref() == Some(&id))
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| unique_profile_name(&pa, entry))
        } else {
            unique_profile_name(&pa, entry)
        };

        pa.profiles.insert(name.clone(), entry.clone());
        pa.active = name.clone();
        store_provider_accounts(&mut map, canonical, &pa)?;
        map.insert(canonical.to_owned(), serde_json::to_value(entry)?);
        write_json_atomic_0600(&self.path, &Value::Object(map))?;
        Ok(name)
    }

    /// Lists all saved account profiles for `provider`, active account first.
    pub fn list_accounts(&self, provider: &str) -> Result<Vec<AccountSummary>> {
        let map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let pa = load_provider_accounts(&map, canonical);
        let mut out: Vec<AccountSummary> = pa
            .profiles
            .iter()
            .map(|(name, entry)| to_summary(canonical, name, name == &pa.active, entry))
            .collect();
        out.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Returns `(name, OAuthEntry)` pairs for all saved accounts of `provider`.
    pub fn list_account_entries(&self, provider: &str) -> Result<Vec<(String, OAuthEntry)>> {
        let map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let pa = load_provider_accounts(&map, canonical);
        Ok(pa.profiles.into_iter().collect())
    }

    /// Quota requests and chat share the same cross-process rotation lock.
    pub async fn refresh_profile<F, Fut>(
        &self,
        provider: &str,
        name: &str,
        expected: &OAuthEntry,
        refused: bool,
        refresh_fn: F,
    ) -> Result<OAuthEntry>
    where
        F: FnOnce(OAuthEntry) -> Fut,
        Fut: std::future::Future<Output = Result<OAuthEntry>>,
    {
        self.renew(provider, Some(name), expected, refused, refresh_fn)
            .await
    }

    /// Returns the currently active account summary for `provider`, if any.
    pub fn active_account(&self, provider: &str) -> Option<AccountSummary> {
        self.list_accounts(provider)
            .ok()?
            .into_iter()
            .find(|a| a.active)
    }

    /// Switches the active account for `provider` to `name`, updating top-level credentials.
    pub async fn switch_account(&self, provider: &str, name: &str) -> Result<AccountSummary> {
        let target = name.trim();
        if target.is_empty() {
            bail!("Account name cannot be empty");
        }
        let _guard = self.lock.lock().await;
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let mut pa = load_provider_accounts(&map, canonical);
        let resolved = pa.resolve_name(target, canonical)?;
        let entry = pa
            .profiles
            .get(&resolved)
            .cloned()
            .ok_or_else(|| anyhow!("Account '{resolved}' missing"))?;
        pa.active = resolved.clone();
        store_provider_accounts(&mut map, canonical, &pa)?;
        map.insert(canonical.to_owned(), serde_json::to_value(&entry)?);
        write_json_atomic_0600(&self.path, &Value::Object(map))?;
        Ok(to_summary(canonical, &resolved, true, &entry))
    }

    /// Renames a saved account profile for `provider`.
    pub async fn rename_account(
        &self,
        provider: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<AccountSummary> {
        let old_trimmed = old_name.trim();
        let new_trimmed = new_name.trim();
        if old_trimmed.is_empty() || new_trimmed.is_empty() {
            bail!("Account names cannot be empty");
        }
        let _guard = self.lock.lock().await;
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let mut pa = load_provider_accounts(&map, canonical);
        let resolved_old = pa.resolve_name(old_trimmed, canonical)?;
        if resolved_old != new_trimmed
            && (pa.profiles.contains_key(new_trimmed) || pa.damaged.contains_key(new_trimmed))
        {
            bail!("Account '{new_trimmed}' already exists for {canonical}");
        }
        let entry = pa
            .profiles
            .remove(&resolved_old)
            .ok_or_else(|| anyhow!("Account '{resolved_old}' missing"))?;
        pa.profiles.insert(new_trimmed.to_owned(), entry.clone());
        let is_active = pa.active == resolved_old;
        if is_active {
            pa.active = new_trimmed.to_owned();
        }
        store_provider_accounts(&mut map, canonical, &pa)?;
        write_json_atomic_0600(&self.path, &Value::Object(map))?;
        Ok(to_summary(canonical, new_trimmed, is_active, &entry))
    }

    /// Removes a saved account profile for `provider`. If it was active, switches to
    /// another remaining profile (returning the new active summary, or `None` if empty).
    pub async fn remove_account(
        &self,
        provider: &str,
        name: &str,
    ) -> Result<Option<AccountSummary>> {
        let target = name.trim();
        if target.is_empty() {
            bail!("Account name cannot be empty");
        }
        let _guard = self.lock.lock().await;
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let mut pa = load_provider_accounts(&map, canonical);
        if !pa.profiles.contains_key(target) && pa.damaged.remove(target).is_some() {
            store_provider_accounts(&mut map, canonical, &pa)?;
            write_json_atomic_0600(&self.path, &Value::Object(map))?;
            return Ok(pa
                .profiles
                .get(&pa.active)
                .map(|e| to_summary(canonical, &pa.active, true, e)));
        }
        let resolved = pa.resolve_name(target, canonical)?;
        pa.profiles.remove(&resolved);
        let next_active = if pa.active == resolved {
            if let Some((next_name, next_entry)) = pa.profiles.iter().next() {
                let next_name = next_name.clone();
                let next_entry = next_entry.clone();
                pa.active = next_name.clone();
                map.insert(canonical.to_owned(), serde_json::to_value(&next_entry)?);
                Some(to_summary(canonical, &next_name, true, &next_entry))
            } else {
                pa.active.clear();
                map.remove(canonical);
                if canonical == "openai-codex" {
                    map.remove("openai");
                }
                None
            }
        } else {
            pa.profiles
                .get(&pa.active)
                .map(|e| to_summary(canonical, &pa.active, true, e))
        };
        store_provider_accounts(&mut map, canonical, &pa)?;
        write_json_atomic_0600(&self.path, &Value::Object(map))?;
        Ok(next_active)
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
        let entry = self
            .get_oauth(provider)?
            .context("Missing OAuth credentials")?;
        if !entry.is_expiring(now_epoch_ms()) {
            return Ok(entry);
        }
        self.renew(provider, None, &entry, false, refresh_fn).await
    }

    /// Replace a token the server refused although it had not expired. If
    /// another process already did so, its token is returned instead.
    pub async fn replace_oauth<F, Fut>(
        &self,
        provider: &str,
        expected: &OAuthEntry,
        refresh_fn: F,
    ) -> Result<OAuthEntry>
    where
        F: FnOnce(OAuthEntry) -> Fut,
        Fut: std::future::Future<Output = Result<OAuthEntry>>,
    {
        self.renew(provider, None, expected, true, refresh_fn).await
    }

    async fn renew<F, Fut>(
        &self,
        provider: &str,
        name: Option<&str>,
        expected: &OAuthEntry,
        refused: bool,
        refresh_fn: F,
    ) -> Result<OAuthEntry>
    where
        F: FnOnce(OAuthEntry) -> Fut,
        Fut: std::future::Future<Output = Result<OAuthEntry>>,
    {
        let _guard = self.lock.lock().await;
        // Refresh tokens may be single use. Parallel agents must not spend the same one.
        let _file = self.lock_file().await?;
        let mut map = self.read_raw()?;
        let canonical = canonical_provider_key(provider);
        let mut pa = load_provider_accounts(&map, canonical);
        let target = name.unwrap_or(&pa.active).to_owned();
        let current = pa
            .profiles
            .get(&target)
            .context("OAuth profile no longer exists")?
            .clone();
        // A rotation may change both tokens, but a switch must never reroute a retry.
        if current.access != expected.access || current.refresh != expected.refresh {
            // Legacy single-account files may have opaque tokens. Only an initial
            // lookup (never a refused request or named quota query) may follow
            // such a rotation without a stable identity.
            let legacy_lookup = !refused
                && name.is_none()
                && expected.identity_key().is_none()
                && map
                    .get(ACCOUNTS_KEY)
                    .and_then(|v| v.get(canonical))
                    .is_none();
            if !legacy_lookup
                && (current.identity_key().is_none()
                    || current.identity_key() != expected.identity_key())
            {
                bail!("OAuth account changed during request; retry explicitly");
            }
            if current.expires > now_epoch_ms() && current.access != expected.access {
                return Ok(current);
            }
        }
        if !refused && !current.is_expiring(now_epoch_ms()) {
            return Ok(current);
        }
        let refreshed = match refresh_fn(current.clone()).await {
            Ok(entry) => entry,
            Err(_) if !refused && current.expires > now_epoch_ms() => return Ok(current),
            Err(e) => return Err(e),
        };
        if target == pa.active {
            let key = if canonical == "openai-codex"
                && !map.contains_key(canonical)
                && map.contains_key("openai")
            {
                "openai"
            } else {
                canonical
            };
            map.insert(key.to_string(), serde_json::to_value(&refreshed)?);
        }
        if map
            .get(ACCOUNTS_KEY)
            .and_then(|v| v.get(canonical))
            .is_some()
        {
            pa.profiles.insert(target, refreshed.clone());
            store_provider_accounts(&mut map, canonical, &pa)?;
        }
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

    #[test]
    fn decodes_padded_and_unpadded_jwt_payloads() {
        // Both spellings encode {"sub":"a"}; the header and signature are ignored.
        for payload in ["eyJzdWIiOiJhIn0", "eyJzdWIiOiJhIn0="] {
            let token = format!("header.{payload}.signature");
            assert_eq!(decode_jwt_payload(&token), Some(json!({"sub": "a"})));
        }
        for token in [
            "header",
            "header.%.signature",
            "header.bm90IGpzb24.signature",
        ] {
            assert_eq!(decode_jwt_payload(token), None);
        }
    }

    fn fake_account(id: &str) -> OAuthEntry {
        serde_json::from_value(json!({"type":"oauth", "accountId":id,"access":id,"refresh":format!("ref-{id}"),"expires":now_epoch_ms()+3600000})).unwrap()
    }

    #[tokio::test]
    async fn members_of_one_codex_workspace_keep_separate_logins() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let member = |email: &str| {
            let mut entry = fake_account("shared-workspace");
            entry.extra.insert("email".into(), json!(email));
            entry.access = email.into();
            entry.refresh = format!("ref-{email}");
            entry
        };
        let a = member("alice@example.org");
        let b = member("bob@example.org");
        let first = store.save_account("openai-codex", None, &a).await.unwrap();
        let second = store.save_account("openai-codex", None, &b).await.unwrap();
        assert_ne!(first, second);
        assert!(
            store
                .replace_oauth("openai-codex", &a, |_| async { panic!("wrong user") })
                .await
                .is_err()
        );
        store.switch_account("openai-codex", &first).await.unwrap();
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            a.access
        );
    }

    #[tokio::test]
    async fn quota_and_chat_spend_rotating_token_once_across_stores() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let peer = AuthStore::new(dir.path().join("auth.json"));
        let mut old = fake_account("one");
        old.expires = now_epoch_ms() - 1;
        store
            .save_account("openai-codex", Some("work"), &old)
            .await
            .unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let rotate = |mut e: OAuthEntry| async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::task::yield_now().await;
            e.access = "fresh".into();
            e.refresh = "rotated".into();
            e.expires = now_epoch_ms() + 3600000;
            Ok(e)
        };
        let (a, b) = tokio::join!(
            store.refresh_profile("openai-codex", "work", &old, false, rotate),
            peer.replace_oauth("openai-codex", &old, rotate)
        );
        assert_eq!(a.unwrap().access, "fresh");
        assert_eq!(b.unwrap().refresh, "rotated");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        store
            .save_account("openai-codex", Some("home"), &fake_account("two"))
            .await
            .unwrap();
        let current = store
            .list_account_entries("openai-codex")
            .unwrap()
            .into_iter()
            .find(|(name, _)| name == "work")
            .unwrap()
            .1;
        peer.refresh_profile("openai-codex", "work", &current, true, |mut e| async move {
            e.access = "inactive".into();
            Ok(e)
        })
        .await
        .unwrap();
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            "two"
        );
        store.switch_account("openai-codex", "work").await.unwrap();
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            "inactive"
        );
    }

    #[tokio::test]
    async fn late_quota_refresh_must_not_overwrite_reused_profile_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let old = fake_account("old");
        store
            .save_account("openai-codex", Some("work"), &old)
            .await
            .unwrap();
        store
            .save_account("openai-codex", Some("work"), &fake_account("new"))
            .await
            .unwrap();
        assert!(
            store
                .refresh_profile("openai-codex", "work", &old, true, |_| async {
                    panic!("wrong profile")
                })
                .await
                .is_err()
        );
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            "new"
        );
    }

    #[tokio::test]
    async fn refused_request_cannot_retry_as_a_different_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let old = fake_account("old");
        store
            .save_account("openai-codex", Some("work"), &old)
            .await
            .unwrap();
        store
            .save_account("openai-codex", Some("home"), &fake_account("new"))
            .await
            .unwrap();
        assert!(
            store
                .replace_oauth("openai-codex", &old, |_| async {
                    panic!("must not spend other token")
                })
                .await
                .is_err()
        );
    }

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
            extra: fake_account("same").extra,
        };
        store.upsert_oauth("p", &entry).await.unwrap();
        let unexpected = |_| async { Err(anyhow!("must not refresh")) };
        let got = store
            .replace_oauth(
                "p",
                &OAuthEntry {
                    access: "old".into(),
                    ..entry.clone()
                },
                unexpected,
            )
            .await
            .unwrap();
        assert_eq!(got.access, "new");
        assert!(store.replace_oauth("p", &entry, unexpected).await.is_err());
    }

    #[tokio::test]
    async fn default_path_is_independent_and_creates_private_files() {
        if std::env::var_os(crate::config::ConfigFile::AUTH.key).is_none() {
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

    #[tokio::test]
    async fn multi_account_migrates_switches_syncs_refresh_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let make_entry = |acc: &str, email: &str, tok: &str, exp: i64| {
            let mut extra = Map::new();
            extra.insert("accountId".into(), json!(acc));
            extra.insert("email".into(), json!(email));
            OAuthEntry {
                auth_type: "oauth".into(),
                access: tok.into(),
                refresh: format!("ref-{tok}"),
                expires: exp,
                extra,
            }
        };
        let future = now_epoch_ms() + 3_600_000;

        // Seed legacy single-account entry first.
        let first = make_entry("acct_1", "one@work.com", "tok1", future);
        store.upsert_oauth("openai-codex", &first).await.unwrap();

        // Saving a second account preserves the first via auto-migration.
        let second = make_entry("acct_2", "two@home.com", "tok2", future);
        let saved_name = store
            .save_account("openai-codex", Some("personal"), &second)
            .await
            .unwrap();
        assert_eq!(saved_name, "personal");

        let list = store.list_accounts("openai-codex").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "personal");
        assert!(list[0].active);
        assert_eq!(list[1].name, "one@work.com");
        assert!(!list[1].active);
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            "tok2"
        );

        // Refreshing the active account keeps its stored profile in sync.
        let refreshed = store
            .replace_oauth("openai-codex", &second, |mut old| async move {
                old.access = "tok2-refreshed".into();
                old.refresh = "ref-tok2-new".into();
                Ok(old)
            })
            .await
            .unwrap();
        assert_eq!(refreshed.access, "tok2-refreshed");

        // Switch to first account, then back to personal — refreshed token survives!
        let switched = store
            .switch_account("openai-codex", "one@work.com")
            .await
            .unwrap();
        assert_eq!(switched.name, "one@work.com");
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            "tok1"
        );

        store
            .switch_account("openai-codex", "personal")
            .await
            .unwrap();
        let back = store.get_oauth("openai-codex").unwrap().unwrap();
        assert_eq!(back.access, "tok2-refreshed");
        assert_eq!(back.refresh, "ref-tok2-new");

        // Rename and remove.
        store
            .rename_account("openai-codex", "one@work.com", "work")
            .await
            .unwrap();
        let next = store
            .remove_account("openai-codex", "personal")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.name, "work");
        assert_eq!(
            store.get_oauth("openai-codex").unwrap().unwrap().access,
            "tok1"
        );
    }

    #[tokio::test]
    async fn damaged_accounts_survive_every_write_until_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(dir.path().join("auth.json"));
        let entry = |token: &str| serde_json::json!({"type":"oauth","access":token,"refresh":token,"expires":1});
        let write = |value: Value| fs::write(store.path(), value.to_string()).unwrap();
        // `expires` as a string is what a hand edit leaves behind.
        let broken =
            serde_json::json!({"type":"oauth","access":"b","refresh":"keep","expires":"soon"});
        write(serde_json::json!({
            "codebuddy": entry("a"),
            "_accounts": {"codebuddy": {
                "active": "one", "note": 7,
                "profiles": {"one": entry("a"), "two": broken}
            }}
        }));
        let fresh: OAuthEntry = serde_json::from_value(entry("c")).unwrap();
        assert_eq!(store.list_accounts("codebuddy").unwrap().len(), 1);
        store
            .save_account("codebuddy", Some("three"), &fresh)
            .await
            .unwrap();
        store.switch_account("codebuddy", "one").await.unwrap();
        store
            .rename_account("codebuddy", "one", "uno")
            .await
            .unwrap();
        let section =
            |store: &AuthStore| store.read_raw().unwrap()[ACCOUNTS_KEY]["codebuddy"].clone();
        assert_eq!(section(&store)["profiles"]["two"], broken);
        assert_eq!(section(&store)["note"], 7);
        assert!(
            store
                .rename_account("codebuddy", "uno", "two")
                .await
                .is_err()
        );
        let refused = store.switch_account("codebuddy", "two").await.unwrap_err();
        assert!(refused.to_string().contains("damaged"), "{refused}");

        store.remove_account("codebuddy", "uno").await.unwrap();
        store.remove_account("codebuddy", "three").await.unwrap();
        assert_eq!(section(&store)["profiles"]["two"], broken);
        // Logging in again under that name, or removing it, is the way out.
        store
            .save_account("codebuddy", Some("two"), &fresh)
            .await
            .unwrap();
        assert_eq!(section(&store)["profiles"]["two"]["access"], "c");
        store.remove_account("codebuddy", "two").await.unwrap();
        assert!(section(&store).is_null());

        let default = fresh.default_profile_name();
        write(
            serde_json::json!({"_accounts": {"codebuddy": {"profiles": {(default.clone()): broken}}}}),
        );
        let generated = store.save_account("codebuddy", None, &fresh).await.unwrap();
        assert_ne!(generated, default);
        assert_eq!(section(&store)["profiles"][&default], broken);

        for accounts in [
            serde_json::json!({"codebuddy": ["old"]}),
            serde_json::json!({"codebuddy": {"active": "x", "profiles": ["old"]}}),
            serde_json::json!(["old"]),
        ] {
            write(serde_json::json!({"_accounts": accounts}));
            store
                .save_account("codebuddy", Some("new"), &fresh)
                .await
                .unwrap();
            store
                .save_account("codebuddy", Some("newer"), &fresh)
                .await
                .unwrap();
            let text = fs::read_to_string(store.path()).unwrap();
            assert!(text.contains("\"old\""), "{text}");
            assert_eq!(store.list_accounts("codebuddy").unwrap().len(), 2);
        }
    }
}
