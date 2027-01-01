//! Drives the network controller against `fake_network_manager.py` on a private
//! bus. The machine's own connections are never touched.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
};
use std::time::{Duration, Instant};

use vigil::{
    EapMethod, EapTunnel, EnterpriseCredentials, NetworkCommand, NetworkControlClient,
    NetworkOperation, NetworkState, Secret, ServerCheck, StateUpdate, SystemUpdate,
    WifiCredentials, WifiNetworkState, spawn_network_source,
};

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(command: &mut Command) -> (Process, String) {
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (Process(child), line.trim().to_string())
}

struct Desk {
    client: NetworkControlClient,
    updates: Receiver<StateUpdate>,
    state: NetworkState,
}

impl Desk {
    fn wait(&mut self, what: &str, done: impl Fn(&NetworkState) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&self.state) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.updates.recv_timeout(left) {
                Ok(StateUpdate::System(SystemUpdate::Network(state))) => self.state = state,
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for {what}: {:#?}", self.state),
            }
        }
    }

    fn network(&self, ssid: &str) -> &WifiNetworkState {
        find(&self.state, ssid).unwrap()
    }

    fn uuid(&self, ssid: &str) -> String {
        self.network(ssid).saved.as_ref().unwrap().uuid.clone()
    }

    fn join(&mut self, ssid: &str, credentials: WifiCredentials) {
        let id = self.network(ssid).id.clone();
        self.client
            .send(NetworkCommand::Join { id, credentials })
            .unwrap();
    }

    /// Wait for the outcome of the next Wi-Fi attempt.
    fn outcome(&mut self, ssid: &str) -> WifiNetworkState {
        let attempts = self.state.wifi_attempts;
        self.wait(ssid, |state| state.wifi_attempts > attempts);
        self.network(ssid).clone()
    }
}

fn find<'a>(state: &'a NetworkState, ssid: &str) -> Option<&'a WifiNetworkState> {
    state.networks.iter().find(|network| network.ssid == ssid)
}

fn password(text: &str) -> WifiCredentials {
    WifiCredentials::Password(Secret::new(text))
}

fn profiles(bus: &zbus::blocking::Connection) -> HashMap<String, String> {
    bus.call_method(
        Some("org.freedesktop.NetworkManager"),
        "/org/freedesktop/NetworkManager",
        Some("me.robindecker.Vigil.Test"),
        "Profiles",
        &(),
    )
    .unwrap()
    .body()
    .deserialize()
    .unwrap()
}

#[test]
#[ignore = "requires dbus-daemon, python-dbus and python-gobject; run separately with --ignored"]
fn networks_can_be_joined_repaired_and_forgotten() {
    let (_daemon, address) = start(Command::new("dbus-daemon").args([
        "--session",
        "--nofork",
        "--nopidfile",
        "--print-address=1",
    ]));
    // SAFETY: this is the only test in the binary and no other thread runs yet.
    unsafe { std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", &address) };
    let (_fake, ready) = start(Command::new("python3").arg(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_network_manager.py"),
    ));
    assert_eq!(ready, "ready");
    let bus = zbus::blocking::connection::Builder::address(address.as_str())
        .unwrap()
        .build()
        .unwrap();

    let cancelled = Arc::new(AtomicBool::new(false));
    let (sender, updates) = mpsc::channel();
    let (client, worker) =
        spawn_network_source(sender, cancelled.clone(), Duration::from_millis(200));
    let mut desk = Desk {
        client,
        updates,
        state: NetworkState::default(),
    };

    desk.wait("the saved network", |state| {
        find(state, "Home").is_some_and(|home| home.connected)
    });
    assert_eq!(desk.network("Home").signal, Some(4));
    assert_eq!(desk.network("Cabin").signal, None);
    // Two access points and a saved profile are one row; hidden ones are none.
    assert_eq!(desk.state.networks.len(), 7);
    desk.wait("the bar label", |state| {
        state.label.as_deref() == Some("Home")
    });

    desk.client.send(NetworkCommand::SetScanning(true)).unwrap();
    desk.wait("a scan", |state| state.scanning);
    desk.wait("the scan to end", |state| !state.scanning);

    // A wrong password reports itself and leaves nothing behind.
    desk.join("eduroam", password("only a password"));
    let refused = desk.outcome("eduroam");
    assert!(refused.error.is_some() && refused.saved.is_none());
    let login = |secret: &str| {
        WifiCredentials::Enterprise(EnterpriseCredentials {
            method: EapMethod::Peap(EapTunnel {
                anonymous_identity: None,
                server: ServerCheck::SystemAuthorities {
                    domain: "radius.example.org".into(),
                },
            }),
            identity: "student@example.org".into(),
            password: Secret::new(secret),
        })
    };
    desk.join("eduroam", login("wrong-password"));
    desk.wait("progress", |state| {
        find(state, "eduroam").unwrap().operation == Some(NetworkOperation::Connecting)
    });
    assert!(desk.network("eduroam").saved.is_none());
    assert_eq!(desk.network("eduroam").error, None);
    let refused = desk.outcome("eduroam");
    assert!(refused.needs_password && !refused.connected);
    assert!(!profiles(&bus).contains_key("eduroam"));

    desk.join("eduroam", login("correct-password"));
    let joined = desk.outcome("eduroam");
    assert!(
        joined.connected && joined.saved.is_some() && joined.error.is_none(),
        "{joined:?}"
    );
    assert!(!desk.network("Home").connected);
    assert_eq!(profiles(&bus)["eduroam"], "disk:correct-password:True");

    // A saved network with an outdated password is repaired in place.
    let office = desk.uuid("Office");
    desk.client
        .send(NetworkCommand::Connect(office.clone()))
        .unwrap();
    let refused = desk.outcome("Office");
    assert!(refused.needs_password && refused.saved.is_some());
    desk.join("Office", password("correct-password"));
    assert!(desk.outcome("Office").connected);
    assert_eq!(desk.uuid("Office"), office);

    desk.client
        .send(NetworkCommand::SetAutoconnect {
            uuid: office.clone(),
            enabled: false,
        })
        .unwrap();
    desk.wait("automatic connection to turn off", |state| {
        find(state, "Office").is_some_and(|office| !office.saved.as_ref().unwrap().autoconnect)
    });
    assert_eq!(profiles(&bus)["Office"], "disk:correct-password:False");

    // Cancelling removes the unfinished profile and is not an error.
    desk.join("Slow", password("correct-password"));
    desk.wait("progress", |state| {
        find(state, "Slow").unwrap().operation.is_some()
    });
    assert_eq!(profiles(&bus)["Slow"], "memory:correct-password:True");
    desk.client.send(NetworkCommand::CancelWifi).unwrap();
    let cancelled_join = desk.outcome("Slow");
    assert_eq!(cancelled_join.error, None);
    assert_eq!(cancelled_join.operation, None);
    assert!(!profiles(&bus).contains_key("Slow"));

    // Choosing another network replaces an attempt that is still running.
    desk.join("Slow", password("correct-password"));
    desk.wait("progress", |state| {
        find(state, "Slow").unwrap().operation.is_some()
    });
    let attempts = desk.state.wifi_attempts;
    desk.join("Cafe Central", WifiCredentials::None);
    desk.wait("the open network", |state| {
        // The replaced attempt and this one both count once they end.
        find(state, "Cafe Central").unwrap().connected && state.wifi_attempts == attempts + 2
    });
    assert_eq!(desk.network("Slow").error, None);
    assert!(!profiles(&bus).contains_key("Slow"));

    // A VPN runs beside Wi-Fi and does not count as a Wi-Fi attempt.
    let attempts = desk.state.wifi_attempts;
    let vpn = desk.state.vpns[0].uuid.clone();
    desk.client
        .send(NetworkCommand::Connect(vpn.clone()))
        .unwrap();
    desk.wait("the VPN", |state| state.vpns[0].connected);
    assert!(desk.network("Cafe Central").connected);
    assert_eq!(desk.state.wifi_attempts, attempts);
    desk.client.send(NetworkCommand::Disconnect(vpn)).unwrap();
    desk.wait("the VPN to stop", |state| !state.vpns[0].connected);

    let cafe = desk.uuid("Cafe Central");
    desk.client
        .send(NetworkCommand::Disconnect(cafe.clone()))
        .unwrap();
    desk.wait("the disconnect", |state| {
        !find(state, "Cafe Central").unwrap().connected
    });
    assert_eq!(desk.network("Cafe Central").error, None);
    desk.client.send(NetworkCommand::Forget(cafe)).unwrap();
    desk.wait("the network to be forgotten", |state| {
        find(state, "Cafe Central").unwrap().saved.is_none()
    });

    cancelled.store(true, Ordering::Relaxed);
    worker.thread().unpark();
    worker.join().unwrap();
}
