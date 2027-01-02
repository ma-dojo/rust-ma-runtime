//! Persisting `ma.yaml`.
//!
//! [`ma_core::config::Config::save`] serialises every core field it knows
//! about, including the ma-core remote-pinning fields and the Kubo RPC
//! settings. The runtime must not write those: remote pinning is read-only
//! input from the shared `pin.yaml`, and the Kubo keys are meaningless unless
//! the deprecated `kubo` backend is selected. Saving therefore goes through
//! [`save_config`], which strips those keys before writing the file.

use std::io::Write;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use ma_core::config::Config;
use noyalib::compat::serde_yaml;

/// Remote pinning settings live in the shared read-only `pin.yaml`, never in
/// `ma.yaml`; `pin_remote_file` stays because it points at that file.
const READ_ONLY_PIN_KEYS: &[&str] = &[
    "pin_remote",
    "pin_remote_service",
    "pin_remote_name",
    "pin_overwrite",
];

/// Kubo RPC settings, written only when the `kubo` content backend is active.
const KUBO_KEYS: &[&str] = &["kubo_rpc_url", "kubo_key_alias"];

/// Render `config` as YAML without the keys the runtime never persists.
pub fn config_yaml(config: &Config) -> Result<String> {
    let rendered = config.to_yaml_string()?;
    let serde_yaml::Value::Mapping(mut mapping) =
        serde_yaml::from_str::<serde_yaml::Value>(&rendered)
            .context("re-parsing serialised config YAML")?
    else {
        return Err(anyhow!("serialised config is not a YAML mapping"));
    };
    for key in READ_ONLY_PIN_KEYS {
        mapping.remove(key);
    }
    if crate::content::config_uses_embedded(config) {
        for key in KUBO_KEYS {
            mapping.remove(key);
        }
    }
    let mut yaml = serde_yaml::to_string(&serde_yaml::Value::Mapping(mapping))
        .map_err(|e| anyhow!("failed to serialise config: {e}"))?;
    if !yaml.ends_with('\n') {
        yaml.push('\n');
    }
    Ok(yaml)
}

/// Save `config` to its `config_path` with mode 0600.
pub fn save_config(config: &Config) -> Result<()> {
    let path = config
        .config_path
        .as_ref()
        .ok_or_else(|| anyhow!("cannot save config: no config_path set"))?;
    let yaml = config_yaml(config)?;
    write_private(path, yaml.as_bytes())
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config dir {}", parent.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.write_all(data)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ma-runtime-config-save-{name}-{}.yaml",
            std::process::id()
        ))
    }

    fn load_saved(path: &Path) -> serde_yaml::Value {
        serde_yaml::from_str(&std::fs::read_to_string(path).expect("read saved config"))
            .expect("parse saved config")
    }

    fn mapping_get<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
        value.as_mapping().and_then(|mapping| mapping.get(key))
    }

    #[test]
    fn save_omits_read_only_pin_settings_but_keeps_the_pointer() {
        let path = temp_path("pin");
        let mut config = ma_core::config::Config::from_yaml_str(
            "slug: sky\npin_remote: true\npin_remote_service: pinata\npin_remote_name: my-pins\npin_overwrite: false\npin_remote_file: pins.yaml\n",
        )
        .unwrap();
        config.config_path = Some(path.clone());

        save_config(&config).unwrap();

        let saved = load_saved(&path);
        for key in READ_ONLY_PIN_KEYS {
            assert!(
                mapping_get(&saved, key).is_none(),
                "{key} must not be saved"
            );
        }
        assert_eq!(
            mapping_get(&saved, "pin_remote_file").and_then(serde_yaml::Value::as_str),
            Some("pins.yaml")
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn save_omits_kubo_settings_on_the_embedded_backend() {
        for extra_yaml in ["", "ipfs_backend: embedded\n"] {
            let path = temp_path("embedded");
            let mut config = ma_core::config::Config::from_yaml_str(&format!(
                "slug: sky\nkubo_rpc_url: http://kubo.example:5001\nkubo_key_alias: sky\nlog_level: debug\n{extra_yaml}"
            ))
            .unwrap();
            config.config_path = Some(path.clone());

            save_config(&config).unwrap();

            let saved = load_saved(&path);
            for key in KUBO_KEYS {
                assert!(
                    mapping_get(&saved, key).is_none(),
                    "{key} must not be saved on the embedded backend"
                );
            }
            assert_eq!(
                mapping_get(&saved, "log_level").and_then(serde_yaml::Value::as_str),
                Some("debug")
            );

            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn save_keeps_kubo_settings_on_the_kubo_backend() {
        let path = temp_path("kubo");
        let mut config = ma_core::config::Config::from_yaml_str(
            "slug: sky\nipfs_backend: kubo\nkubo_rpc_url: http://kubo.example:5001\nkubo_key_alias: sky\n",
        )
        .unwrap();
        config.config_path = Some(path.clone());

        save_config(&config).unwrap();

        let saved = load_saved(&path);
        assert_eq!(
            mapping_get(&saved, "kubo_rpc_url").and_then(serde_yaml::Value::as_str),
            Some("http://kubo.example:5001")
        );
        assert_eq!(
            mapping_get(&saved, "kubo_key_alias").and_then(serde_yaml::Value::as_str),
            Some("sky")
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn save_preserves_extra_keys() {
        let path = temp_path("extra");
        let mut config = ma_core::config::Config::from_yaml_str(
            "slug: sky\nowners:\n  - did:ma:alice\nglobal_key: secret\n",
        )
        .unwrap();
        config.config_path = Some(path.clone());

        save_config(&config).unwrap();

        let saved = load_saved(&path);
        assert_eq!(
            mapping_get(&saved, "global_key").and_then(serde_yaml::Value::as_str),
            Some("secret")
        );
        assert!(matches!(
            mapping_get(&saved, "owners"),
            Some(serde_yaml::Value::Sequence(_))
        ));

        let _ = std::fs::remove_file(path);
    }
}
