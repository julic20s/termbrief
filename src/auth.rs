use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Single provider credential entry stored in `auth.json` (OpenCode-style schema).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AuthCredential {
    Api { key: String },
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
    pub credentials: BTreeMap<String, AuthCredential>,
}

impl AuthStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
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

        let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
        fs::write(&tmp_path, serialized.as_bytes())
            .with_context(|| format!("Failed to write temp auth file {:?}", tmp_path))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("Failed to set 0600 permissions on {:?}", tmp_path))?;
        }
        fs::rename(&tmp_path, path)
            .with_context(|| format!("Failed to atomically replace auth file {:?}", path))?;
        Ok(())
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
    fn test_auth_store_roundtrip_and_permissions() {
        let dir = tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");

        let mut store = AuthStore::load(&auth_path).unwrap();
        assert!(store.credentials.is_empty());

        store.set_api_key("DeepSeek", "  sk-deepseek-1234567890  ");
        store.set_api_key("anthropic", "sk-ant-9876543210");
        store.save(&auth_path).unwrap();

        let raw = fs::read_to_string(&auth_path).unwrap();
        assert!(raw.contains("\"type\": \"api\""));
        assert!(raw.contains("\"deepseek\""));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = AuthStore::load(&auth_path).unwrap();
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
        assert_eq!(after_rm.get_api_key("deepseek"), None);
    }

    #[test]
    fn test_mask_api_key() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("short12"), "•••• (7 chars)");
        assert_eq!(mask_api_key("sk-proj-123456abcd"), "sk-p••••abcd");
    }
}
