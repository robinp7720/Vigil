//! Discover receivers only while the page is mapped. The selected stream and
//! its output live in a separate user service, independent of panel hotplug.
mod airplay;

use super::*;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::process::{Child, Command};
use std::sync::mpsc::{self, RecvTimeoutError};
use zbus::blocking::{Connection, Proxy, fdo::DBusProxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const MANAGER: &str = "org.gnome.NetworkDisplays.Manager";
const UNIT: &str = "vigil-cast.service";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    NetworkDisplays(String),
    AirPlay {
        ip: std::net::Ipv4Addr,
        port: u16,
        id: String,
    },
}

impl Target {
    fn args(&self) -> Vec<String> {
        match self {
            Self::NetworkDisplays(uuid) => vec!["--receiver".into(), uuid.clone()],
            Self::AirPlay { ip, port, id } => vec![
                "--airplay".into(),
                ip.to_string(),
                port.to_string(),
                id.clone(),
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Receiver {
    target: Target,
    name: String,
    protocol: &'static str,
}

fn receiver(mut fields: HashMap<String, OwnedValue>) -> Option<Receiver> {
    let uuid = String::try_from(fields.remove("uuid")?).ok()?;
    let name = String::try_from(fields.remove("display-name")?).ok()?;
    // NdSinkProtocol in Network Displays 0.99 reserves 0–2 for internal sinks.
    let protocol = match u32::try_from(fields.remove("protocol")?).ok()? {
        3 => "Miracast · Wi-Fi Direct",
        4 => "Miracast · Network",
        5 => "Chromecast",
        _ => return None,
    };
    let name = name.trim().trim_end_matches(" -").trim();
    if !glib::uuid_string_is_valid(&uuid) || name.is_empty() || name.contains(char::is_control) {
        return None;
    }
    Some(Receiver {
        target: Target::NetworkDisplays(uuid),
        name: name.chars().take(100).collect(),
        protocol,
    })
}

#[derive(PartialEq, Eq)]
enum State {
    Available(Vec<Receiver>),
    Session(String),
    Message(String),
}

enum Request {
    Start(Receiver),
    Stop,
    Close,
}

struct Discovery(Child);

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn discover(connection: &Connection, daemon: &mut Option<Discovery>) -> Result<Vec<Receiver>> {
    let bus = DBusProxy::new(connection)?;
    if bus.name_has_owner("org.gnome.NetworkDisplays".try_into()?)? {
        bail!("Close the standalone Network Displays window to cast here.");
    }
    if !bus.name_has_owner(MANAGER.try_into()?)? {
        if daemon.is_some() {
            bail!("Network Displays did not start. Reopen Cast to retry.");
        }
        let daemon_path = dirs::home_dir()
            .map(|home| {
                home.join(".dotfiles/tools/network-displays/target/gnome-network-displays-daemon")
            })
            .filter(|path| path.is_file())
            .unwrap_or_else(|| "gnome-network-displays-daemon".into());
        let child = Command::new(daemon_path)
            .spawn()
            .context("Install GNOME Network Displays 0.99 or later to find receivers.")?;
        *daemon = Some(Discovery(child));
        return Ok(vec![]);
    }
    let proxy = Proxy::new(
        connection,
        MANAGER,
        "/org/gnome/NetworkDisplays/Manager",
        MANAGER,
    )?;
    let entries: Vec<HashMap<String, OwnedValue>> = proxy.get_property("Displays")?;
    Ok(entries.into_iter().filter_map(receiver).collect())
}

fn session(connection: &Connection) -> Result<Option<String>> {
    let manager = Proxy::new(
        connection,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )?;
    type Unit = (
        String,
        String,
        String,
        String,
        String,
        String,
        OwnedObjectPath,
        u32,
        String,
        OwnedObjectPath,
    );
    let units: Vec<Unit> = manager.call("ListUnitsByNames", &(&[UNIT][..],))?;
    Ok(units
        .into_iter()
        .find(|u| matches!(u.3.as_str(), "active" | "activating"))
        .map(|u| u.1))
}

fn run(command: &mut Command) -> Result<()> {
    let result = crate::process::output(command, Duration::from_secs(12), None)?;
    if !result.status.success() {
        bail!("{}", String::from_utf8_lossy(&result.stderr).trim());
    }
    Ok(())
}

fn start(display: &Receiver) -> Result<()> {
    let script = dirs::home_dir()
        .context("Home directory unavailable")?
        .join(".dotfiles/scripts/cast_display.sh");
    // Type=notify keeps discovery alive until StartStream has consumed the UUID.
    run(Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--quiet",
            "--unit",
            UNIT,
            "--description",
            &display.name,
            "--property=Type=notify",
            "--property=NotifyAccess=all",
            "--property=TimeoutStartSec=10s",
        ])
        .arg(script)
        .args(display.target.args()))
}

fn worker(requests: mpsc::Receiver<Request>, updates: &async_channel::Sender<State>) -> Result<()> {
    let connection = zbus::blocking::connection::Builder::session()?
        .method_timeout(Duration::from_secs(3))
        .build()?;
    let mut daemon = None;
    let mut airplay = None;
    loop {
        let state = match session(&connection)? {
            Some(name) => State::Session(name),
            None => {
                let browser = airplay.get_or_insert_with(|| {
                    airplay::Browser::start()
                        .map_err(|e| warn!("AirPlay discovery: {e}"))
                        .ok()
                });
                let mut receivers = Vec::new();
                if let Some(browser) = browser {
                    browser.append(&mut receivers);
                }
                match discover(&connection, &mut daemon) {
                    Err(error) if receivers.is_empty() => State::Message(error.to_string()),
                    network => {
                        receivers.extend(network.unwrap_or_default());
                        receivers
                            .sort_by_key(|r| (r.protocol == "Chromecast", r.name.to_lowercase()));
                        State::Available(receivers)
                    }
                }
            }
        };
        if updates.send_blocking(state).is_err() {
            break;
        }
        match requests.recv_timeout(Duration::from_secs(1)) {
            Ok(Request::Start(display)) => {
                if let Err(error) = start(&display) {
                    warn!("cannot start casting: {error:#}");
                    let _ = run(Command::new("notify-send").args([
                        "Cast",
                        "Could not start sharing. Reopen Cast and try again.",
                    ]));
                }
                break;
            }
            Ok(Request::Stop) => run(Command::new("systemctl").args(["--user", "stop", UNIT]))?,
            Ok(Request::Close) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => (),
        }
    }
    Ok(())
}

pub(super) fn page(motion: &Rc<ControlCenterMotion>) -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    root.add_css_class("control-page");
    let channel = Rc::new(RefCell::new(None::<Sender<Request>>));
    let close = channel.clone();
    root.connect_unmap(move |root| {
        if let Some(tx) = close.take() {
            let _ = tx.send(Request::Close);
        }
        while let Some(child) = root.first_child() {
            root.remove(&child);
        }
    });
    let motion = motion.clone();
    root.connect_map(move |root| {
        let (tx, rx) = mpsc::channel();
        channel.replace(Some(tx.clone()));
        let (updates, events) = async_channel::unbounded();
        std::thread::spawn(move || {
            if let Err(error) = worker(rx, &updates) {
                warn!("cast: {error:#}");
                let _ = updates.send_blocking(State::Message(error.to_string()));
            }
        });
        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.append(&content);
        let motion = motion.clone();
        let mut previous = State::Available(Vec::new());
        render(&content, &previous, &tx, &motion);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(state) = events.recv().await {
                if state != previous {
                    render(&content, &state, &tx, &motion);
                    previous = state;
                }
            }
        });
    });
    root
}

fn render(root: &gtk::Box, state: &State, tx: &Sender<Request>, motion: &Rc<ControlCenterMotion>) {
    while let Some(child) = root.first_child() {
        root.remove(&child);
    }
    let hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|s| !s.is_empty());
    let (hero, title, detail) = detail_hero("tv-symbolic", "Network display");
    root.append(&hero);
    match state {
        State::Session(name) => {
            title.set_label(name);
            detail.set_label(if hyprland {
                "CAST-1 · Virtual monitor"
            } else {
                "Screen sharing session"
            });
            let stop = gtk::Button::with_label("Stop casting");
            stop.add_css_class("compact-action");
            let tx = tx.clone();
            stop.connect_clicked(move |button| {
                button.set_sensitive(false);
                let _ = tx.send(Request::Stop);
            });
            root.append(&stop);
        }
        State::Message(text) => {
            title.set_label("Casting unavailable");
            detail.set_ellipsize(gtk::pango::EllipsizeMode::None);
            detail.set_wrap(true);
            detail.set_label(text);
        }
        State::Available(devices) => {
            title.set_label(if hyprland {
                "Extend your desktop"
            } else {
                "Share your screen"
            });
            detail.set_label(if hyprland {
                "Choose a receiver, then share CAST-1."
            } else {
                "Choose a receiver, then a screen or window."
            });
            root.append(&section_eyebrow(if devices.is_empty() {
                "Looking for displays…"
            } else {
                "Available displays"
            }));
            for display in devices {
                let (row, label) = summary_tile("video-display-symbolic", display.protocol);
                label.set_max_width_chars(40);
                label.set_label(&display.name);
                let display = display.clone();
                let tx = tx.clone();
                let motion = motion.clone();
                row.connect_clicked(move |_| {
                    let _ = tx.send(Request::Start(display.clone()));
                    motion.dismiss();
                });
                root.append(&row);
            }
            let hint = gtk::Label::new(Some("Enable AirPlay or open Screen Mirroring on your TV."));
            hint.add_css_class("supporting-text");
            hint.set_xalign(0.);
            hint.set_wrap(true);
            root.append(&hint);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Str;

    fn display(protocol: u32, name: &str) -> HashMap<String, OwnedValue> {
        HashMap::from([
            (
                "uuid".into(),
                Str::from("609fe145-2000-4807-89ef-20554fbb26df").into(),
            ),
            ("display-name".into(), Str::from(name.to_owned()).into()),
            ("protocol".into(), protocol.into()),
        ])
    }

    #[test]
    fn distinguishes_miracast_and_cast_advertisements() {
        let wifi = receiver(display(3, "32PFS6908/12")).unwrap();
        let cast = receiver(display(5, "PHILIPS_TV_32PFS6908/12 - ")).unwrap();
        assert_eq!(wifi.protocol, "Miracast · Wi-Fi Direct");
        assert_eq!(cast.protocol, "Chromecast");
        assert_eq!(cast.name, "PHILIPS_TV_32PFS6908/12");
    }

    #[test]
    fn ignores_internal_and_malformed_receivers() {
        assert!(receiver(display(1, "Dummy")).is_none());
        assert!(receiver(display(3, "TV\nFake")).is_none());
        let mut bad = display(4, "TV");
        bad.insert("uuid".into(), Str::from("bad").into());
        assert!(receiver(bad).is_none());
    }
}
