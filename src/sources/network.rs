mod wifi;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use zbus::{
    MatchRule, Message,
    blocking::{Connection, MessageIterator, fdo::ObjectManagerProxy},
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    ConnectivityState, NetworkState, SourceHealth, SourceId, StateUpdate, SystemUpdate,
    WifiCredentials, WifiSecurity,
};

use super::{SourceSupervisor, forward_blocking_iterator};
use wifi::{Failure, Objects, Profile, ProfileKind, Settings};

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveConnection {
    kind: ConnectionKind,
    label: Option<String>,
    signal_percent: Option<u8>,
    interface: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NetworkCapabilities {
    wifi: bool,
    ethernet: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionKind {
    Ethernet,
    Wifi,
    Other,
}

const NETWORK_SIGNAL_QUEUE: usize = 32;
const NETWORK_RESTART_DELAY: Duration = Duration::from_secs(1);
const NETWORK_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const NETWORK_HISTORY_SAMPLES: usize = 60;
/// Access points report strength changes in bursts, above all during a scan.
const REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const SCAN_INTERVAL: Duration = Duration::from_secs(15);
/// NetworkManager skips a scan right after another without reporting it.
const SCAN_TIMEOUT: Duration = Duration::from_secs(8);
/// Covers NetworkManager's own sign-in and DHCP timeouts.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkCommand {
    SetScanning(bool),
    Join {
        id: String,
        credentials: WifiCredentials,
    },
    Connect(String),
    Disconnect(String),
    CancelWifi,
    Forget(String),
    SetAutoconnect {
        uuid: String,
        enabled: bool,
    },
}

#[derive(Clone)]
pub struct NetworkControlClient {
    worker: thread::Thread,
    sender: Sender<NetworkCommand>,
}

impl NetworkControlClient {
    pub fn send(&self, command: NetworkCommand) -> Result<()> {
        self.sender
            .send(command)
            .context("Network controller is unavailable")?;
        self.worker.unpark();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NetworkCounters {
    received_bytes: u64,
    transmitted_bytes: u64,
}

#[derive(Debug, Default)]
struct TrafficSampler {
    interface: Option<String>,
    previous: Option<(Instant, NetworkCounters)>,
    download_bytes_per_second: Option<u64>,
    upload_bytes_per_second: Option<u64>,
    download_history: VecDeque<u64>,
    upload_history: VecDeque<u64>,
}

impl TrafficSampler {
    fn update(&mut self, state: &mut NetworkState, sample: bool) {
        if self.interface != state.interface {
            self.reset(state.interface.clone());
        }
        if sample {
            self.sample();
        }
        state.download_bytes_per_second = self.download_bytes_per_second;
        state.upload_bytes_per_second = self.upload_bytes_per_second;
        state.download_history = self.download_history.iter().copied().collect();
        state.upload_history = self.upload_history.iter().copied().collect();
    }

    fn sample(&mut self) {
        let Some(interface) = self.interface.as_deref() else {
            return;
        };
        let Ok(counters) = read_network_counters(interface) else {
            self.download_bytes_per_second = None;
            self.upload_bytes_per_second = None;
            return;
        };
        self.record(Instant::now(), counters);
    }

    fn record(&mut self, now: Instant, counters: NetworkCounters) {
        if let Some((previous_at, previous)) = self.previous {
            let elapsed = now.duration_since(previous_at).as_secs_f64();
            if elapsed > 0.0 {
                let download = ((counters
                    .received_bytes
                    .saturating_sub(previous.received_bytes)
                    as f64)
                    / elapsed)
                    .round() as u64;
                let upload = ((counters
                    .transmitted_bytes
                    .saturating_sub(previous.transmitted_bytes)
                    as f64)
                    / elapsed)
                    .round() as u64;
                self.download_bytes_per_second = Some(download);
                self.upload_bytes_per_second = Some(upload);
                push_sample(&mut self.download_history, download);
                push_sample(&mut self.upload_history, upload);
            }
        }
        self.previous = Some((now, counters));
    }

    fn reset(&mut self, interface: Option<String>) {
        self.interface = interface;
        self.previous = None;
        self.download_bytes_per_second = None;
        self.upload_bytes_per_second = None;
        self.download_history.clear();
        self.upload_history.clear();
    }
}

fn push_sample(history: &mut VecDeque<u64>, sample: u64) {
    if history.len() == NETWORK_HISTORY_SAMPLES {
        history.pop_front();
    }
    history.push_back(sample);
}

fn read_network_counters(interface: &str) -> Result<NetworkCounters> {
    let statistics = Path::new("/sys/class/net")
        .join(interface)
        .join("statistics");
    Ok(NetworkCounters {
        received_bytes: read_counter(&statistics.join("rx_bytes"))?,
        transmitted_bytes: read_counter(&statistics.join("tx_bytes"))?,
    })
}

fn read_counter(path: &Path) -> Result<u64> {
    fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?
        .trim()
        .parse::<u64>()
        .with_context(|| format!("invalid counter in {}", path.display()))
}

fn map_connectivity_state(value: u32) -> ConnectivityState {
    match value {
        1 => ConnectivityState::Disconnected,
        2 | 3 => ConnectivityState::Connecting,
        4 => ConnectivityState::Connected,
        _ => ConnectivityState::Unknown,
    }
}

fn build_network_state(
    connectivity: u32,
    wifi_enabled: Option<bool>,
    capabilities: NetworkCapabilities,
    active: Option<&ActiveConnection>,
) -> NetworkState {
    let connectivity = map_connectivity_state(connectivity);

    let mut state = match active {
        Some(active) => match active.kind {
            ConnectionKind::Wifi => NetworkState {
                connectivity,
                icon_hint: Some(wifi_signal_icon(active.signal_percent).to_string()),
                label: active.label.clone(),
                wifi_available: capabilities.wifi,
                ethernet_available: capabilities.ethernet,
                wifi_enabled,
                ..NetworkState::default()
            },
            ConnectionKind::Ethernet => NetworkState {
                connectivity,
                icon_hint: Some("network-wired-symbolic".to_string()),
                label: active
                    .label
                    .clone()
                    .filter(|label| !label.trim().is_empty())
                    .or_else(|| Some("Ethernet".to_string())),
                wifi_available: capabilities.wifi,
                ethernet_available: capabilities.ethernet,
                wifi_enabled,
                ..NetworkState::default()
            },
            ConnectionKind::Other => NetworkState {
                connectivity,
                icon_hint: Some("network-idle-symbolic".to_string()),
                label: active.label.clone(),
                wifi_available: capabilities.wifi,
                ethernet_available: capabilities.ethernet,
                wifi_enabled,
                ..NetworkState::default()
            },
        },
        None => NetworkState {
            connectivity: connectivity.clone(),
            icon_hint: Some(
                match connectivity {
                    ConnectivityState::Unknown => "network-idle-symbolic",
                    ConnectivityState::Disconnected => "network-offline-symbolic",
                    ConnectivityState::Connecting => "network-transmit-receive-symbolic",
                    ConnectivityState::Connected => "network-idle-symbolic",
                }
                .to_string(),
            ),
            label: None,
            wifi_available: capabilities.wifi,
            ethernet_available: capabilities.ethernet,
            wifi_enabled,
            ..NetworkState::default()
        },
    };
    state.interface = active.and_then(|connection| connection.interface.clone());
    state
}

fn wifi_signal_icon(signal_percent: Option<u8>) -> &'static str {
    match signal_percent.unwrap_or_default() {
        80..=100 => "network-wireless-signal-excellent-symbolic",
        55..=79 => "network-wireless-signal-good-symbolic",
        30..=54 => "network-wireless-signal-ok-symbolic",
        1..=29 => "network-wireless-signal-weak-symbolic",
        _ => "network-wireless-signal-none-symbolic",
    }
}

fn network_state(objects: &Objects) -> NetworkState {
    let capabilities = capabilities_from_device_types(&objects.device_types);
    build_network_state(
        objects.connectivity,
        capabilities.wifi.then_some(objects.wireless_enabled),
        capabilities,
        primary_connection(objects).as_ref(),
    )
}

fn capabilities_from_device_types(device_types: &[u32]) -> NetworkCapabilities {
    NetworkCapabilities {
        ethernet: device_types.contains(&1),
        wifi: device_types.contains(&2),
    }
}

fn primary_connection(objects: &Objects) -> Option<ActiveConnection> {
    let active = objects
        .active
        .iter()
        .find(|active| active.path == objects.primary)?;
    let kind = map_connection_kind(&active.kind);
    let access_point = objects
        .access_points
        .iter()
        .find(|point| kind == ConnectionKind::Wifi && point.path == active.access_point);
    Some(ActiveConnection {
        kind,
        label: access_point
            .and_then(|point| decode_ssid(&point.ssid))
            .or_else(|| normalize_label(&active.id)),
        signal_percent: access_point.map(|point| point.strength),
        interface: active
            .devices
            .first()
            .and_then(|device| objects.interfaces.get(device))
            .cloned(),
    })
}

fn map_connection_kind(value: &str) -> ConnectionKind {
    match value {
        "802-3-ethernet" => ConnectionKind::Ethernet,
        "802-11-wireless" => ConnectionKind::Wifi,
        _ => ConnectionKind::Other,
    }
}

fn normalize_label(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn decode_ssid(bytes: &[u8]) -> Option<String> {
    let trimmed = bytes
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .collect::<Vec<_>>();
    let text = String::from_utf8(trimmed).ok()?;
    normalize_label(&text)
}

fn network_signal_stream(connection: &Connection) -> Result<MessageIterator> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(wifi::MANAGER)?
        .path_namespace(wifi::MANAGER_PATH)?
        .build();
    MessageIterator::for_match_rule(rule, connection, Some(NETWORK_SIGNAL_QUEUE))
        .context("failed to subscribe to NetworkManager signals")
}

pub fn spawn_network_source(
    sender: Sender<StateUpdate>,
    cancelled: Arc<AtomicBool>,
    retry: Duration,
) -> (NetworkControlClient, thread::JoinHandle<()>) {
    let (command_sender, commands) = mpsc::channel();
    let handle = SourceSupervisor::spawn_with_retry(
        cancelled.clone(),
        NETWORK_RESTART_DELAY,
        retry,
        move || {
            run_network_controller(&sender, &commands, &cancelled).inspect_err(|error| {
                let _ = sender.send(StateUpdate::Health {
                    source: SourceId::Network,
                    health: SourceHealth::Disconnected {
                        message: error.to_string(),
                    },
                });
            })
        },
    );
    let client = NetworkControlClient {
        sender: command_sender,
        worker: handle.thread().clone(),
    };
    (client, handle)
}

/// An activation this controller started and still has to report on.
#[derive(Debug)]
struct Activation {
    /// The network id, or the UUID of a VPN.
    key: String,
    /// `None` for a VPN.
    security: Option<WifiSecurity>,
    active: String,
    device: Option<String>,
    /// A profile created for this attempt. It stays in memory until the
    /// connection works, so a wrong password never leaves one behind.
    new_profile: Option<String>,
    device_reason: Option<u32>,
    /// Set once the activation is gone without a signal saying why.
    missing_since: Option<Instant>,
    deadline: Instant,
}

struct NetworkController<'a> {
    connection: Connection,
    sender: &'a Sender<StateUpdate>,
    cancelled: &'a AtomicBool,
    objects: Objects,
    profiles: HashMap<String, (u64, Option<Profile>)>,
    state: NetworkState,
    sampler: TrafficSampler,
    activations: Vec<Activation>,
    errors: BTreeMap<String, Failure>,
    error: Option<String>,
    attempts: u64,
    /// When to scan next, while the network page is open.
    next_scan: Option<Instant>,
    /// When the running scan started, and the device's `LastScan` before it.
    scan: Option<(Instant, i64)>,
}

fn run_network_controller(
    sender: &Sender<StateUpdate>,
    commands: &Receiver<NetworkCommand>,
    cancelled: &AtomicBool,
) -> Result<bool> {
    let connection =
        Connection::system().context("failed to connect to system D-Bus for NetworkManager")?;
    let signals = forward_blocking_iterator(network_signal_stream(&connection)?);
    let mut controller = NetworkController {
        connection,
        sender,
        cancelled,
        objects: Objects::default(),
        profiles: HashMap::new(),
        state: NetworkState::default(),
        sampler: TrafficSampler::default(),
        activations: Vec::new(),
        errors: BTreeMap::new(),
        error: None,
        attempts: 0,
        next_scan: None,
        scan: None,
    };
    controller.refresh()?;
    controller.publish(true);
    let mut next_sample = Instant::now() + NETWORK_SAMPLE_INTERVAL;
    let mut next_refresh = Instant::now();
    let mut changed = false;

    while !cancelled.load(Ordering::Relaxed) {
        let mut urgent = false;
        while let Ok(command) = commands.try_recv() {
            controller.handle_command(command);
            urgent = true;
        }
        loop {
            match signals.try_recv() {
                Ok(Some(message)) => {
                    let message = message.context("failed to receive NetworkManager signal")?;
                    urgent |= controller.note_signal(&message);
                    changed = true;
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    bail!("NetworkManager signal stream closed unexpectedly");
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        urgent |= controller.expire(now);
        if urgent || (changed && now >= next_refresh) {
            controller.refresh()?;
            controller.publish(false);
            changed = false;
            next_refresh = now + REFRESH_INTERVAL;
            // D-Bus calls can consume a wakeup, so look at the queues again.
            continue;
        }
        if now >= next_sample {
            controller.publish(true);
            next_sample = now + NETWORK_SAMPLE_INTERVAL;
        }
        let wake = if changed {
            next_refresh.min(next_sample)
        } else {
            next_sample
        };
        thread::park_timeout(wake.saturating_duration_since(Instant::now()));
    }
    for activation in std::mem::take(&mut controller.activations) {
        if activation.new_profile.is_some() {
            controller.abandon(activation);
        }
    }
    Ok(false)
}

impl NetworkController<'_> {
    fn call<B>(&self, path: &str, interface: &str, method: &str, body: &B) -> Result<Message>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.connection
            .call_method(Some(wifi::MANAGER), path, Some(interface), method, body)
            .map_err(|error| match error {
                // The error name only repeats the message in D-Bus terms.
                zbus::Error::MethodError(_, Some(detail), _) => anyhow!(detail),
                error => anyhow!(error),
            })
    }

    fn handle_command(&mut self, command: NetworkCommand) {
        self.error = None;
        let (key, result) = match command {
            NetworkCommand::SetScanning(enabled) => {
                self.next_scan = enabled.then(Instant::now);
                if !enabled {
                    self.scan = None;
                    // The page has shown these; a stale one would mislead later.
                    self.errors.clear();
                }
                return;
            }
            NetworkCommand::Join { id, credentials } => {
                let result = self.join(&id, &credentials);
                if result.is_err() {
                    self.attempts += 1;
                }
                (Some(id), result)
            }
            NetworkCommand::Connect(uuid) => {
                let key = self
                    .profile(&uuid)
                    .map(|profile| profile.network_id().unwrap_or(uuid.clone()))
                    .ok();
                (key, self.connect(&uuid))
            }
            NetworkCommand::Disconnect(uuid) => (None, self.disconnect(&uuid)),
            NetworkCommand::CancelWifi => {
                self.cancel_wifi();
                return;
            }
            NetworkCommand::Forget(uuid) => (None, self.forget(&uuid)),
            NetworkCommand::SetAutoconnect { uuid, enabled } => {
                (None, self.set_autoconnect(&uuid, enabled))
            }
        };
        if let Err(error) = result {
            let message = error.to_string();
            match key {
                Some(key) => {
                    self.errors.insert(
                        key,
                        Failure {
                            message,
                            needs_password: false,
                        },
                    );
                }
                None => self.error = Some(message),
            }
        }
    }

    fn profile(&self, uuid: &str) -> Result<&Profile> {
        self.profiles
            .values()
            .filter_map(|(_, profile)| profile.as_ref())
            .find(|profile| profile.uuid == uuid)
            .context("This network is no longer saved")
    }

    fn join(&mut self, id: &str, credentials: &WifiCredentials) -> Result<()> {
        let saved = self
            .state
            .networks
            .iter()
            .find(|network| network.id == id)
            .and_then(|network| network.saved.as_ref())
            .map(|saved| saved.uuid.clone());
        if let Some(uuid) = saved {
            let WifiCredentials::Password(password) = credentials else {
                bail!("This network is already saved");
            };
            let path = self.profile(&uuid)?.path.clone();
            self.update_profile(&path, |settings| {
                wifi::replace_password(settings, password.expose())
            })?;
            return self.connect(&uuid);
        }

        let point = self
            .objects
            .access_points
            .iter()
            .filter(|point| wifi::network_id(&point.ssid, point.security) == id)
            .max_by_key(|point| point.strength)
            .context("The network is out of range.")?
            .clone();
        let device = self.wifi_device()?;
        let settings = wifi::join_settings(&point, credentials)?;
        self.cancel_wifi();
        self.errors.remove(id);
        let (profile, active, _) = self
            .call(
                wifi::MANAGER_PATH,
                wifi::MANAGER,
                "AddAndActivateConnection2",
                &(
                    settings,
                    OwnedObjectPath::try_from(device.as_str())?,
                    OwnedObjectPath::try_from(point.path.as_str())?,
                    HashMap::from([("persist", Value::from("memory"))]),
                ),
            )?
            .body()
            .deserialize::<(
                OwnedObjectPath,
                OwnedObjectPath,
                HashMap<String, OwnedValue>,
            )>()?;
        self.activations.push(Activation {
            key: id.to_string(),
            security: Some(point.security),
            active: active.to_string(),
            device: Some(device),
            new_profile: Some(profile.to_string()),
            device_reason: None,
            missing_since: None,
            deadline: Instant::now() + ACTIVATION_TIMEOUT,
        });
        Ok(())
    }

    fn connect(&mut self, uuid: &str) -> Result<()> {
        let profile = self.profile(uuid)?.clone();
        let (key, security, device) = match &profile.kind {
            ProfileKind::Wifi { ssid, security, .. } => (
                wifi::network_id(ssid, *security),
                Some(*security),
                Some(self.wifi_device()?),
            ),
            ProfileKind::Vpn => (profile.uuid.clone(), None, None),
        };
        if security.is_some() {
            self.cancel_wifi();
        } else if self
            .activations
            .iter()
            .any(|activation| activation.key == key)
        {
            return Ok(());
        }
        self.errors.remove(&key);
        let active = self
            .call(
                wifi::MANAGER_PATH,
                wifi::MANAGER,
                "ActivateConnection",
                &(
                    OwnedObjectPath::try_from(profile.path.as_str())?,
                    OwnedObjectPath::try_from(device.as_deref().unwrap_or("/"))?,
                    OwnedObjectPath::try_from("/")?,
                ),
            )
            .inspect_err(|_| self.attempts += u64::from(security.is_some()))?
            .body()
            .deserialize::<OwnedObjectPath>()?;
        self.activations.push(Activation {
            key,
            security,
            active: active.to_string(),
            device,
            new_profile: None,
            device_reason: None,
            missing_since: None,
            deadline: Instant::now() + ACTIVATION_TIMEOUT,
        });
        Ok(())
    }

    fn wifi_device(&self) -> Result<String> {
        self.objects
            .wifi
            .as_ref()
            .map(|device| device.path.clone())
            .context("Wi-Fi is unavailable")
    }

    fn disconnect(&mut self, uuid: &str) -> Result<()> {
        let active = self
            .objects
            .active
            .iter()
            .find(|active| active.uuid == uuid)
            .context("This network is no longer connected")?
            .clone();
        // Disconnecting the radio itself keeps NetworkManager from hopping
        // straight to the next saved network, which is not what was asked for.
        match (self.profile(uuid)?.network_id(), active.devices.first()) {
            (Some(_), Some(device)) => self.call(device, wifi::DEVICE, "Disconnect", &())?,
            _ => self.deactivate(&active.path)?,
        };
        Ok(())
    }

    fn deactivate(&self, active: &str) -> Result<Message> {
        self.call(
            wifi::MANAGER_PATH,
            wifi::MANAGER,
            "DeactivateConnection",
            &(OwnedObjectPath::try_from(active)?,),
        )
    }

    fn cancel_wifi(&mut self) {
        let (wifi, other) = std::mem::take(&mut self.activations)
            .into_iter()
            .partition::<Vec<_>, _>(|activation| activation.security.is_some());
        self.activations = other;
        for activation in wifi {
            self.attempts += 1;
            self.abandon(activation);
        }
    }

    fn abandon(&self, activation: Activation) {
        // It may have ended by itself in the meantime, which is fine too.
        let _ = self.deactivate(&activation.active);
        if let Some(profile) = activation.new_profile {
            let _ = self.call(&profile, wifi::PROFILE, "Delete", &());
        }
    }

    fn forget(&mut self, uuid: &str) -> Result<()> {
        let profile = self.profile(uuid)?.clone();
        self.call(&profile.path, wifi::PROFILE, "Delete", &())?;
        if let Some(id) = profile.network_id() {
            self.errors.remove(&id);
        }
        Ok(())
    }

    fn set_autoconnect(&mut self, uuid: &str, enabled: bool) -> Result<()> {
        let path = self.profile(uuid)?.path.clone();
        self.update_profile(&path, |settings| {
            wifi::set_autoconnect(settings, enabled);
            Ok(())
        })
    }

    /// NetworkManager keeps the stored secrets when an update carries none.
    fn update_profile(
        &self,
        path: &str,
        change: impl FnOnce(&mut Settings) -> Result<()>,
    ) -> Result<()> {
        let mut settings = self.read_settings(path)?;
        change(&mut settings)?;
        self.call(
            path,
            wifi::PROFILE,
            "Update2",
            &(settings, 0u32, HashMap::<&str, Value>::new()),
        )?;
        Ok(())
    }

    fn read_settings(&self, path: &str) -> Result<Settings> {
        Ok(self
            .call(path, wifi::PROFILE, "GetSettings", &())?
            .body()
            .deserialize()?)
    }

    /// Returns whether an attempt ended, so the result shows without delay.
    fn note_signal(&mut self, message: &Message) -> bool {
        let header = message.header();
        if header
            .member()
            .is_none_or(|member| member != "StateChanged")
        {
            return false;
        }
        let (Some(path), Some(interface)) = (header.path(), header.interface()) else {
            return false;
        };
        if interface == wifi::DEVICE {
            let Ok((state, _, reason)) = message.body().deserialize::<(u32, u32, u32)>() else {
                return false;
            };
            // Replacing or disconnecting a connection never reaches FAILED.
            if state == 120 || (state == 110 && matches!(reason, 39 | 60)) {
                for activation in &mut self.activations {
                    if activation.device.as_deref() == Some(path.as_str()) {
                        activation.device_reason = Some(reason);
                    }
                }
            }
        } else if interface == wifi::ACTIVE {
            let Ok((state, reason)) = message.body().deserialize::<(u32, u32)>() else {
                return false;
            };
            if matches!(state, wifi::ACTIVE_ACTIVATED | wifi::ACTIVE_DEACTIVATED)
                && let Some(index) = self
                    .activations
                    .iter()
                    .position(|activation| activation.active == path.as_str())
            {
                let activation = self.activations.remove(index);
                self.finish(activation, state == wifi::ACTIVE_ACTIVATED, reason);
                return true;
            }
        }
        false
    }

    fn finish(&mut self, activation: Activation, connected: bool, reason: u32) {
        self.attempts += u64::from(activation.security.is_some());
        if connected {
            self.errors.remove(&activation.key);
            if let Some(profile) = activation.new_profile
                && let Err(error) = self.call(&profile, wifi::PROFILE, "Save", &())
            {
                self.error = Some(format!("Connected, but not saved: {error}"));
            }
            return;
        }
        if let Some(failure) = wifi::failure(activation.security, activation.device_reason, reason)
        {
            self.errors.insert(activation.key, failure);
        }
        if let Some(profile) = activation.new_profile {
            let _ = self.call(&profile, wifi::PROFILE, "Delete", &());
        }
    }

    /// Handle everything that is due by time instead of by signal.
    fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some((started, _)) = self.scan
            && now >= started + SCAN_TIMEOUT
        {
            self.scan = None;
            changed = true;
        }
        if self.next_scan.is_some_and(|at| now >= at) {
            self.next_scan = Some(now + SCAN_INTERVAL);
            if let Some(device) = self.objects.wifi.clone()
                && self.objects.wireless_enabled
                // NetworkManager refuses while it is connecting or scanned a
                // moment ago. Its current list is still good then.
                && self
                    .call(
                        &device.path,
                        wifi::WIRELESS,
                        "RequestScan",
                        &(HashMap::<&str, Value>::new(),),
                    )
                    .is_ok()
            {
                self.scan = Some((now, device.last_scan));
            }
            changed = true;
        }
        let (due, waiting) = std::mem::take(&mut self.activations)
            .into_iter()
            .partition::<Vec<_>, _>(|activation| {
                now >= activation.deadline
                    || activation
                        .missing_since
                        .is_some_and(|since| now >= since + Duration::from_secs(1))
            });
        self.activations = waiting;
        for activation in due {
            changed = true;
            let _ = self.deactivate(&activation.active);
            // NM_ACTIVE_CONNECTION_STATE_REASON_CONNECT_TIMEOUT or UNKNOWN
            let reason = if activation.missing_since.is_some() {
                0
            } else {
                6
            };
            self.finish(activation, false, reason);
        }
        changed
    }

    fn refresh(&mut self) -> Result<()> {
        let managed = ObjectManagerProxy::new(&self.connection, wifi::MANAGER, "/org/freedesktop")
            .and_then(|proxy| proxy.get_managed_objects().map_err(Into::into))
            .context("failed to read NetworkManager objects")?;
        self.objects = wifi::parse_objects(&managed);

        let current = self.objects.profiles.clone();
        self.profiles
            .retain(|path, _| current.iter().any(|(other, _)| other == path));
        for (path, version) in current {
            if self
                .profiles
                .get(&path)
                .is_some_and(|(known, _)| *known == version)
            {
                continue;
            }
            // A profile can disappear in between, or belong to another user.
            let profile = self
                .read_settings(&path)
                .ok()
                .and_then(|settings| wifi::parse_profile(&path, &settings));
            self.profiles.insert(path, (version, profile));
        }

        for activation in &mut self.activations {
            activation.missing_since = if self
                .objects
                .active
                .iter()
                .any(|active| active.path == activation.active)
            {
                None
            } else {
                activation.missing_since.or_else(|| Some(Instant::now()))
            };
        }
        if let (Some((_, before)), Some(device)) = (self.scan, &self.objects.wifi)
            && device.last_scan != before
        {
            self.scan = None;
        }

        let profiles = self
            .profiles
            .values()
            .filter_map(|(_, profile)| profile.clone())
            .collect::<Vec<_>>();
        let joining = self
            .activations
            .iter()
            .filter_map(|activation| activation.new_profile.clone())
            .collect::<HashSet<_>>();
        let connecting = self
            .activations
            .iter()
            .map(|activation| activation.key.clone())
            .collect::<HashSet<_>>();
        let mut state = network_state(&self.objects);
        if state.wifi_enabled == Some(true) {
            state.networks = wifi::wifi_networks(
                &self.objects,
                &profiles,
                &joining,
                &connecting,
                &self.errors,
            );
        }
        state.vpns = wifi::vpns(&self.objects, &profiles, &connecting, &self.errors);
        state.scanning = self.scan.is_some();
        state.wifi_attempts = self.attempts;
        state.error = self.error.clone();
        self.state = state;
        Ok(())
    }

    fn publish(&mut self, sample: bool) {
        self.sampler.update(&mut self.state, sample);
        if self
            .sender
            .send(StateUpdate::System(SystemUpdate::Network(
                self.state.clone(),
            )))
            .is_err()
        {
            self.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActiveConnection, ConnectionKind, NETWORK_HISTORY_SAMPLES, NetworkCapabilities,
        NetworkCounters, TrafficSampler, build_network_state, capabilities_from_device_types,
        map_connectivity_state, push_sample,
    };
    use crate::{ConnectivityState, NetworkState};
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    #[test]
    fn networkmanager_connectivity_values_map_to_bar_states() {
        assert_eq!(map_connectivity_state(0), ConnectivityState::Unknown);
        assert_eq!(map_connectivity_state(1), ConnectivityState::Disconnected);
        assert_eq!(map_connectivity_state(2), ConnectivityState::Connecting);
        assert_eq!(map_connectivity_state(3), ConnectivityState::Connecting);
        assert_eq!(map_connectivity_state(4), ConnectivityState::Connected);
        assert_eq!(map_connectivity_state(99), ConnectivityState::Unknown);
    }

    #[test]
    fn wifi_connections_preserve_ssid_and_signal_bucket() {
        let state = build_network_state(
            4,
            Some(true),
            NetworkCapabilities {
                wifi: true,
                ethernet: true,
            },
            Some(&ActiveConnection {
                kind: ConnectionKind::Wifi,
                label: Some("Cafe | Wi-Fi".to_string()),
                signal_percent: Some(78),
                interface: Some("wlan0".to_string()),
            }),
        );

        assert_eq!(
            state,
            NetworkState {
                connectivity: ConnectivityState::Connected,
                icon_hint: Some("network-wireless-signal-good-symbolic".to_string()),
                label: Some("Cafe | Wi-Fi".to_string()),
                wifi_available: true,
                ethernet_available: true,
                wifi_enabled: Some(true),
                interface: Some("wlan0".to_string()),
                ..NetworkState::default()
            }
        );
    }

    #[test]
    fn wifi_radio_state_is_preserved_without_an_active_connection() {
        let state = build_network_state(
            1,
            Some(false),
            NetworkCapabilities {
                wifi: true,
                ethernet: false,
            },
            None,
        );

        assert_eq!(state.wifi_enabled, Some(false));
        assert_eq!(state.connectivity, ConnectivityState::Disconnected);
        assert_eq!(state.interface, None);
    }

    #[test]
    fn device_types_distinguish_desktop_and_laptop_network_hardware() {
        assert_eq!(
            capabilities_from_device_types(&[1, 32]),
            NetworkCapabilities {
                wifi: false,
                ethernet: true,
            }
        );
        assert_eq!(
            capabilities_from_device_types(&[1, 2]),
            NetworkCapabilities {
                wifi: true,
                ethernet: true,
            }
        );
        assert_eq!(
            capabilities_from_device_types(&[]),
            NetworkCapabilities::default()
        );
    }

    #[test]
    fn network_history_keeps_only_the_latest_minute() {
        let mut history = VecDeque::new();
        for sample in 0..(NETWORK_HISTORY_SAMPLES as u64 + 3) {
            push_sample(&mut history, sample);
        }

        assert_eq!(history.len(), NETWORK_HISTORY_SAMPLES);
        assert_eq!(history.front(), Some(&3));
        assert_eq!(history.back(), Some(&(NETWORK_HISTORY_SAMPLES as u64 + 2)));
    }

    #[test]
    fn traffic_sampler_calculates_rates_from_counter_deltas() {
        let start = Instant::now();
        let mut sampler = TrafficSampler::default();
        sampler.reset(Some("eth0".to_string()));
        sampler.record(
            start,
            NetworkCounters {
                received_bytes: 1_000,
                transmitted_bytes: 2_000,
            },
        );
        sampler.record(
            start + Duration::from_secs(2),
            NetworkCounters {
                received_bytes: 5_096,
                transmitted_bytes: 4_048,
            },
        );

        assert_eq!(sampler.download_bytes_per_second, Some(2_048));
        assert_eq!(sampler.upload_bytes_per_second, Some(1_024));
        assert_eq!(sampler.download_history.back(), Some(&2_048));
        assert_eq!(sampler.upload_history.back(), Some(&1_024));
    }
}
