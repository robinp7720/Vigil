//! NetworkManager's objects as the rows quick settings shows, and the settings
//! sent back to join a network. Nothing in here talks to D-Bus.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Result, bail};
use zbus::{
    fdo::ManagedObjects,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    EapMethod, EnterpriseCredentials, NetworkOperation, SavedNetworkState, ServerCheck, VpnState,
    WifiCredentials, WifiNetworkState, WifiSecurity,
};

pub(super) const MANAGER: &str = "org.freedesktop.NetworkManager";
pub(super) const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
pub(super) const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
pub(super) const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub(super) const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub(super) const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub(super) const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";

pub(super) const ACTIVE_ACTIVATING: u32 = 1;
pub(super) const ACTIVE_ACTIVATED: u32 = 2;
pub(super) const ACTIVE_DEACTIVATING: u32 = 3;
pub(super) const ACTIVE_DEACTIVATED: u32 = 4;

const WIFI_TYPE: &str = "802-11-wireless";
const SECURITY: &str = "802-11-wireless-security";
const INFRASTRUCTURE: u32 = 2;

// NM80211ApSecurityFlags
const KEY_PSK: u32 = 0x100;
const KEY_8021X: u32 = 0x200;
const KEY_SAE: u32 = 0x400;
const KEY_OWE: u32 = 0x800;
const KEY_SUITE_B_192: u32 = 0x2000;
const AP_PRIVACY: u32 = 0x1;

pub(super) type Settings = HashMap<String, HashMap<String, OwnedValue>>;
type Properties = HashMap<String, OwnedValue>;

pub(super) fn property<T: TryFrom<OwnedValue>>(properties: &Properties, key: &str) -> Option<T> {
    T::try_from(properties.get(key)?.clone()).ok()
}

fn path_property(properties: &Properties, key: &str) -> String {
    property::<OwnedObjectPath>(properties, key)
        .map(|path| path.to_string())
        .unwrap_or_default()
}

fn paths_property(properties: &Properties, key: &str) -> Vec<String> {
    property::<Vec<OwnedObjectPath>>(properties, key)
        .unwrap_or_default()
        .into_iter()
        .map(|path| path.to_string())
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Objects {
    pub connectivity: u32,
    pub wireless_enabled: bool,
    pub primary: String,
    pub device_types: Vec<u32>,
    pub interfaces: HashMap<String, String>,
    pub wifi: Option<WifiDevice>,
    pub access_points: Vec<AccessPoint>,
    pub active: Vec<Active>,
    /// Saved profiles and their version, which changes whenever they do.
    pub profiles: Vec<(String, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct WifiDevice {
    pub path: String,
    pub last_scan: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AccessPoint {
    pub path: String,
    pub ssid: Vec<u8>,
    pub security: WifiSecurity,
    pub key_management: &'static str,
    pub strength: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Active {
    pub path: String,
    pub uuid: String,
    pub id: String,
    pub kind: String,
    pub state: u32,
    pub devices: Vec<String>,
    pub access_point: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Profile {
    pub path: String,
    pub uuid: String,
    pub name: String,
    pub autoconnect: bool,
    pub last_used: u64,
    pub kind: ProfileKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProfileKind {
    Wifi {
        ssid: Vec<u8>,
        security: WifiSecurity,
        /// A password alone can repair this profile, unlike a certificate login.
        password_editable: bool,
    },
    Vpn,
}

impl Profile {
    pub fn network_id(&self) -> Option<String> {
        match &self.kind {
            ProfileKind::Wifi { ssid, security, .. } => Some(network_id(ssid, *security)),
            ProfileKind::Vpn => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Failure {
    pub message: String,
    pub needs_password: bool,
}

pub(super) fn network_id(ssid: &[u8], security: WifiSecurity) -> String {
    use std::fmt::Write;
    let mut id = String::with_capacity(ssid.len() * 2 + 12);
    for byte in ssid {
        let _ = write!(id, "{byte:02x}");
    }
    let _ = write!(id, ":{security:?}");
    id
}

/// Hidden networks announce an empty or zeroed name.
fn visible_ssid(ssid: &[u8]) -> bool {
    ssid.iter().any(|byte| *byte != 0)
}

pub(super) fn security_from_flags(flags: u32, wpa: u32, rsn: u32) -> (WifiSecurity, &'static str) {
    let keys = wpa | rsn;
    if keys & KEY_8021X != 0 {
        (WifiSecurity::Enterprise, "wpa-eap")
    } else if keys & KEY_SUITE_B_192 != 0 {
        (WifiSecurity::Enterprise, "wpa-eap-suite-b-192")
    } else if keys & KEY_PSK != 0 {
        // NetworkManager also tries WPA3 for this value when the radio offers it.
        (WifiSecurity::Personal, "wpa-psk")
    } else if keys & KEY_SAE != 0 {
        (WifiSecurity::Personal, "sae")
    } else if keys & KEY_OWE != 0 {
        (WifiSecurity::Enhanced, "owe")
    } else if flags & AP_PRIVACY != 0 {
        (WifiSecurity::Legacy, "none")
    } else {
        (WifiSecurity::Open, "")
    }
}

pub(super) fn signal_level(percent: u8) -> u8 {
    match percent {
        80.. => 4,
        55..=79 => 3,
        30..=54 => 2,
        1..=29 => 1,
        0 => 0,
    }
}

pub(super) fn parse_objects(managed: &ManagedObjects) -> Objects {
    let mut objects = Objects::default();
    let mut radios = Vec::new();
    for (path, interfaces) in managed {
        let path = path.to_string();
        if let Some(manager) = interfaces.get(MANAGER) {
            objects.connectivity = property(manager, "Connectivity").unwrap_or_default();
            objects.wireless_enabled = property(manager, "WirelessEnabled").unwrap_or_default();
            objects.primary = path_property(manager, "PrimaryConnection");
        }
        if let Some(device) = interfaces.get(DEVICE) {
            objects
                .device_types
                .extend(property::<u32>(device, "DeviceType"));
            if let Some(name) = property(device, "Interface") {
                objects.interfaces.insert(path.clone(), name);
            }
            if let Some(wireless) = interfaces.get(WIRELESS) {
                radios.push((
                    path_property(device, "ActiveConnection").len() <= 1,
                    path.clone(),
                    property(wireless, "LastScan").unwrap_or_default(),
                    paths_property(wireless, "AccessPoints"),
                ));
            }
        }
        if let Some(active) = interfaces.get(ACTIVE) {
            objects.active.push(Active {
                uuid: property(active, "Uuid").unwrap_or_default(),
                id: property(active, "Id").unwrap_or_default(),
                kind: property(active, "Type").unwrap_or_default(),
                state: property(active, "State").unwrap_or_default(),
                devices: paths_property(active, "Devices"),
                access_point: path_property(active, "SpecificObject"),
                path: path.clone(),
            });
        }
        if let Some(profile) = interfaces.get(PROFILE) {
            objects
                .profiles
                .push((path, property(profile, "VersionId").unwrap_or_default()));
        }
    }
    // With several radios, manage the one in use, then the first one.
    radios.sort();
    if let Some((_, path, last_scan, access_points)) = radios.into_iter().next() {
        objects.access_points = access_points
            .into_iter()
            .filter_map(|path| {
                let key = OwnedObjectPath::try_from(path.as_str()).ok()?;
                let point = managed.get(&key)?.get(ACCESS_POINT)?;
                access_point(path, point)
            })
            .collect();
        objects.wifi = Some(WifiDevice { path, last_scan });
    }
    objects
}

fn access_point(path: String, point: &Properties) -> Option<AccessPoint> {
    let ssid: Vec<u8> = property(point, "Ssid")?;
    if property::<u32>(point, "Mode")? != INFRASTRUCTURE || !visible_ssid(&ssid) {
        return None;
    }
    let (security, key_management) = security_from_flags(
        property(point, "Flags")?,
        property(point, "WpaFlags")?,
        property(point, "RsnFlags")?,
    );
    Some(AccessPoint {
        path,
        ssid,
        security,
        key_management,
        strength: property(point, "Strength")?,
    })
}

pub(super) fn parse_profile(path: &str, settings: &Settings) -> Option<Profile> {
    let connection = settings.get("connection")?;
    let kind = match property::<String>(connection, "type")?.as_str() {
        WIFI_TYPE => {
            let wireless = settings.get(WIFI_TYPE)?;
            if property::<String>(wireless, "mode").is_some_and(|mode| mode != "infrastructure") {
                return None;
            }
            let (security, password_editable) = profile_security(settings);
            ProfileKind::Wifi {
                ssid: property(wireless, "ssid")?,
                security,
                password_editable,
            }
        }
        "wireguard" | "vpn" => ProfileKind::Vpn,
        _ => return None,
    };
    Some(Profile {
        path: path.to_string(),
        uuid: property(connection, "uuid")?,
        name: property(connection, "id").unwrap_or_default(),
        autoconnect: property(connection, "autoconnect").unwrap_or(true),
        last_used: property(connection, "timestamp").unwrap_or_default(),
        kind,
    })
}

fn profile_security(settings: &Settings) -> (WifiSecurity, bool) {
    let Some(security) = settings.get(SECURITY) else {
        return (WifiSecurity::Open, false);
    };
    match property::<String>(security, "key-mgmt")
        .unwrap_or_default()
        .as_str()
    {
        "wpa-psk" | "sae" => (WifiSecurity::Personal, true),
        "wpa-eap" | "wpa-eap-suite-b-192" => {
            let methods = settings
                .get("802-1x")
                .and_then(|login| property::<Vec<String>>(login, "eap"))
                .unwrap_or_default();
            let editable = methods
                .iter()
                .any(|method| matches!(method.as_str(), "peap" | "ttls" | "pwd" | "leap" | "fast"));
            (WifiSecurity::Enterprise, editable)
        }
        "owe" => (WifiSecurity::Enhanced, false),
        _ => (WifiSecurity::Legacy, false),
    }
}

/// Merge access points and saved profiles into one row per network.
/// `joining` holds profiles created for an attempt that has not succeeded yet.
pub(super) fn wifi_networks(
    objects: &Objects,
    profiles: &[Profile],
    joining: &HashSet<String>,
    connecting: &HashSet<String>,
    errors: &BTreeMap<String, Failure>,
) -> Vec<WifiNetworkState> {
    let mut networks = BTreeMap::<String, WifiNetworkState>::new();
    for point in &objects.access_points {
        let level = signal_level(point.strength);
        let id = network_id(&point.ssid, point.security);
        let network = networks.entry(id.clone()).or_insert(WifiNetworkState {
            id,
            ssid: String::from_utf8_lossy(&point.ssid).into_owned(),
            security: point.security,
            ..WifiNetworkState::default()
        });
        network.signal = network.signal.max(Some(level));
    }

    let state_of = |profile: &Profile| {
        objects
            .active
            .iter()
            .find(|active| active.uuid == profile.uuid)
            .map(|active| active.state)
    };
    // A network can have several profiles. Show the one in use, then the latest.
    let mut ordered = profiles.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|profile| (state_of(profile).is_some(), profile.last_used));
    for profile in ordered {
        let ProfileKind::Wifi {
            ssid,
            security,
            password_editable,
        } = &profile.kind
        else {
            continue;
        };
        let id = network_id(ssid, *security);
        let network = networks.entry(id.clone()).or_insert(WifiNetworkState {
            id,
            ssid: String::from_utf8_lossy(ssid).into_owned(),
            security: *security,
            ..WifiNetworkState::default()
        });
        let state = state_of(profile);
        network.connected = state == Some(ACTIVE_ACTIVATED);
        network.operation = operation(state);
        if !joining.contains(&profile.path) {
            network.saved = Some(SavedNetworkState {
                uuid: profile.uuid.clone(),
                autoconnect: profile.autoconnect,
                password_editable: *password_editable,
            });
        }
    }

    let mut networks = networks.into_values().collect::<Vec<_>>();
    for network in &mut networks {
        if connecting.contains(&network.id) {
            network.operation = Some(NetworkOperation::Connecting);
        }
        if let Some(failure) = errors.get(&network.id) {
            network.error = Some(failure.message.clone());
            network.needs_password = failure.needs_password;
        }
    }
    networks.sort_by(|left, right| {
        right
            .signal
            .cmp(&left.signal)
            .then_with(|| left.ssid.to_lowercase().cmp(&right.ssid.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });
    networks
}

pub(super) fn vpns(
    objects: &Objects,
    profiles: &[Profile],
    connecting: &HashSet<String>,
    errors: &BTreeMap<String, Failure>,
) -> Vec<VpnState> {
    let mut vpns = profiles
        .iter()
        .filter(|profile| profile.kind == ProfileKind::Vpn)
        .map(|profile| {
            let state = objects
                .active
                .iter()
                .find(|active| active.uuid == profile.uuid)
                .map(|active| active.state);
            VpnState {
                uuid: profile.uuid.clone(),
                name: profile.name.clone(),
                connected: state == Some(ACTIVE_ACTIVATED),
                operation: if connecting.contains(&profile.uuid) {
                    Some(NetworkOperation::Connecting)
                } else {
                    operation(state)
                },
                error: errors
                    .get(&profile.uuid)
                    .map(|failure| failure.message.clone()),
            }
        })
        .collect::<Vec<_>>();
    vpns.sort_by_key(|vpn| vpn.name.to_lowercase());
    vpns
}

fn operation(state: Option<u32>) -> Option<NetworkOperation> {
    match state? {
        ACTIVE_ACTIVATING => Some(NetworkOperation::Connecting),
        ACTIVE_DEACTIVATING => Some(NetworkOperation::Disconnecting),
        _ => None,
    }
}

fn owned<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
    value
        .into()
        .try_to_owned()
        .expect("settings never contain file descriptors")
}

/// NetworkManager takes certificate paths as a zero-terminated `file://` blob.
fn certificate(path: &Path) -> OwnedValue {
    let mut blob = b"file://".to_vec();
    blob.extend_from_slice(path.as_os_str().as_bytes());
    blob.push(0);
    owned(blob)
}

pub(super) fn join_settings(
    point: &AccessPoint,
    credentials: &WifiCredentials,
) -> Result<Settings> {
    let name = String::from_utf8_lossy(&point.ssid).into_owned();
    let mut settings = Settings::from([
        (
            "connection".into(),
            HashMap::from([
                ("id".into(), owned(name)),
                ("type".into(), owned(WIFI_TYPE)),
            ]),
        ),
        (
            WIFI_TYPE.into(),
            HashMap::from([
                ("ssid".into(), owned(point.ssid.clone())),
                ("mode".into(), owned("infrastructure")),
            ]),
        ),
    ]);
    let mut security = HashMap::from([("key-mgmt".to_string(), owned(point.key_management))]);
    match (point.security, credentials) {
        (WifiSecurity::Open, WifiCredentials::None) => return Ok(settings),
        (WifiSecurity::Enhanced, WifiCredentials::None) => {}
        (WifiSecurity::Personal, WifiCredentials::Password(password)) => {
            security.insert("psk".into(), owned(password.expose()));
        }
        (WifiSecurity::Enterprise, WifiCredentials::Enterprise(login)) => {
            settings.insert("802-1x".into(), login_settings(login));
        }
        (WifiSecurity::Legacy, _) => bail!("WEP networks need the network editor"),
        _ => bail!("These sign-in details do not fit the network"),
    }
    settings.insert(SECURITY.into(), security);
    Ok(settings)
}

fn login_settings(login: &EnterpriseCredentials) -> HashMap<String, OwnedValue> {
    let mut settings = HashMap::from([
        ("identity".to_string(), owned(login.identity.as_str())),
        ("password".to_string(), owned(login.password.expose())),
    ]);
    let (method, tunnel) = match &login.method {
        EapMethod::Peap(tunnel) => {
            settings.insert("phase2-auth".into(), owned("mschapv2"));
            ("peap", Some(tunnel))
        }
        EapMethod::Ttls { tunnel, pap } => {
            let inner = if *pap { "pap" } else { "mschapv2" };
            settings.insert("phase2-auth".into(), owned(inner));
            ("ttls", Some(tunnel))
        }
        EapMethod::Pwd => ("pwd", None),
    };
    settings.insert("eap".into(), owned(vec![method]));
    let Some(tunnel) = tunnel else {
        return settings;
    };
    if let Some(identity) = &tunnel.anonymous_identity {
        settings.insert("anonymous-identity".into(), owned(identity.as_str()));
    }
    let domain = match &tunnel.server {
        ServerCheck::SystemAuthorities { domain } => {
            settings.insert("system-ca-certs".into(), owned(true));
            Some(domain)
        }
        ServerCheck::Certificate { path, domain } => {
            settings.insert("ca-cert".into(), certificate(path));
            domain.as_ref()
        }
        ServerCheck::Unverified => None,
    };
    if let Some(domain) = domain {
        settings.insert("domain-suffix-match".into(), owned(domain.as_str()));
    }
    settings
}

/// Replace only the password, keeping certificate checks and addresses intact.
/// Clearing the flags stores it in the profile instead of a missing agent.
pub(super) fn replace_password(settings: &mut Settings, password: &str) -> Result<()> {
    let (section, key, flags) = match profile_security(settings) {
        (WifiSecurity::Personal, true) => (SECURITY, "psk", "psk-flags"),
        (WifiSecurity::Enterprise, true) => ("802-1x", "password", "password-flags"),
        _ => bail!("This network needs the network editor"),
    };
    let section = settings.entry(section.into()).or_default();
    section.insert(key.into(), owned(password));
    section.insert(flags.into(), owned(0u32));
    Ok(())
}

pub(super) fn set_autoconnect(settings: &mut Settings, enabled: bool) {
    settings
        .entry("connection".into())
        .or_default()
        .insert("autoconnect".into(), owned(enabled));
}

/// Explain why an activation ended. `device` is an NMDeviceStateReason, which
/// says more than the NMActiveConnectionStateReason in `active`. `None` means
/// the user or another connection replaced it, which is not an error.
pub(super) fn failure(
    security: Option<WifiSecurity>,
    device: Option<u32>,
    active: u32,
) -> Option<Failure> {
    let no_secrets = device == Some(7) || active == 9;
    let message = match (device, active) {
        (Some(39 | 60), _) | (None, 2) => return None,
        _ if no_secrets => match security {
            None => "This VPN needs sign-in details. Add them in the network editor.",
            Some(WifiSecurity::Enterprise) => {
                "Sign-in was refused. Check the details and the server settings."
            }
            _ => "The password was not accepted.",
        },
        (Some(8..=11), _) | (None, 10) => match security {
            Some(WifiSecurity::Enterprise) => {
                "The network did not accept the sign-in. Check the server settings."
            }
            _ => "The network closed the connection. Move closer and try again.",
        },
        (Some(5 | 6 | 15..=17), _) | (None, 5) => {
            "Connected, but the network did not assign an address."
        }
        (Some(53), _) => "The network is out of range.",
        (None, 6) => "The connection timed out.",
        _ => "Could not connect.",
    };
    Some(Failure {
        message: message.to_string(),
        needs_password: no_secrets && security.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EapTunnel, Secret};

    fn point(ssid: &str, security: WifiSecurity, strength: u8) -> AccessPoint {
        AccessPoint {
            path: format!("/ap/{ssid}/{strength}"),
            ssid: ssid.as_bytes().to_vec(),
            security,
            key_management: "wpa-psk",
            strength,
        }
    }

    fn profile(ssid: &str, uuid: &str, last_used: u64) -> Profile {
        Profile {
            path: format!("/settings/{uuid}"),
            uuid: uuid.into(),
            name: ssid.into(),
            autoconnect: true,
            last_used,
            kind: ProfileKind::Wifi {
                ssid: ssid.as_bytes().to_vec(),
                security: WifiSecurity::Personal,
                password_editable: true,
            },
        }
    }

    fn rows(objects: &Objects, profiles: &[Profile]) -> Vec<WifiNetworkState> {
        wifi_networks(
            objects,
            profiles,
            &HashSet::new(),
            &HashSet::new(),
            &BTreeMap::new(),
        )
    }

    fn text(settings: &Settings, section: &str, key: &str) -> Option<String> {
        property(settings.get(section)?, key)
    }

    fn login(method: EapMethod) -> WifiCredentials {
        WifiCredentials::Enterprise(EnterpriseCredentials {
            method,
            identity: "student@example.org".into(),
            password: Secret::new("hunter22"),
        })
    }

    #[test]
    fn access_point_flags_select_the_sign_in_kind() {
        for (flags, expected) in [
            ((0, 0, 0), (WifiSecurity::Open, "")),
            ((1, 0, 0), (WifiSecurity::Legacy, "none")),
            ((1, 0, 0x188), (WifiSecurity::Personal, "wpa-psk")),
            ((1, 0, 0x588), (WifiSecurity::Personal, "wpa-psk")),
            ((1, 0, 0x488), (WifiSecurity::Personal, "sae")),
            ((1, 0, 0x888), (WifiSecurity::Enhanced, "owe")),
            ((1, 0, 0x288), (WifiSecurity::Enterprise, "wpa-eap")),
            (
                (1, 0, 0x2088),
                (WifiSecurity::Enterprise, "wpa-eap-suite-b-192"),
            ),
        ] {
            assert_eq!(security_from_flags(flags.0, flags.1, flags.2), expected);
        }
    }

    #[test]
    fn access_points_collapse_into_networks_without_mixing_security() {
        let objects = Objects {
            access_points: vec![
                point("Home", WifiSecurity::Personal, 20),
                point("Home", WifiSecurity::Personal, 85),
                point("Home", WifiSecurity::Open, 90),
                point("Cafe", WifiSecurity::Open, 60),
            ],
            ..Objects::default()
        };
        let networks = rows(&objects, &[profile("Home", "a", 1)]);

        assert_eq!(networks.len(), 3);
        // An open network must not inherit the saved state of a secured
        // network that happens to share its name.
        let open = &networks[networks
            .iter()
            .position(|network| network.ssid == "Home" && network.security == WifiSecurity::Open)
            .unwrap()];
        assert_eq!(open.saved, None);
        let home = networks
            .iter()
            .find(|network| network.saved.is_some())
            .unwrap();
        assert_eq!(home.security, WifiSecurity::Personal);
        assert_eq!(home.signal, Some(4));
        assert_eq!(networks.last().unwrap().ssid, "Cafe");
    }

    #[test]
    fn rows_prefer_the_active_profile_and_keep_out_of_range_networks() {
        let objects = Objects {
            active: vec![Active {
                uuid: "old".into(),
                state: ACTIVE_ACTIVATED,
                ..Active::default()
            }],
            ..Objects::default()
        };
        let networks = rows(
            &objects,
            &[profile("Home", "old", 1), profile("Home", "new", 9)],
        );
        assert_eq!(networks.len(), 1);
        assert!(networks[0].connected);
        assert_eq!(networks[0].signal, None);
        assert_eq!(networks[0].saved.as_ref().unwrap().uuid, "old");

        let idle = rows(
            &Objects::default(),
            &[profile("Home", "old", 1), profile("Home", "new", 9)],
        );
        assert_eq!(idle[0].saved.as_ref().unwrap().uuid, "new");
    }

    #[test]
    fn a_network_is_not_saved_until_its_first_connection_succeeds() {
        let objects = Objects {
            access_points: vec![point("Home", WifiSecurity::Personal, 70)],
            ..Objects::default()
        };
        let joined = profile("Home", "a", 1);
        let id = joined.network_id().unwrap();
        let networks = wifi_networks(
            &objects,
            std::slice::from_ref(&joined),
            &HashSet::from([joined.path.clone()]),
            &HashSet::from([id.clone()]),
            &BTreeMap::from([(
                id,
                Failure {
                    message: "Rejected".into(),
                    needs_password: true,
                },
            )]),
        );
        assert_eq!(networks[0].saved, None);
        assert_eq!(networks[0].operation, Some(NetworkOperation::Connecting));
        assert_eq!(networks[0].error.as_deref(), Some("Rejected"));
    }

    #[test]
    fn personal_and_open_networks_produce_minimal_settings() {
        let home = point("Home", WifiSecurity::Personal, 70);
        let settings =
            join_settings(&home, &WifiCredentials::Password(Secret::new("hunter22"))).unwrap();
        assert_eq!(
            text(&settings, SECURITY, "key-mgmt").as_deref(),
            Some("wpa-psk")
        );
        assert_eq!(
            text(&settings, SECURITY, "psk").as_deref(),
            Some("hunter22")
        );
        assert!(join_settings(&home, &WifiCredentials::None).is_err());

        let open = point("Cafe", WifiSecurity::Open, 70);
        let settings = join_settings(&open, &WifiCredentials::None).unwrap();
        assert!(!settings.contains_key(SECURITY));
        let legacy = point("Old", WifiSecurity::Legacy, 70);
        assert!(join_settings(&legacy, &WifiCredentials::None).is_err());
    }

    #[test]
    fn enterprise_settings_check_the_server_as_requested() {
        let point = AccessPoint {
            key_management: "wpa-eap",
            ..point("eduroam", WifiSecurity::Enterprise, 70)
        };
        let settings = join_settings(
            &point,
            &login(EapMethod::Peap(EapTunnel {
                anonymous_identity: Some("anonymous@example.org".into()),
                server: ServerCheck::SystemAuthorities {
                    domain: "radius.example.org".into(),
                },
            })),
        )
        .unwrap();
        let peap = &settings["802-1x"];
        assert_eq!(property::<Vec<String>>(peap, "eap").unwrap(), ["peap"]);
        assert_eq!(property::<bool>(peap, "system-ca-certs"), Some(true));
        assert_eq!(
            property::<String>(peap, "domain-suffix-match").as_deref(),
            Some("radius.example.org")
        );
        assert_eq!(
            property::<String>(peap, "phase2-auth").as_deref(),
            Some("mschapv2")
        );

        let settings = join_settings(
            &point,
            &login(EapMethod::Ttls {
                pap: true,
                tunnel: EapTunnel {
                    anonymous_identity: None,
                    server: ServerCheck::Certificate {
                        path: "/etc/ssl/uni.pem".into(),
                        domain: None,
                    },
                },
            }),
        )
        .unwrap();
        let ttls = &settings["802-1x"];
        assert_eq!(
            property::<Vec<u8>>(ttls, "ca-cert").unwrap(),
            b"file:///etc/ssl/uni.pem\0"
        );
        assert_eq!(
            property::<String>(ttls, "phase2-auth").as_deref(),
            Some("pap")
        );
        assert!(!ttls.contains_key("system-ca-certs"));

        let settings = join_settings(&point, &login(EapMethod::Pwd)).unwrap();
        assert_eq!(settings["802-1x"].len(), 3);
    }

    #[test]
    fn replacing_a_password_keeps_the_rest_of_a_login() {
        let mut settings = join_settings(
            &AccessPoint {
                key_management: "wpa-eap",
                ..point("eduroam", WifiSecurity::Enterprise, 70)
            },
            &login(EapMethod::Peap(EapTunnel {
                anonymous_identity: None,
                server: ServerCheck::SystemAuthorities {
                    domain: "radius.example.org".into(),
                },
            })),
        )
        .unwrap();
        replace_password(&mut settings, "changed").unwrap();
        assert_eq!(
            text(&settings, "802-1x", "password").as_deref(),
            Some("changed")
        );
        assert_eq!(
            text(&settings, "802-1x", "domain-suffix-match").as_deref(),
            Some("radius.example.org")
        );

        let mut tls = settings.clone();
        tls.get_mut("802-1x")
            .unwrap()
            .insert("eap".into(), owned(vec!["tls"]));
        assert!(replace_password(&mut tls, "changed").is_err());
        assert!(replace_password(&mut Settings::new(), "changed").is_err());
    }

    #[test]
    fn profiles_cover_wifi_and_vpn_but_not_hotspots() {
        let mut settings = join_settings(
            &point("Home", WifiSecurity::Personal, 70),
            &WifiCredentials::Password(Secret::new("hunter22")),
        )
        .unwrap();
        settings
            .get_mut("connection")
            .unwrap()
            .insert("uuid".into(), owned("a"));
        set_autoconnect(&mut settings, false);
        let profile = parse_profile("/settings/1", &settings).unwrap();
        assert!(!profile.autoconnect);
        assert_eq!(
            profile.network_id().unwrap(),
            network_id(b"Home", WifiSecurity::Personal)
        );

        settings
            .get_mut(WIFI_TYPE)
            .unwrap()
            .insert("mode".into(), owned("ap"));
        assert_eq!(parse_profile("/settings/1", &settings), None);
        settings
            .get_mut("connection")
            .unwrap()
            .insert("type".into(), owned("wireguard"));
        assert_eq!(
            parse_profile("/settings/1", &settings).unwrap().kind,
            ProfileKind::Vpn
        );
    }

    #[test]
    fn failures_ask_for_a_password_only_when_it_was_rejected() {
        let wrong = failure(Some(WifiSecurity::Personal), Some(7), 9).unwrap();
        assert!(wrong.needs_password);
        let dhcp = failure(Some(WifiSecurity::Personal), Some(17), 5).unwrap();
        assert!(!dhcp.needs_password);
        assert!(dhcp.message.contains("address"));
        assert!(!failure(None, None, 9).unwrap().needs_password);
        assert_eq!(failure(Some(WifiSecurity::Personal), Some(60), 3), None);
        assert_eq!(failure(None, None, 2), None);
    }

    #[test]
    fn passwords_never_reach_logs_or_saved_intents() {
        let intent = crate::ActionIntent::JoinWifiNetwork {
            id: "x".into(),
            credentials: login(EapMethod::Pwd),
        };
        assert!(!format!("{intent:?}").contains("hunter22"));
        assert!(!serde_json::to_string(&intent).unwrap().contains("hunter22"));
    }
}
