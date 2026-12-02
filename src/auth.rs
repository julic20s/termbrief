use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Fixed opaque placeholder used whenever sensitive credentials or headers are formatted.
pub const REDACTED_VALUE: &str = "[REDACTED]";

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Check whether an HTTP header name likely carries credentials or session secrets.
pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "apikey"
            | "x-auth-token"
    ) || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("credential")
        || lower.contains("api-key")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.ends_with("-key")
        || lower.ends_with("_key")
}

/// Atomically write `content` to `path` using a `0600`-mode temporary sibling file,
/// avoiding any world-readable window caused by default process `umask`.
pub(crate) fn write_atomic_0600(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent directory {:?}", parent))?;
    }

    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts
        .open(&tmp_path)
        .with_context(|| format!("Failed to create temp file {:?}", tmp_path))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to enforce 0600 permissions on {:?}", tmp_path))?;
    }

    if let Err(e) = file.write_all(content).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("Failed to write temp file {:?}", tmp_path));
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("Failed to atomically replace {:?}", path));
    }

    Ok(())
}

/// Single provider credential entry stored in `auth.json` (OpenCode-style schema).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AuthCredential {
    Api { key: String },
}

impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { .. } => f.debug_struct("Api").field("key", &REDACTED_VALUE).finish(),
        }
    }
}

impl AuthCredential {
    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::Api { key } => {
                let trimmed = key.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            }
        }
    }
}

/// Persistent local credential store saved at `~/.local/share/termbrief/auth.json` (`0600`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AuthStore {
    credentials: BTreeMap<String, AuthCredential>,
}

impl AuthStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = fs::metadata(path) {
                let mode = meta.permissions().mode() & 0o777;
                if (mode & 0o077) != 0 {
                    match fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                        Ok(()) => tracing::warn!(
                            "Tightened overly permissive mode {:04o} -> 0600 on {:?}",
                            mode,
                            path
                        ),
                        Err(e) => tracing::warn!(
                            "Failed to tighten permissions ({:04o}) on {:?}: {}",
                            mode,
                            path,
                            e
                        ),
                    }
                }
            }
        }

        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read auth store {:?}", path))?;
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str::<Self>(&raw)
            .with_context(|| format!("Failed to parse JSON auth store {:?}", path))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create auth directory {:?}", parent))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }

        let mut serialized =
            serde_json::to_string_pretty(self).context("Failed to serialize auth store")?;
        serialized.push('\n');

        write_atomic_0600(path, serialized.as_bytes())
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.credentials.is_empty()
    }

    /// Check whether a non-empty credential exists for `provider_id` without exposing the raw key.
    pub fn has_api_key(&self, provider_id: &str) -> bool {
        self.get_api_key(provider_id).is_some()
    }

    pub fn get_api_key(&self, provider_id: &str) -> Option<&str> {
        let id = provider_id.trim();
        self.credentials
            .get(id)
            .or_else(|| self.credentials.get(&id.to_ascii_lowercase()))
            .and_then(AuthCredential::api_key)
    }

    pub fn set_api_key(&mut self, provider_id: &str, key: &str) {
        let id = provider_id.trim().to_ascii_lowercase();
        let trimmed_key = key.trim();
        if id.is_empty() {
            return;
        }
        if trimmed_key.is_empty() {
            self.credentials.remove(&id);
        } else {
            self.credentials.insert(
                id,
                AuthCredential::Api {
                    key: trimmed_key.to_owned(),
                },
            );
        }
    }

    pub fn remove(&mut self, provider_id: &str) -> bool {
        let id = provider_id.trim();
        let removed_exact = self.credentials.remove(id).is_some();
        let removed_lower = self.credentials.remove(&id.to_ascii_lowercase()).is_some();
        removed_exact || removed_lower
    }
}

/// Mask an API key for safe UI / CLI display (e.g. `sk-p••••abcd`).
pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let len = chars.len();
    if len == 0 {
        return String::new();
    }
    if len <= 8 {
        return format!("•••• ({len} chars)");
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[len - 4..].iter().collect();
    format!("{prefix}••••{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_auth_store_roundtrip_permissions_and_auto_tighten() {
        let dir = tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");

        let mut store = AuthStore::load(&auth_path).unwrap();
        assert!(store.is_empty());

        store.set_api_key("DeepSeek", "  sk-deepseek-1234567890  ");
        store.set_api_key("anthropic", "sk-ant-9876543210");
        assert!(store.has_api_key("deepseek"));
        assert!(store.has_api_key("DEEPSEEK"));
        assert!(!store.has_api_key("openai"));
        store.save(&auth_path).unwrap();

        let raw = fs::read_to_string(&auth_path).unwrap();
        assert!(raw.contains("\"type\": \"api\""));
        assert!(raw.contains("\"deepseek\""));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Simulate user manually loosening permissions to 0644 and verify load() tightens back to 0600
            fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }

        let reloaded = AuthStore::load(&auth_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let repaired_mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(repaired_mode, 0o600);
        }

        assert_eq!(
            reloaded.get_api_key("deepseek"),
            Some("sk-deepseek-1234567890")
        );
        assert_eq!(
            reloaded.get_api_key("DEEPSEEK"),
            Some("sk-deepseek-1234567890")
        );
        assert_eq!(reloaded.get_api_key("anthropic"), Some("sk-ant-9876543210"));

        let mut after_rm = reloaded;
        assert!(after_rm.remove("DeepSeek"));
        assert!(!after_rm.has_api_key("deepseek"));
        assert_eq!(after_rm.get_api_key("deepseek"), None);
    }

    #[test]
    fn test_debug_redacts_credentials_and_sensitive_header_detection() {
        let mut store = AuthStore::default();
        store.set_api_key("openai", "sk-super-secret-value-9999");
        let dbg_out = format!("{store:?}");
        assert!(dbg_out.contains(REDACTED_VALUE));
        assert!(!dbg_out.contains("sk-super-secret-value-9999"));

        assert!(is_sensitive_header_name("Authorization"));
        assert!(is_sensitive_header_name("x-api-key"));
        assert!(is_sensitive_header_name("CF-Access-Client-Secret"));
        assert!(is_sensitive_header_name("X-Custom-Token"));
        assert!(!is_sensitive_header_name("HTTP-Referer"));
        assert!(!is_sensitive_header_name("X-Title"));
        assert!(!is_sensitive_header_name("anthropic-version"));
    }
}
