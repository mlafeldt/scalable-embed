//! The app's `config.toml`: upstream's config file, read from the app's
//! config dir as the `sc` CLI reads its own, except for the signing key
//! settings, which stay the app's.

use std::path::Path;

use super::{Error, Result};
use crate::config::{AppConfig, DpopKeyBackend};

/// `[auth]` keys that pick the signing key. Switching it changes the key's
/// identity, which ends the session, and the Secure Enclave fails in unsigned
/// builds, so the app sets them on `Options::config` instead.
const APP_AUTH_KEYS: [&str; 2] = ["signing_key_backend", "pkcs11"];

/// Upstream's defaults with a file signing key, overlaid with
/// `config_dir/config.toml` when it exists.
pub(super) fn load(config_dir: &Path) -> Result<AppConfig> {
    let path = config_dir.join("config.toml");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(Error::invalid_input(format!(
                "Failed to read config at {}: {err}",
                path.display()
            )));
        }
    };
    parse(&raw).map_err(|message| {
        Error::invalid_input(format!("Invalid config at {}: {message}", path.display()))
    })
}

fn parse(raw: &str) -> std::result::Result<AppConfig, String> {
    let table: toml::Table = toml::from_str(raw).map_err(|err| err.to_string())?;
    if let Some(auth) = table.get("auth").and_then(toml::Value::as_table)
        && let Some(key) = APP_AUTH_KEYS.iter().find(|key| auth.contains_key(**key))
    {
        return Err(format!(
            "[auth] {key} is set by the app, not in config.toml"
        ));
    }
    let mut config: AppConfig = toml::from_str(raw).map_err(|err| err.to_string())?;
    config.auth.signing_key_backend = DpopKeyBackend::File;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{SessionBackendPreference, TradeControlsConfig};

    #[test]
    fn without_a_file_the_defaults_sign_with_a_file_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = load(tmp.path()).expect("config");
        assert_eq!(config.auth.signing_key_backend, DpopKeyBackend::File);
        assert_eq!(
            config.auth.session_backend,
            SessionBackendPreference::default()
        );
        assert_eq!(config.trade_controls, None);
    }

    #[test]
    fn the_file_sets_trade_controls_and_the_session_backend() {
        let config = parse(
            r#"
[auth]
session_backend = "file"

[trade_controls]
allowed_isins = ["IE00B4L5Y983"]
max_order_notional = "1000"
"#,
        )
        .expect("config");
        assert_eq!(config.auth.session_backend, SessionBackendPreference::File);
        assert_eq!(config.auth.signing_key_backend, DpopKeyBackend::File);
        assert_eq!(
            config.trade_controls,
            Some(TradeControlsConfig {
                allowed_isins: Some(vec!["IE00B4L5Y983".to_string()]),
                denied_isins: None,
                max_order_notional: Some("1000".to_string()),
            })
        );
    }

    #[test]
    fn the_file_cannot_pick_the_signing_key() {
        let err = parse("[auth]\nsigning_key_backend = \"secure_enclave\"\n").unwrap_err();
        assert!(err.contains("signing_key_backend"), "{err}");

        let err =
            parse("[auth.pkcs11]\nmodule_path = \"m\"\nkey_uri = \"pkcs11:id=%01\"\n").unwrap_err();
        assert!(err.contains("pkcs11"), "{err}");
    }

    #[test]
    fn an_invalid_file_fails_with_its_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("config.toml"), "not toml").expect("config file");
        let err = load(tmp.path()).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(err.to_string().contains("config.toml"), "{err}");

        // Upstream's validation applies too.
        let err = parse("[trade_controls]\nmax_order_notional = \"-1\"\n").unwrap_err();
        assert!(err.contains("max_order_notional"), "{err}");
    }
}
