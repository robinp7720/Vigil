use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::overrides;

#[derive(Debug, Error)]
enum ConfigError {
    #[error("{0}")]
    Validation(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfig {
    pub primary_output: Option<String>,
    /// Overrides the `LC_TIME` locale used for calendar/date formatting.
    /// `None` (the default) follows the system locale.
    pub locale: Option<String>,
    pub thresholds: ThresholdConfig,
    pub modules: ModuleConfig,
    pub freshness: FreshnessConfig,
    pub retry_backoff: RetryBackoffConfig,
    pub command_activity: CommandActivityConfig,
    pub experience: ExperienceConfig,
    pub style: StyleConfig,
    pub routines: RoutineConfig,
    pub notifications: NotificationConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            primary_output: Some("DP-5".to_string()),
            locale: None,
            thresholds: ThresholdConfig::default(),
            modules: ModuleConfig::default(),
            freshness: FreshnessConfig::default(),
            retry_backoff: RetryBackoffConfig::default(),
            command_activity: CommandActivityConfig::default(),
            experience: ExperienceConfig::default(),
            style: StyleConfig::default(),
            routines: RoutineConfig::default(),
            notifications: NotificationConfig::default(),
        }
    }
}

impl AppConfig {
    /// Read the config with its machine-local overrides applied.
    pub fn load(path: &Path) -> Result<AppConfig> {
        let mut table = read_table(path)?;
        overlay(&mut table, overrides::read(path)?);
        Self::from_table(table)
    }

    /// Overrides are written by a settings app and can go stale when the main
    /// config changes. They must never keep the bar from starting.
    pub fn load_or_base(path: &Path) -> Result<AppConfig> {
        Self::load(path).or_else(|error| {
            if !overrides::path(path).exists() {
                return Err(error);
            }
            let base = Self::load_base(path)?;
            tracing::warn!("ignoring {}: {error:#}", overrides::path(path).display());
            Ok(base)
        })
    }

    pub fn load_base(path: &Path) -> Result<AppConfig> {
        Self::from_table(read_table(path)?)
    }

    pub fn from_toml(text: &str) -> Result<AppConfig> {
        Self::from_table(text.parse()?)
    }

    pub(crate) fn from_table(mut table: toml::Table) -> Result<AppConfig> {
        // Event-driven inputs explicitly report disconnects. Older examples
        // advertised unused expiry knobs, so accept and identify them on load.
        for (section, keys) in [
            (
                "freshness",
                &[
                    "compositor_seconds",
                    "network_seconds",
                    "bluetooth_seconds",
                    "media_seconds",
                    "activity_seconds",
                ][..],
            ),
            ("retry_backoff", &["activity_seconds"][..]),
        ] {
            if let Some(options) = table.get_mut(section).and_then(toml::Value::as_table_mut) {
                for &key in keys {
                    if options.remove(key).is_some() {
                        eprintln!(
                            "Vigil: remove deprecated setting {section}.{key} (event-driven input)"
                        );
                    }
                }
            }
        }
        let config: AppConfig = table.try_into()?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        for module in &self.modules.reduced {
            if !matches!(
                module,
                ModuleName::Workspaces
                    | ModuleName::FocusedTitle
                    | ModuleName::FocusedApp
                    | ModuleName::CriticalWarning
                    | ModuleName::Clock
            ) {
                return Err(ConfigError::Validation(format!("modules.reduced does not support {module:?}. Use workspaces, focused_app, focused_title, critical_warning or clock")).into());
            }
        }
        validate_percent(
            "thresholds.battery_low_percent",
            self.thresholds.battery_low_percent,
        )?;
        validate_percent(
            "thresholds.battery_critical_percent",
            self.thresholds.battery_critical_percent,
        )?;

        if self.thresholds.battery_critical_percent >= self.thresholds.battery_low_percent {
            return Err(ConfigError::Validation(
                "battery_critical_percent must be lower than battery_low_percent".to_string(),
            )
            .into());
        }

        validate_positive(
            "thresholds.critical_snooze_seconds",
            self.thresholds.critical_snooze_seconds,
        )?;

        validate_positive(
            "freshness.resources_seconds",
            self.freshness.resources_seconds,
        )?;
        validate_positive(
            "freshness.ai_usage_seconds",
            self.freshness.ai_usage_seconds,
        )?;
        validate_positive("freshness.storage_seconds", self.freshness.storage_seconds)?;
        validate_positive("freshness.power_seconds", self.freshness.power_seconds)?;
        validate_positive(
            "freshness.brightness_seconds",
            self.freshness.brightness_seconds,
        )?;
        validate_positive(
            "freshness.calendar_seconds",
            self.freshness.calendar_seconds,
        )?;
        validate_positive("freshness.timers_seconds", self.freshness.timers_seconds)?;

        validate_positive(
            "retry_backoff.compositor_seconds",
            self.retry_backoff.compositor_seconds,
        )?;
        validate_positive(
            "retry_backoff.power_seconds",
            self.retry_backoff.power_seconds,
        )?;
        validate_positive(
            "retry_backoff.network_seconds",
            self.retry_backoff.network_seconds,
        )?;
        validate_positive(
            "retry_backoff.brightness_seconds",
            self.retry_backoff.brightness_seconds,
        )?;
        validate_positive(
            "retry_backoff.bluetooth_seconds",
            self.retry_backoff.bluetooth_seconds,
        )?;
        validate_positive(
            "retry_backoff.media_seconds",
            self.retry_backoff.media_seconds,
        )?;
        validate_positive(
            "retry_backoff.calendar_seconds",
            self.retry_backoff.calendar_seconds,
        )?;
        validate_positive(
            "routines.minimum_repetitions",
            u64::from(self.routines.minimum_repetitions),
        )?;
        validate_positive(
            "routines.retention_days",
            u64::from(self.routines.retention_days),
        )?;
        validate_positive(
            "notifications.history_days",
            u64::from(self.notifications.history_days),
        )?;
        validate_positive(
            "notifications.history_limit",
            u64::from(self.notifications.history_limit),
        )?;
        validate_positive(
            "notifications.visible_limit",
            u64::from(self.notifications.visible_limit),
        )?;
        validate_positive(
            "notifications.dnd_queue_limit",
            u64::from(self.notifications.dnd_queue_limit),
        )?;
        validate_positive(
            "notifications.preview_seconds",
            self.notifications.preview_seconds,
        )?;

        for (name, value) in [
            ("surface_margin", self.style.surface_margin),
            ("bar_padding", self.style.bar_padding),
            ("panel_margin", self.style.panel_margin),
            ("panel_bottom_margin", self.style.panel_bottom_margin),
            ("panel_radius", self.style.panel_radius),
            ("card_radius", self.style.card_radius),
            ("context_radius", self.style.context_radius),
        ] {
            if !(0..=256).contains(&value) {
                return Err(ConfigError::Validation(format!(
                    "style.{name} must be between 0 and 256"
                ))
                .into());
            }
        }
        Ok(())
    }

    pub fn motion_style(&self) -> MotionStyle {
        self.experience.motion
    }
}

pub(crate) fn read_table(path: &Path) -> Result<toml::Table> {
    std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?
        .parse()
        .with_context(|| format!("failed to parse {}", path.display()))
}

/// Merge tables key by key. Any other value, including a list, is replaced.
pub(crate) fn overlay(base: &mut toml::Table, overrides: toml::Table) {
    for (key, value) in overrides {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(value)) => overlay(base, value),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeConfigReload {
    /// The next config, keeping the current value of sections that need a restart.
    pub config: AppConfig,
    pub restart_required: Vec<String>,
}

pub fn reload_runtime_config(current: &AppConfig, next: AppConfig) -> RuntimeConfigReload {
    let mut config = next;
    let mut restart_required = Vec::new();
    macro_rules! keep_until_restart {
        ($($section:ident),*) => {$(
            if config.$section != current.$section {
                restart_required.push(stringify!($section).to_string());
                config.$section = current.$section.clone();
            }
        )*};
    }
    keep_until_restart!(
        locale,
        style,
        freshness,
        retry_backoff,
        command_activity,
        notifications
    );
    RuntimeConfigReload {
        config,
        restart_required,
    }
}

/// Native geometry cannot be changed by GTK CSS. Changes require a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StyleConfig {
    pub surface_margin: i32,
    pub bar_padding: i32,
    pub panel_margin: i32,
    pub panel_bottom_margin: i32,
    pub panel_radius: i32,
    pub card_radius: i32,
    pub context_radius: i32,
    pub shadows: bool,
}

impl Default for StyleConfig {
    fn default() -> Self {
        Self {
            surface_margin: 5,
            bar_padding: 12,
            panel_margin: 28,
            panel_bottom_margin: 32,
            panel_radius: 18,
            card_radius: 14,
            context_radius: 12,
            shadows: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThresholdConfig {
    pub calendar_soon_minutes: u64,
    pub timer_soon_minutes: u64,
    pub battery_low_percent: u8,
    pub battery_critical_percent: u8,
    pub work_completed_seconds: u64,
    pub critical_snooze_seconds: u64,
}

impl Default for ThresholdConfig {
    fn default() -> Self {
        Self {
            calendar_soon_minutes: 15,
            timer_soon_minutes: 5,
            battery_low_percent: 15,
            battery_critical_percent: 7,
            work_completed_seconds: 30,
            critical_snooze_seconds: 300,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModuleConfig {
    pub full: Vec<ModuleName>,
    pub reduced: Vec<ModuleName>,
}

impl Default for ModuleConfig {
    fn default() -> Self {
        Self {
            full: vec![
                ModuleName::Workspaces,
                ModuleName::FocusedApp,
                ModuleName::FocusedTitle,
                ModuleName::Context,
                ModuleName::KeyboardLayout,
                ModuleName::Resources,
                ModuleName::AiUsage,
                ModuleName::Network,
                ModuleName::Bluetooth,
                ModuleName::BluetoothAudio,
                ModuleName::Power,
                ModuleName::Notifications,
                ModuleName::Clock,
            ],
            reduced: vec![
                ModuleName::Workspaces,
                ModuleName::FocusedTitle,
                ModuleName::CriticalWarning,
                ModuleName::Clock,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleName {
    Workspaces,
    FocusedApp,
    FocusedTitle,
    Context,
    KeyboardLayout,
    Resources,
    AiUsage,
    Network,
    Bluetooth,
    BluetoothAudio,
    Power,
    Clock,
    Notifications,
    CriticalWarning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationConfig {
    pub enabled: bool,
    pub history_days: u16,
    pub history_limit: u16,
    pub visible_limit: u8,
    pub dnd_queue_limit: u8,
    pub preview_seconds: u64,
    pub low_timeout_seconds: u64,
    pub normal_timeout_seconds: u64,
    pub sound: bool,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            history_days: 7,
            history_limit: 100,
            visible_limit: 3,
            dnd_queue_limit: 20,
            preview_seconds: 8,
            low_timeout_seconds: 10,
            normal_timeout_seconds: 30,
            sound: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExperienceConfig {
    pub motion: MotionStyle,
    pub ambient_motion: AmbientMotion,
    pub suggestions: bool,
}

impl Default for ExperienceConfig {
    fn default() -> Self {
        Self {
            motion: MotionStyle::Bold,
            ambient_motion: AmbientMotion::Meaningful,
            suggestions: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionStyle {
    Calm,
    #[default]
    Bold,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmbientMotion {
    Off,
    #[default]
    Meaningful,
    Always,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutineConfig {
    pub enabled: bool,
    pub context: RoutineContextDetail,
    pub minimum_repetitions: u8,
    pub retention_days: u16,
}

impl Default for RoutineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            context: RoutineContextDetail::Rich,
            minimum_repetitions: 3,
            retention_days: 30,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineContextDetail {
    TimingOnly,
    MetadataMinimized,
    #[default]
    Rich,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FreshnessConfig {
    pub resources_seconds: u64,
    pub storage_seconds: u64,
    pub ai_usage_seconds: u64,
    pub power_seconds: u64,
    pub brightness_seconds: u64,
    pub calendar_seconds: u64,
    pub timers_seconds: u64,
}

impl Default for FreshnessConfig {
    fn default() -> Self {
        Self {
            resources_seconds: 15,
            storage_seconds: 90,
            ai_usage_seconds: 45,
            power_seconds: 30,
            brightness_seconds: 10,
            calendar_seconds: 130,
            timers_seconds: 5,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryBackoffConfig {
    pub compositor_seconds: u64,
    pub power_seconds: u64,
    pub network_seconds: u64,
    pub brightness_seconds: u64,
    pub bluetooth_seconds: u64,
    pub media_seconds: u64,
    pub calendar_seconds: u64,
}

impl Default for RetryBackoffConfig {
    fn default() -> Self {
        Self {
            compositor_seconds: 2,
            power_seconds: 8,
            network_seconds: 8,
            brightness_seconds: 5,
            bluetooth_seconds: 8,
            media_seconds: 8,
            calendar_seconds: 30,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandActivityConfig {
    pub allowlist: Vec<CommandRule>,
}

impl Default for CommandActivityConfig {
    fn default() -> Self {
        Self {
            allowlist: vec![
                CommandRule::new("Cargo build", ["cargo build"]),
                CommandRule::new("Cargo test", ["cargo test"]),
                CommandRule::new("Cargo run", ["cargo run"]),
                CommandRule::new("npm test", ["npm test"]),
                CommandRule::new("pnpm test", ["pnpm test"]),
                CommandRule::new("Pytest", ["pytest"]),
                CommandRule::new("Make", ["make"]),
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRule {
    pub label: String,
    pub prefixes: Vec<String>,
}

impl CommandRule {
    fn new(label: &str, prefixes: impl IntoIterator<Item = &'static str>) -> Self {
        Self {
            label: label.to_string(),
            prefixes: prefixes.into_iter().map(str::to_string).collect(),
        }
    }
}

fn validate_percent(path: &str, value: u8) -> Result<()> {
    if value > 100 {
        return Err(ConfigError::Validation(format!(
            "{path} must be between 0 and 100, got {value}"
        ))
        .into());
    }

    Ok(())
}

fn validate_positive(path: &str, value: u64) -> Result<()> {
    if value == 0 {
        return Err(ConfigError::Validation(format!("{path} must be greater than zero")).into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AmbientMotion, AppConfig, ModuleName, MotionStyle, RoutineContextDetail,
        reload_runtime_config,
    };

    #[test]
    fn native_style_defaults_and_user_geometry_are_validated() {
        let default = AppConfig::from_toml("").unwrap();
        assert_eq!(default.style.surface_margin, 5);
        assert_eq!(default.style.panel_radius, 18);
        assert!(default.style.shadows);
        let attached =
            AppConfig::from_toml("[style]\nsurface_margin = 0\npanel_radius = 0\nshadows = false")
                .unwrap();
        assert_eq!(attached.style.surface_margin, 0);
        assert!(!attached.style.shadows);
        assert!(AppConfig::from_toml("[style]\npanel_radius = -1").is_err());
        assert!(AppConfig::from_toml("[style]\nsurface_margin = 257").is_err());
        let reload = super::reload_runtime_config(&default, attached);
        assert_eq!(reload.restart_required, ["style"]);
        assert_eq!(reload.config.style, default.style);
    }

    #[test]
    fn defaults_match_the_approved_urgency_policy() {
        let config = AppConfig::default();
        assert_eq!(config.primary_output.as_deref(), Some("DP-5"));
        assert_eq!(config.thresholds.calendar_soon_minutes, 15);
        assert_eq!(config.thresholds.timer_soon_minutes, 5);
        assert_eq!(config.thresholds.battery_low_percent, 15);
        assert_eq!(config.thresholds.battery_critical_percent, 7);
        assert_eq!(config.thresholds.critical_snooze_seconds, 300);
        assert_eq!(config.experience.motion, MotionStyle::Bold);
        assert_eq!(config.experience.ambient_motion, AmbientMotion::Meaningful);
        assert!(config.experience.suggestions);
        assert!(config.routines.enabled);
        assert_eq!(config.routines.context, RoutineContextDetail::Rich);
        assert_eq!(config.routines.minimum_repetitions, 3);
        assert_eq!(config.routines.retention_days, 30);
    }

    #[test]
    fn tracked_shape_parses_and_merges_defaults() {
        let config = AppConfig::from_toml(include_str!("../config.example.toml")).unwrap();
        assert_eq!(config.primary_output.as_deref(), Some("DP-5"));
        assert_eq!(config.thresholds.work_completed_seconds, 30);
        assert_eq!(config.thresholds.critical_snooze_seconds, 300);
        assert_eq!(config.modules.reduced[0], ModuleName::Workspaces);
        assert_eq!(config.command_activity.allowlist.len(), 7);
        assert_eq!(config.experience.motion, MotionStyle::Bold);
        assert_eq!(config.routines.context, RoutineContextDetail::Rich);
    }

    #[test]
    fn retired_event_timeouts_are_accepted_but_not_exported() {
        let config = AppConfig::from_toml(
            "[freshness]\nnetwork_seconds = 10\n[retry_backoff]\nactivity_seconds = 5",
        )
        .unwrap();
        assert_eq!(config, AppConfig::default());
        assert!(
            !toml::to_string(&config)
                .unwrap()
                .contains("activity_seconds")
        );
        assert!(AppConfig::from_toml("[freshness]\nnetwork_second = 10").is_err());
        assert!(AppConfig::from_toml("[modules]\nreduced = ['network']").is_err());
        assert_eq!(
            reload_runtime_config(
                &config,
                AppConfig {
                    locale: Some("C".into()),
                    ..config.clone()
                }
            )
            .restart_required,
            ["locale"]
        );
    }

    #[test]
    fn locale_defaults_to_none_and_follows_the_system_locale() {
        let config = AppConfig::default();
        assert_eq!(config.locale, None);
    }

    #[test]
    fn locale_can_be_overridden_via_config() {
        let config = AppConfig::from_toml("locale = \"de_DE.UTF-8\"\n").unwrap();
        assert_eq!(config.locale.as_deref(), Some("de_DE.UTF-8"));
    }

    #[test]
    fn critical_battery_must_be_below_low_battery() {
        let text = "[thresholds]\nbattery_low_percent=7\nbattery_critical_percent=15\n";
        let error = AppConfig::from_toml(text).unwrap_err().to_string();
        assert!(error.contains("battery_critical_percent must be lower"));
    }

    #[test]
    fn reload_runtime_config_applies_threshold_module_and_primary_output_changes() {
        let current = AppConfig::default();
        let mut next = current.clone();
        next.primary_output = Some("DP-4".to_string());
        next.thresholds.battery_low_percent = 12;
        next.modules.reduced = vec![ModuleName::Workspaces, ModuleName::Clock];
        next.experience.motion = MotionStyle::Calm;
        next.routines.retention_days = 14;
        next.routines.enabled = false;

        let reloaded = reload_runtime_config(&current, next.clone());

        assert_eq!(reloaded.config, next);
        assert!(reloaded.restart_required.is_empty());
    }

    #[test]
    fn reload_runtime_config_applies_live_sections_beside_ones_needing_a_restart() {
        let current = AppConfig::default();
        let mut next = current.clone();
        next.thresholds.battery_low_percent = 12;
        next.freshness.power_seconds = 5;
        next.notifications.sound = false;

        let reloaded = reload_runtime_config(&current, next.clone());

        assert_eq!(reloaded.config.thresholds.battery_low_percent, 12);
        assert_eq!(reloaded.config.freshness, current.freshness);
        assert_eq!(reloaded.config.notifications, current.notifications);
        assert_eq!(reloaded.restart_required, ["freshness", "notifications"]);

        // The pending sections must not block later reloads or be forgotten.
        next.thresholds.battery_low_percent = 20;
        let again = reload_runtime_config(&reloaded.config, next);
        assert_eq!(again.config.thresholds.battery_low_percent, 20);
        assert_eq!(again.restart_required, ["freshness", "notifications"]);
    }
}
