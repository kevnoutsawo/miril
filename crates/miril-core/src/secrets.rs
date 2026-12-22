//! Cloud API keys, kept in the OS keychain instead of `config.toml`.
//!
//! Secret Service on Linux, Keychain on macOS, Credential Manager on Windows,
//! all under service `"miril"`. An environment variable overrides the
//! keychain, for headless/CI use where no keychain is running.

/// Keychain service name shared by every Miril secret.
pub const SERVICE: &str = "miril";

/// One API key: its keychain account and its env-var override.
#[derive(Debug, Clone, Copy)]
pub struct Secret {
    pub account: &'static str,
    pub env_var: &'static str,
}

pub const ASR_CLOUD: Secret = Secret {
    account: "asr.cloud",
    env_var: "MIRIL_ASR_API_KEY",
};

pub const POLISH_CLOUD: Secret = Secret {
    account: "polish.cloud",
    env_var: "MIRIL_POLISH_API_KEY",
};

impl Secret {
    /// Resolve the key: env var, then keychain, then `fallback` (a legacy
    /// plaintext key that could not be migrated, held in memory only).
    /// Empty string when none is set.
    pub fn resolve(self, fallback: &str) -> String {
        resolve_with(std::env::var(self.env_var).ok(), || self.get(), fallback)
    }

    /// Store `value` in the keychain.
    pub fn set(self, value: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, self.account)
            .and_then(|e| e.set_password(value))
            .map_err(|e| e.to_string())
    }

    /// Remove the key from the keychain (no-op if absent).
    pub fn delete(self) -> Result<(), String> {
        match keyring::Entry::new(SERVICE, self.account).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Whether a non-empty key is stored in the keychain.
    pub fn is_stored(self) -> bool {
        self.get().is_some_and(|v| !v.is_empty())
    }

    fn get(self) -> Option<String> {
        match keyring::Entry::new(SERVICE, self.account).and_then(|e| e.get_password()) {
            Ok(v) => Some(v),
            Err(keyring::Error::NoEntry) => None,
            Err(e) => {
                tracing::debug!("keychain lookup for {} failed: {e}", self.account);
                None
            }
        }
    }

    /// Move a legacy plaintext key into the keychain. On success `plaintext`
    /// is cleared and `true` returned; on failure it stays in memory (config
    /// serialization never writes it back) and a warning is logged.
    pub(crate) fn migrate(self, plaintext: &mut String) -> bool {
        migrate_with(self.account, plaintext, |v| self.set(v))
    }
}

fn resolve_with(
    env: Option<String>,
    keychain: impl FnOnce() -> Option<String>,
    fallback: &str,
) -> String {
    env.filter(|v| !v.is_empty())
        .or_else(|| keychain().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| fallback.to_string())
}

fn migrate_with(
    account: &str,
    plaintext: &mut String,
    store: impl FnOnce(&str) -> Result<(), String>,
) -> bool {
    if plaintext.is_empty() {
        return false;
    }
    match store(plaintext) {
        Ok(()) => {
            plaintext.clear();
            tracing::info!("moved plaintext {account} API key from config to the OS keychain");
            true
        }
        Err(e) => {
            tracing::warn!(
                "OS keychain unavailable ({e}); keeping {account} API key in memory only \
                 — it will be removed from config.toml on next save"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[test]
    fn env_overrides_keychain_and_fallback() {
        let key = resolve_with(Some("env".into()), || Some("kc".into()), "plain");
        assert_eq!(key, "env");
    }

    #[test]
    fn keychain_used_when_env_unset_or_empty() {
        assert_eq!(resolve_with(None, || Some("kc".into()), "plain"), "kc");
        assert_eq!(
            resolve_with(Some(String::new()), || Some("kc".into()), ""),
            "kc"
        );
    }

    #[test]
    fn fallback_used_when_env_and_keychain_empty() {
        assert_eq!(resolve_with(None, || None, "plain"), "plain");
        assert_eq!(resolve_with(None, || Some(String::new()), "plain"), "plain");
        assert_eq!(resolve_with(None, || None, ""), "");
    }

    #[test]
    fn migrate_moves_key_into_store_and_clears_it() {
        let store = RefCell::new(HashMap::new());
        let mut key = "sk-abc".to_string();
        let moved = migrate_with("asr.cloud", &mut key, |v| {
            store.borrow_mut().insert("asr.cloud", v.to_string());
            Ok(())
        });
        assert!(moved);
        assert!(key.is_empty());
        let kc = store.borrow().get("asr.cloud").cloned();
        assert_eq!(resolve_with(None, || kc, &key), "sk-abc");
    }

    #[test]
    fn migrate_keeps_key_in_memory_when_store_unavailable() {
        let mut key = "sk-abc".to_string();
        assert!(!migrate_with("asr.cloud", &mut key, |_| Err(
            "no keychain".into()
        )));
        assert_eq!(key, "sk-abc");
        assert_eq!(resolve_with(None, || None, &key), "sk-abc");
    }

    #[test]
    fn migrate_skips_empty_key() {
        let mut key = String::new();
        assert!(!migrate_with("asr.cloud", &mut key, |_| panic!(
            "must not store"
        )));
    }
}
