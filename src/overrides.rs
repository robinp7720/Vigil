//! Machine-local settings layered over `config.toml`.
//!
//! They live in `config.local.toml` beside the main config, so a settings app
//! can change values without rewriting a file the user maintains by hand.
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Map, Value as Json};
use toml::{Table, Value};

use crate::config::{AppConfig, overlay, read_table};

pub fn path(config_path: &Path) -> PathBuf {
    config_path.with_extension("local.toml")
}

pub(crate) fn read(config_path: &Path) -> Result<Table> {
    let path = path(config_path);
    if !path.exists() {
        return Ok(Table::new());
    }
    read_table(&path)
}

/// What a settings app needs to draw its controls.
#[derive(Debug, Serialize)]
pub struct ConfigView {
    /// Every setting, with defaults filled in.
    pub effective: AppConfig,
    /// Only the settings changed on this machine.
    pub overrides: Table,
    /// Why the overrides are ignored, if they are invalid.
    pub error: Option<String>,
}

pub fn show(config_path: &Path) -> Result<ConfigView> {
    let error = AppConfig::load(config_path)
        .err()
        .map(|error| format!("{error:#}"));
    Ok(ConfigView {
        effective: AppConfig::load_or_base(config_path)?,
        overrides: read(config_path).unwrap_or_default(),
        error,
    })
}

/// Apply a JSON merge patch to the overrides. `null` restores the value from
/// `config.toml`, as does setting a value that already matches it. Nothing is
/// written unless the resulting config is valid.
pub fn set(config_path: &Path, patch: &str) -> Result<()> {
    let patch: Map<String, Json> =
        serde_json::from_str(patch).context("the patch must be a JSON object")?;
    let base = Table::try_from(AppConfig::load_base(config_path)?)?;
    let mut overrides = read(config_path)?;
    merge(&mut overrides, Some(&base), patch)?;

    let mut merged = read_table(config_path)?;
    overlay(&mut merged, overrides.clone());
    AppConfig::from_table(merged)?;
    write(config_path, &overrides)
}

pub fn reset(config_path: &Path) -> Result<()> {
    let path = path(config_path);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("failed to remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn merge(overrides: &mut Table, base: Option<&Table>, patch: Map<String, Json>) -> Result<()> {
    for (key, value) in patch {
        let base = base.and_then(|base| base.get(&key));
        match value {
            Json::Null => {
                overrides.remove(&key);
            }
            Json::Object(patch) => {
                let mut section = match overrides.remove(&key) {
                    Some(Value::Table(section)) => section,
                    _ => Table::new(),
                };
                merge(&mut section, base.and_then(Value::as_table), patch)?;
                if !section.is_empty() {
                    overrides.insert(key, Value::Table(section));
                }
            }
            value => {
                let value = Value::try_from(value)
                    .with_context(|| format!("{key} has an unsupported value"))?;
                if base == Some(&value) {
                    overrides.remove(&key);
                } else {
                    overrides.insert(key, value);
                }
            }
        }
    }
    Ok(())
}

fn write(config_path: &Path, overrides: &Table) -> Result<()> {
    if overrides.is_empty() {
        return reset(config_path);
    }
    let path = path(config_path);
    let parent = path.parent().filter(|path| !path.as_os_str().is_empty());
    let mut file = tempfile::NamedTempFile::new_in(parent.unwrap_or(Path::new(".")))?;
    writeln!(
        file,
        "# Settings changed on this machine with `vigil config set`.\n\
         # They take precedence over config.toml. Delete this file to reset them.\n"
    )?;
    file.write_all(toml::to_string(overrides)?.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(&path)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MotionStyle;

    const BASE: &str = "primary_output = 'DP-3'\n[modules]\nfull = ['clock', 'power']\n\
                        [thresholds]\nbattery_low_percent = 15\n[experience]\nmotion = 'calm'\n";

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        std::fs::write(&config, BASE).unwrap();
        (directory, config)
    }

    #[test]
    fn overrides_change_single_keys_and_leave_the_main_config_alone() {
        let (_directory, config) = fixture();
        set(
            &config,
            r#"{"experience":{"motion":"bold"},"modules":{"full":["clock"]}}"#,
        )
        .unwrap();
        let loaded = AppConfig::load(&config).unwrap();
        assert_eq!(loaded.experience.motion, MotionStyle::Bold);
        assert_eq!(loaded.modules.full.len(), 1, "lists are replaced");
        assert_eq!(loaded.primary_output.as_deref(), Some("DP-3"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), BASE);
        assert_eq!(show(&config).unwrap().overrides.len(), 2);
    }

    #[test]
    fn null_or_the_original_value_removes_an_override() {
        let (_directory, config) = fixture();
        set(
            &config,
            r#"{"experience":{"motion":"bold"},"notifications":{"sound":false}}"#,
        )
        .unwrap();
        // The second value is a built-in default that config.toml never mentions.
        set(
            &config,
            r#"{"experience":{"motion":null},"notifications":{"sound":true}}"#,
        )
        .unwrap();
        assert!(!path(&config).exists());
        reset(&config).unwrap();
    }

    #[test]
    fn invalid_changes_are_rejected_without_touching_the_file() {
        let (_directory, config) = fixture();
        set(&config, r#"{"thresholds":{"battery_low_percent":20}}"#).unwrap();
        let before = std::fs::read_to_string(path(&config)).unwrap();
        for patch in [
            r#"{"thresholds":{"battery_low_percent":5}}"#,
            r#"{"thresholds":{"unknown":5}}"#,
            r#"{"experience":{"motion":[null]}}"#,
            "[]",
        ] {
            assert!(set(&config, patch).is_err(), "{patch}");
        }
        assert_eq!(std::fs::read_to_string(path(&config)).unwrap(), before);
    }

    #[test]
    fn stale_overrides_fall_back_to_the_main_config() {
        let (_directory, config) = fixture();
        for text in ["[thresholds]\nbattery_low_percent = 3\n", "not toml"] {
            std::fs::write(path(&config), text).unwrap();
            assert!(AppConfig::load(&config).is_err());
            let view = show(&config).unwrap();
            assert_eq!(view.effective.thresholds.battery_low_percent, 15);
            assert!(view.error.is_some());
        }
        std::fs::write(&config, "broken").unwrap();
        assert!(AppConfig::load_or_base(&config).is_err());
    }
}
