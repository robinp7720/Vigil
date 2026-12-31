//! Watch Avahi while Cast is open. Discovery never connects to a receiver.
use super::{Discovery, Receiver, Target};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader};
use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Displays(BTreeMap<(String, String), Receiver>);

impl Displays {
    fn update(&mut self, line: &str) {
        // A removal contains just the service key, with no resolved address.
        let fields: Vec<_> = line.splitn(10, ';').collect();
        let [
            event,
            interface,
            "IPv4",
            instance,
            "_airplay._tcp",
            "local",
            rest @ ..,
        ] = fields.as_slice()
        else {
            return;
        };
        let key = (interface.to_string(), instance.to_string());
        match *event {
            "=" => {
                self.0.remove(&key);
                if let Some(display) = resolve(instance, rest) {
                    self.0.insert(key, display);
                }
            }
            "-" => {
                self.0.remove(&key);
            }
            _ => (),
        }
    }

    fn append(&self, receivers: &mut Vec<Receiver>) {
        // The same receiver can be announced on multiple interfaces.
        let mut seen = HashSet::new();
        for display in self.0.values() {
            if let Target::AirPlay { id, .. } = &display.target
                && seen.insert(id)
            {
                receivers.push(display.clone());
            }
        }
    }
}

fn resolve(instance: &str, fields: &[&str]) -> Option<Receiver> {
    let [_, address, port, txt] = fields else {
        return None;
    };
    let name = unescape(instance)?;
    let name = name.trim();
    if name.is_empty() || name.contains(char::is_control) {
        return None;
    }
    let ip: Ipv4Addr = address.parse().ok()?;
    let port: u16 = port.parse().ok()?;
    if ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_loopback()
        || ip.is_broadcast()
        || port == 0
    {
        return None;
    }
    let property = |key| {
        txt.split_ascii_whitespace()
            .filter_map(|s| s.trim_matches('"').split_once('='))
            .find_map(|(k, v)| (k == key).then_some(v))
    };
    // Screen mirroring is bit 7 of the low word. Skip audio-only speakers.
    let low = property("features")?.split(',').next()?;
    if u64::from_str_radix(low.trim_start_matches("0x"), 16).ok()? & 0x80 == 0 {
        return None;
    }
    let id = property("deviceid")?.to_ascii_uppercase();
    if id.len() != 17
        || !id
            .split(':')
            .all(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(Receiver {
        name: name.into(),
        protocol: "AirPlay",
        target: Target::AirPlay { ip, port, id },
    })
}

// avahi-browse -p uses decimal byte escapes, including for non-ASCII UTF-8.
fn unescape(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut name = Vec::new();
    while let Some(b) = bytes.next() {
        name.push(if b == b'\\' {
            let digits = [bytes.next()?, bytes.next()?, bytes.next()?];
            std::str::from_utf8(&digits).ok()?.parse().ok()?
        } else {
            b
        });
    }
    String::from_utf8(name).ok()
}

pub(super) struct Browser {
    _browser: Discovery,
    displays: Arc<Mutex<Displays>>,
}

impl Browser {
    pub(super) fn start() -> std::io::Result<Self> {
        let mut child = Command::new("avahi-browse")
            .args(["-prk", "_airplay._tcp"])
            .stdout(Stdio::piped())
            .spawn()?;
        let reader = BufReader::new(child.stdout.take().unwrap());
        let displays = Arc::new(Mutex::new(Displays::default()));
        let shared = displays.clone();
        std::thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                shared.lock().unwrap().update(&line);
            }
            shared.lock().unwrap().0.clear();
        });
        Ok(Self {
            _browser: Discovery(child),
            displays,
        })
    }

    pub(super) fn append(&self, receivers: &mut Vec<Receiver>) {
        self.displays.lock().unwrap().append(receivers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &str = r"wlan0;IPv4;Caf\195\169\032TV;_airplay._tcp;local";
    const SERVICE: &str = r#"tv.local;192.168.1.7;7001;"deviceid=aa:bb:cc:dd:ee:ff" "features=0x4A7FCFD5,0xB8174FDE""#;

    #[test]
    #[ignore = "requires an AirPlay display on the local network"]
    fn discovers_live_display_without_connecting() {
        let browser = Browser::start().unwrap();
        for _ in 0..50 {
            let mut rows = vec![];
            browser.append(&mut rows);
            if !rows.is_empty() {
                assert!(rows.iter().all(|r| r.protocol == "AirPlay"));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("no AirPlay displays found");
    }

    #[test]
    fn resolves_and_removes_displays_across_interfaces() {
        let mut cache = Displays::default();
        let line = format!("=;{KEY};{SERVICE}");
        cache.update(&line);
        cache.update(&line.replace("wlan0", "eth0"));
        let mut rows = vec![];
        cache.append(&mut rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Café TV");
        assert_eq!(
            rows[0].target.args(),
            ["--airplay", "192.168.1.7", "7001", "AA:BB:CC:DD:EE:FF"]
        );
        cache.update(&format!("-;{KEY}"));
        assert_eq!(cache.0.len(), 1);
        cache.update(&format!("-;{}", KEY.replace("wlan0", "eth0")));
        assert!(cache.0.is_empty());
    }

    #[test]
    fn ignores_speakers_and_invalid_records() {
        let line = format!("=;{KEY};{SERVICE}");
        for bad in [
            line.replace("4A7FCFD5", "100"),
            line.replace("7001", "0"),
            line.replace("192.168.1.7", "localhost"),
            line.replace("aa:bb", "--bad"),
            line.replace("Caf", r"TV\010Fake"),
            line.replace("Caf", r"\999"),
        ] {
            let mut cache = Displays::default();
            cache.update(&bad);
            assert!(cache.0.is_empty(), "{bad}");
        }
    }
}
