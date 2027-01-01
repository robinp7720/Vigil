use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarSnapshot {
    pub outputs: BTreeMap<String, OutputState>,
    pub focused_output: Option<String>,
    pub system: SystemState,
    pub activities: ActivityState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputRole {
    Primary,
    Reduced,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceHealth {
    Healthy,
    Stale { since_epoch: i64 },
    Disconnected { message: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SerializableSourceHealth {
    Healthy,
    Stale { since_epoch: i64 },
    Disconnected { message: String },
}

impl Serialize for SourceHealth {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = match self {
            SourceHealth::Healthy => SerializableSourceHealth::Healthy,
            SourceHealth::Stale { since_epoch } => SerializableSourceHealth::Stale {
                since_epoch: *since_epoch,
            },
            SourceHealth::Disconnected { message } => SerializableSourceHealth::Disconnected {
                message: message.clone(),
            },
        };

        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SourceHealth {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = SerializableSourceHealth::deserialize(deserializer)?;
        Ok(match value {
            SerializableSourceHealth::Healthy => SourceHealth::Healthy,
            SerializableSourceHealth::Stale { since_epoch } => SourceHealth::Stale { since_epoch },
            SerializableSourceHealth::Disconnected { message } => {
                SourceHealth::Disconnected { message }
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StateUpdate {
    Outputs(Vec<OutputState>),
    FocusedOutput(Option<String>),
    System(SystemUpdate),
    /// Replaying a cached value must not extend its freshness window.
    CachedSystem {
        value: SystemUpdate,
        fetched_at: i64,
    },
    Activity(ActivityUpdate),
    Health {
        source: SourceId,
        health: SourceHealth,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputState {
    pub name: String,
    /// A fullscreen window covers an active workspace on this output.
    #[serde(default)]
    pub fullscreen: bool,
    pub workspaces: Vec<WorkspaceState>,
    #[serde(default)]
    pub windows: Vec<WindowState>,
    pub focused_window: Option<WindowState>,
    pub urgent: bool,
    #[serde(default)]
    pub changed_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub id: String,
    pub label: String,
    pub output: String,
    pub active: bool,
    pub urgent: bool,
    #[serde(default)]
    pub changed_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    pub id: String,
    pub app_id: Option<String>,
    pub title: String,
    pub urgent: bool,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub changed_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemState {
    #[serde(default)]
    pub keyboard_layout: KeyboardLayoutState,
    pub resources: ResourceState,
    #[serde(default)]
    pub storage: StorageState,
    #[serde(default)]
    pub ai_usage: AiUsageState,
    pub network: NetworkState,
    pub bluetooth: BluetoothState,
    pub audio: AudioState,
    #[serde(default)]
    pub brightness: BrightnessState,
    pub power: PowerState,
    pub clock: ClockState,
    pub media: Option<MediaState>,
    pub calendar: Option<CalendarEvent>,
    #[serde(default)]
    pub calendar_agenda: Option<CalendarAgenda>,
    pub timers: Vec<TimerState>,
    #[serde(default)]
    pub notifications: NotificationState,
    pub source_health: BTreeMap<SourceId, SourceHealth>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemUpdate {
    KeyboardLayout(KeyboardLayoutState),
    Resources(ResourceState),
    Storage(StorageState),
    AiUsage(AiUsageState),
    Network(NetworkState),
    Bluetooth(BluetoothState),
    Audio(AudioState),
    Brightness(BrightnessState),
    Power(PowerState),
    Clock(ClockState),
    Media(Option<MediaState>),
    Calendar(Option<CalendarEvent>),
    CalendarAgenda(Option<CalendarAgenda>),
    Timers(Vec<TimerState>),
    Notifications(NotificationState),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationUrgency {
    Low,
    #[default]
    Normal,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationAction {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub app_icon: Option<String>,
    pub summary: String,
    pub body: String,
    pub actions: Vec<NotificationAction>,
    pub urgency: NotificationUrgency,
    pub image_path: Option<PathBuf>,
    #[serde(skip)]
    pub transient_image: Option<crate::notifications::TransientImage>,
    pub desktop_entry: Option<String>,
    pub progress: Option<u8>,
    pub received_at: i64,
    pub expires_at: Option<i64>,
    pub transient: bool,
    pub resident: bool,
    pub actionable: bool,
    pub duplicate_count: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationState {
    pub items: Vec<Notification>,
    pub visible_ids: Vec<u32>,
    pub unread_count: u16,
    pub dnd: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardLayoutState {
    pub current_index: Option<u8>,
    pub current_name: Option<String>,
    #[serde(default)]
    pub layouts: Vec<KeyboardLayoutOption>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardLayoutOption {
    pub index: u8,
    pub name: String,
    pub layout: Option<String>,
    pub variant: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceState {
    pub cpu_percent: Option<u8>,
    pub memory_percent: Option<u8>,
}

/// One entry per local filesystem; bind mounts and subvolumes share capacity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageState {
    pub filesystems: Vec<FilesystemUsage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemUsage {
    pub mount_point: String,
    pub filesystem: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    /// Percentage of space usable by this user, including reserved-space effects.
    pub used_percent: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiQuota {
    pub used_percent: u8,
    pub window_minutes: u64,
    pub resets_at: Option<i64>,
    #[serde(default)]
    pub estimate: AiQuotaEstimate,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AiQuotaEstimate {
    #[default]
    Collecting,
    Stale,
    ResetDue,
    Exhausted,
    NoRecentBurn {
        sample_seconds: u64,
    },
    Available {
        remaining_seconds: u64,
        exhausts_at: i64,
        sample_seconds: u64,
        used_percent_delta: u8,
        lasts_until_reset: Option<bool>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiUsageState {
    pub day: String,
    pub codex: AiProviderUsage,
    pub claude: AiProviderUsage,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiProviderUsage {
    pub available: bool,
    pub tokens: TokenUsage,
    pub last_event_at: Option<i64>,
    pub quotas: Vec<AiQuota>,
    pub quota_observed_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ConnectivityState {
    #[default]
    Unknown,
    Disconnected,
    Connecting,
    Connected,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkState {
    pub connectivity: ConnectivityState,
    pub icon_hint: Option<String>,
    pub label: Option<String>,
    #[serde(default)]
    pub wifi_available: bool,
    #[serde(default)]
    pub ethernet_available: bool,
    #[serde(default)]
    pub wifi_enabled: Option<bool>,
    #[serde(default)]
    pub interface: Option<String>,
    #[serde(default)]
    pub download_bytes_per_second: Option<u64>,
    #[serde(default)]
    pub upload_bytes_per_second: Option<u64>,
    #[serde(default)]
    pub download_history: Vec<u64>,
    #[serde(default)]
    pub upload_history: Vec<u64>,
    /// One entry per SSID and security kind: in range, saved, or both.
    #[serde(default)]
    pub networks: Vec<WifiNetworkState>,
    #[serde(default)]
    pub vpns: Vec<VpnState>,
    #[serde(default)]
    pub scanning: bool,
    /// Counts finished Wi-Fi connection attempts so a form can tell the result
    /// of its own request from the error an earlier one left behind.
    #[serde(default)]
    pub wifi_attempts: u64,
    /// The last request that failed without belonging to a listed network.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WifiSecurity {
    #[default]
    Open,
    /// Opportunistic encryption (OWE): no password, but not readable over the air.
    Enhanced,
    Personal,
    Enterprise,
    /// WEP, which needs key indexes the quick settings form does not offer.
    Legacy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkOperation {
    Connecting,
    Disconnecting,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiNetworkState {
    /// Stable across scans: the SSID bytes in hex and the security kind.
    pub id: String,
    pub ssid: String,
    pub security: WifiSecurity,
    /// Signal level from 0 to 4; `None` while out of range. Levels instead of
    /// percentages keep small fluctuations from changing the state.
    pub signal: Option<u8>,
    pub connected: bool,
    pub saved: Option<SavedNetworkState>,
    pub operation: Option<NetworkOperation>,
    /// The saved password was rejected and can be entered again.
    pub needs_password: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedNetworkState {
    pub uuid: String,
    pub autoconnect: bool,
    /// Whether a new password alone can repair it, unlike a certificate login.
    pub password_editable: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnState {
    pub uuid: String,
    pub name: String,
    pub connected: bool,
    pub operation: Option<NetworkOperation>,
    pub error: Option<String>,
}

/// A password on its way to NetworkManager. Formatting and serializing it
/// yield a placeholder, so logs and saved routines cannot contain it.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<redacted>")
    }
}

impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("<redacted>")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WifiCredentials {
    None,
    Password(Secret),
    Enterprise(EnterpriseCredentials),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseCredentials {
    pub method: EapMethod,
    pub identity: String,
    pub password: Secret,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EapMethod {
    Peap(EapTunnel),
    /// TTLS, with PAP inside the tunnel instead of MSCHAPv2 when `pap` is set.
    Ttls {
        tunnel: EapTunnel,
        pap: bool,
    },
    /// EAP-PWD authenticates both sides with the password; no certificates.
    Pwd,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EapTunnel {
    pub anonymous_identity: Option<String>,
    pub server: ServerCheck,
}

/// How to check that the login server belongs to the network's owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerCheck {
    /// Any publicly trusted authority, so the server name must match too.
    SystemAuthorities {
        domain: String,
    },
    Certificate {
        path: PathBuf,
        domain: Option<String>,
    },
    Unverified,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothState {
    #[serde(default)]
    pub available: bool,
    pub powered: bool,
    pub connected_device: Option<String>,
    pub audio_device: Option<String>,
    #[serde(default)]
    pub discovering: bool,
    #[serde(default)]
    pub devices: Vec<BluetoothDeviceState>,
    #[serde(default)]
    pub pairing_prompt: Option<BluetoothPairingPrompt>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothDeviceState {
    pub address: String,
    pub name: String,
    pub icon_name: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub audio_capable: bool,
    pub battery_percent: Option<u8>,
    pub rssi: Option<i16>,
    pub operation: Option<BluetoothDeviceOperation>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BluetoothDeviceOperation {
    Connecting,
    Disconnecting,
    Pairing,
    Forgetting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothPairingPrompt {
    pub id: u64,
    pub address: String,
    pub device_name: String,
    pub kind: BluetoothPairingPromptKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BluetoothPairingPromptKind {
    ConfirmPasskey { passkey: u32 },
    EnterPinCode,
    EnterPasskey,
    DisplayPinCode { pin_code: String },
    DisplayPasskey { passkey: u32, entered: u16 },
    Authorize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BluetoothPairingResponse {
    Accept,
    PinCode(String),
    Passkey(u32),
    Reject,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioState {
    pub volume_percent: Option<u8>,
    pub muted: bool,
    #[serde(default)]
    pub outputs: Vec<AudioOutputState>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioOutputState {
    pub name: String,
    pub description: String,
    pub alias: Option<String>,
    pub port_description: Option<String>,
    pub port_type: Option<String>,
    pub bus: Option<String>,
    pub is_default: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrightnessState {
    pub device: Option<String>,
    pub percent: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PowerProfile {
    Performance,
    #[default]
    Balanced,
    PowerSaver,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopContext {
    #[default]
    Overview,
    Keyboard,
    Resources,
    Storage,
    Cast,
    Network,
    Bluetooth,
    Audio,
    Power,
    Clock,
    Notifications,
}

impl DesktopContext {
    pub const ALL: [Self; 11] = [
        Self::Overview,
        Self::Keyboard,
        Self::Resources,
        Self::Storage,
        Self::Cast,
        Self::Network,
        Self::Bluetooth,
        Self::Audio,
        Self::Power,
        Self::Clock,
        Self::Notifications,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Keyboard => "keyboard",
            Self::Resources => "resources",
            Self::Storage => "storage",
            Self::Cast => "cast",
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
            Self::Audio => "audio",
            Self::Power => "power",
            Self::Clock => "clock",
            Self::Notifications => "notifications",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextHealth {
    #[default]
    Healthy,
    Degraded,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContextAction {
    SelectKeyboardLayout {
        index: u8,
    },
    SetWifiEnabled {
        enabled: bool,
    },
    ConnectNetwork {
        uuid: String,
    },
    DisconnectNetwork {
        uuid: String,
    },
    SetBluetoothPowered {
        powered: bool,
    },
    ConnectBluetoothDevice {
        address: String,
    },
    DisconnectBluetoothDevice {
        address: String,
    },
    SetVolumePercent {
        percent: u8,
    },
    ToggleMute,
    SetAudioOutput {
        sink_name: String,
    },
    ControlMedia {
        player: String,
        action: MediaControlAction,
    },
    SetBrightnessPercent {
        device: String,
        percent: u8,
    },
    SetPowerProfile {
        profile: PowerProfile,
    },
    PauseTimer {
        id: String,
    },
    ResumeTimer {
        id: String,
    },
    CancelTimer {
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextActionSpec {
    pub title: String,
    pub subtitle: String,
    pub icon_name: String,
    pub accessory: Option<String>,
    pub action: ContextAction,
    /// Set for 0–100 level actions; clients show a slider at this value and
    /// send the action with the chosen percent instead of fixed steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    pub context: DesktopContext,
    pub title: String,
    pub icon_name: String,
    pub summary: String,
    pub detail: String,
    pub health: ContextHealth,
    pub actions: Vec<ContextActionSpec>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerState {
    #[serde(default)]
    pub battery_present: bool,
    pub battery_percent: Option<u8>,
    pub charging: bool,
    pub profile: PowerProfile,
    #[serde(default)]
    pub profiles_unavailable: bool,
    /// Profiles the daemon offers; empty when it could not be asked.
    #[serde(default)]
    pub available_profiles: Vec<PowerProfile>,
    /// Why power-profiles-daemon is holding performance back, if it is.
    #[serde(default)]
    pub performance_degraded: Option<String>,
    #[serde(default)]
    pub stats: PowerStats,
    /// Shared across UI snapshots, never persisted or sent to clients.
    #[serde(skip)]
    pub history: std::sync::Arc<BatteryHistory>,
    #[serde(default)]
    pub changed_at: i64,
}

/// UPower records level changes and rate readings at different times.
/// Missing readings delimit gaps, including time spent on mains power for draw.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatteryHistory {
    pub level: Vec<BatteryReading>,
    pub draw_mw: Vec<BatteryReading>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryReading {
    pub at: i64,
    pub value: Option<u32>,
}

impl BatteryHistory {
    pub const WINDOW: i64 = 3600;

    pub fn record(&mut self, at: i64, percent: Option<u8>, draw_mw: Option<u32>) {
        for (samples, value) in [
            (&mut self.level, percent.map(u32::from)),
            (&mut self.draw_mw, draw_mw),
        ] {
            // Profile change signals can coincide with a poll. Replace the
            // reading for this second and discard future samples after clock jumps.
            samples.retain(|sample| (at - Self::WINDOW..at).contains(&sample.at));
            samples.push(BatteryReading { at, value });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BatteryIdle {
    Full,
    PluggedIn,
    Unknown,
}

/// Live readings shown on the Power page. Every field is optional because
/// desktops, laptops and sandboxes expose different subsets of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerStats {
    #[serde(default)]
    pub battery_idle: Option<BatteryIdle>,
    /// Battery charge or discharge rate in milliwatts.
    pub energy_rate_mw: Option<u32>,
    pub time_to_empty_seconds: Option<u64>,
    pub time_to_full_seconds: Option<u64>,
    pub energy_now_mwh: Option<u32>,
    pub energy_full_mwh: Option<u32>,
    pub energy_full_design_mwh: Option<u32>,
    pub cycle_count: Option<u32>,
    pub charge_limit_percent: Option<u8>,
    /// CPU package temperature in whole degrees Celsius.
    pub cpu_temp_celsius: Option<i16>,
    pub cpu_freq_mhz: Option<u32>,
    pub cpu_max_freq_mhz: Option<u32>,
    /// The CPU energy/performance preference the active profile selected.
    pub cpu_energy_preference: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockState {
    pub epoch_seconds: i64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaState {
    pub player: String,
    pub status: PlaybackStatus,
    pub title: Option<String>,
    pub artist: Option<String>,
    #[serde(default)]
    pub art_url: Option<String>,
    #[serde(default)]
    pub changed_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    pub title: String,
    pub location: Option<String>,
    pub start_epoch: i64,
    pub end_epoch: Option<i64>,
    #[serde(default)]
    pub changed_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarAgenda {
    pub year: i32,
    pub month: u32,
    pub events: Vec<CalendarAgendaEvent>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarAgendaEvent {
    pub id: String,
    pub title: String,
    pub location: Option<String>,
    pub calendar: Option<String>,
    pub start_epoch: i64,
    pub end_epoch: i64,
    pub all_day: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimerState {
    pub id: String,
    pub label: String,
    pub remaining_seconds: u64,
    pub target_epoch: Option<i64>,
    pub completed: bool,
    #[serde(default)]
    pub changed_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockscreenSnapshot {
    pub active_timer_label: Option<String>,
    pub active_timer_remaining_seconds: Option<u64>,
    pub network_label: String,
    pub power_label: String,
    pub unread_notifications: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityState {
    pub items: BTreeMap<String, CommandActivity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ActivityStatus {
    #[default]
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandActivity {
    pub id: String,
    pub label: String,
    pub cwd: PathBuf,
    pub status: ActivityStatus,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub exit_code: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivityUpdate {
    Started(CommandActivity),
    Finished {
        id: String,
        finished_at: i64,
        exit_code: i32,
    },
    Snapshot(Vec<CommandActivity>),
    Removed {
        id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceId {
    Compositor,
    Power,
    Resources,
    Storage,
    AiUsage,
    Network,
    Bluetooth,
    Audio,
    Brightness,
    Media,
    Calendar,
    CalendarAgenda,
    Timers,
    Notifications,
    Activity,
    #[default]
    Clock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Previous,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaControlAction {
    Previous,
    Next,
    PlayPause,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionIntent {
    SwitchWorkspace {
        output: String,
        workspace: String,
    },
    CycleWorkspace {
        output: String,
        direction: Direction,
    },
    FocusWindow {
        output: String,
        window_id: String,
    },
    ToggleKeyboardLayout,
    SelectKeyboardLayout {
        index: u8,
    },
    OpenLauncher {
        output: String,
    },
    OpenWindowSearch {
        output: String,
    },
    /// Open the desktop's settings app, when one is installed.
    OpenSettings,
    OpenContextQuery {
        context: DesktopContext,
        output: String,
    },
    ControlMedia {
        player: String,
        action: MediaControlAction,
    },
    SetVolumePercent {
        percent: u8,
    },
    ToggleMute,
    SetAudioOutput {
        sink_name: String,
    },
    SetWifiEnabled {
        enabled: bool,
    },
    SetWifiScanning {
        enabled: bool,
    },
    /// Join a network in range, or retry a saved one with a new password.
    JoinWifiNetwork {
        id: String,
        credentials: WifiCredentials,
    },
    /// Activate a saved Wi-Fi network or VPN.
    ConnectNetwork {
        uuid: String,
    },
    DisconnectNetwork {
        uuid: String,
    },
    CancelWifiConnection,
    ForgetNetwork {
        uuid: String,
    },
    SetNetworkAutoconnect {
        uuid: String,
        enabled: bool,
    },
    OpenNetworkEditor,
    SetBluetoothPowered {
        powered: bool,
    },
    SetBluetoothDiscovery {
        enabled: bool,
    },
    ConnectBluetoothDevice {
        address: String,
    },
    DisconnectBluetoothDevice {
        address: String,
    },
    PairBluetoothDevice {
        address: String,
    },
    ForgetBluetoothDevice {
        address: String,
    },
    RespondBluetoothPairing {
        prompt_id: u64,
        response: BluetoothPairingResponse,
    },
    CancelBluetoothPairing {
        address: String,
    },
    SetBrightnessPercent {
        device: String,
        percent: u8,
    },
    CyclePowerProfile {
        direction: Direction,
    },
    SetPowerProfile {
        profile: PowerProfile,
    },
    OpenCalendar,
    StartTimer {
        label: String,
        duration_seconds: u64,
    },
    PauseTimer {
        id: String,
    },
    ResumeTimer {
        id: String,
    },
    CancelTimer {
        id: String,
    },
    /// A Hyprland monitor layout from `hypr/scripts/modes/`.
    SetDisplayMode {
        mode: String,
    },
    ToggleNightLight,
    /// Reapply wallpapers and regenerate the matugen theme from them.
    ReapplyTheme,
}

#[cfg(test)]
mod tests {
    use super::{AudioState, BluetoothState, MediaState, NetworkState, PowerState};

    #[test]
    fn network_state_deserializes_without_new_wifi_radio_field() {
        let state: NetworkState = serde_json::from_str(
            r#"{"connectivity":"Connected","icon_hint":null,"label":"Ethernet"}"#,
        )
        .unwrap();

        assert_eq!(state.wifi_enabled, None);
        assert!(!state.wifi_available);
        assert!(!state.ethernet_available);
        assert_eq!(state.interface, None);
        assert!(state.download_history.is_empty());
        assert!(state.upload_history.is_empty());
    }

    #[test]
    fn hardware_capabilities_default_to_absent_for_older_payloads() {
        let bluetooth: BluetoothState = serde_json::from_str(
            r#"{"powered":false,"connected_device":null,"audio_device":null}"#,
        )
        .unwrap();
        let power: PowerState = serde_json::from_str(
            r#"{"battery_percent":null,"charging":false,"profile":"Balanced","changed_at":0}"#,
        )
        .unwrap();

        assert!(!bluetooth.available);
        assert!(!power.battery_present);
    }

    #[test]
    fn media_state_deserializes_without_artwork_uri() {
        let state: MediaState = serde_json::from_str(
            r#"{"player":"firefox","status":"Playing","title":"Track","artist":"Artist"}"#,
        )
        .unwrap();

        assert_eq!(state.art_url, None);
    }

    #[test]
    fn audio_state_deserializes_without_output_inventory() {
        let state: AudioState =
            serde_json::from_str(r#"{"volume_percent":42,"muted":false}"#).unwrap();

        assert!(state.outputs.is_empty());
    }
}
