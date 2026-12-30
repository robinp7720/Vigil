use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, RecvTimeoutError, Sender},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::{MediaState, PlaybackStatus, SourceHealth, SourceId, StateUpdate, SystemUpdate};

const FIELD_SEPARATOR: char = '\u{1f}';
const PLAYERCTL_EVENT_TIMEOUT: Duration = Duration::from_millis(250);
const MEDIA_RESTART_DELAY: Duration = Duration::from_secs(1);
const MEDIA_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const MEDIA_FALLBACK_INTERVAL: Duration = Duration::from_secs(2);
const MEDIA_RECOVERY_INTERVAL: Duration = Duration::from_secs(30);
const OWNER_SETTLE_DELAY: Duration = Duration::from_millis(75);
const PREFERRED_PLAYER_FAMILIES: &[&str] = &[
    "spotify",
    "ncspot",
    "spotifyd",
    "tidal-hifi",
    "tidal",
    "cider",
    "rhythmbox",
    "lollypop",
    "amberol",
    "cmus",
    "mpd",
    "mpv",
    "celluloid",
    "vlc",
];
const BROWSER_PLAYER_FAMILIES: &[&str] = &[
    "firefox",
    "chromium",
    "chrome",
    "google-chrome",
    "brave",
    "vivaldi",
    "microsoft-edge",
    "plasma-browser-integration",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlayerEvent {
    player: String,
    status: PlaybackStatus,
    title: Option<String>,
    artist: Option<String>,
    art_url: Option<String>,
}

fn parse_playerctl_event(line: &str) -> Result<PlayerEvent> {
    let mut fields = line.splitn(5, FIELD_SEPARATOR);
    let player = normalize_field(fields.next().unwrap_or_default())
        .context("playerctl line did not include a player name")?;
    let status = parse_playback_status(fields.next().unwrap_or_default());
    let title = normalize_field(fields.next().unwrap_or_default());
    let artist = normalize_field(fields.next().unwrap_or_default());
    let art_url = normalize_field(fields.next().unwrap_or_default());

    Ok(PlayerEvent {
        player,
        status,
        title,
        artist,
        art_url,
    })
}

fn apply_player_event(
    players: &mut BTreeMap<String, MediaState>,
    mut event: PlayerEvent,
) -> Option<MediaState> {
    if matches!(event.status, PlaybackStatus::Stopped) {
        players.remove(&event.player);
    } else {
        if event.art_url.is_none()
            && let Some(previous) = players.get(&event.player)
            && same_track(previous, &event)
        {
            event.art_url = previous.art_url.clone();
        }
        players.insert(
            event.player.clone(),
            MediaState {
                player: event.player,
                status: event.status,
                title: event.title,
                artist: event.artist,
                art_url: event.art_url,
                changed_at: 0,
            },
        );
    }

    preferred_player(players)
}

fn same_track(previous: &MediaState, event: &PlayerEvent) -> bool {
    event.title.is_some()
        && previous.title == event.title
        && (event.artist.is_none() || previous.artist == event.artist)
}

fn preferred_player(players: &BTreeMap<String, MediaState>) -> Option<MediaState> {
    players
        .values()
        .min_by_key(|state| player_selection_key(state))
        .cloned()
}

fn player_selection_key(state: &MediaState) -> (u8, usize, String) {
    (
        playback_priority(&state.status),
        player_priority(&state.player),
        state.player.to_ascii_lowercase(),
    )
}

fn playback_priority(status: &PlaybackStatus) -> u8 {
    match status {
        PlaybackStatus::Playing => 0,
        PlaybackStatus::Paused => 1,
        PlaybackStatus::Stopped => 2,
    }
}

fn player_priority(player: &str) -> usize {
    if let Some(index) = PREFERRED_PLAYER_FAMILIES
        .iter()
        .position(|family| player_matches_family(player, family))
    {
        return index;
    }

    if BROWSER_PLAYER_FAMILIES
        .iter()
        .any(|family| player_matches_family(player, family))
    {
        return PREFERRED_PLAYER_FAMILIES.len() + 1;
    }

    PREFERRED_PLAYER_FAMILIES.len()
}

fn player_matches_family(player: &str, family: &str) -> bool {
    player.eq_ignore_ascii_case(family)
        || player
            .get(..family.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(family))
            && player.as_bytes().get(family.len()) == Some(&b'.')
}

fn normalize_field(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_playback_status(value: &str) -> PlaybackStatus {
    match value.trim() {
        "Playing" => PlaybackStatus::Playing,
        "Paused" => PlaybackStatus::Paused,
        _ => PlaybackStatus::Stopped,
    }
}

fn playerctl_format() -> String {
    format!(
        "{{{{playerInstance}}}}{FIELD_SEPARATOR}{{{{status}}}}{FIELD_SEPARATOR}{{{{title}}}}{FIELD_SEPARATOR}{{{{artist}}}}{FIELD_SEPARATOR}{{{{mpris:artUrl}}}}"
    )
}

fn publish_media_state(
    sender: &Sender<StateUpdate>,
    cancelled: &Arc<AtomicBool>,
    value: Option<MediaState>,
) {
    if sender
        .send(StateUpdate::System(SystemUpdate::Media(value)))
        .is_err()
    {
        cancelled.store(true, Ordering::Relaxed);
    }
}

fn read_players(cancelled: &AtomicBool) -> Result<BTreeMap<String, MediaState>> {
    let output = crate::process::output(
        Command::new("playerctl")
            .args(["--all-players", "metadata", "--format"])
            .arg(playerctl_format()),
        MEDIA_COMMAND_TIMEOUT,
        Some(cancelled),
    )
    .context("failed to execute playerctl metadata")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.contains("No players found")
            || stderr.contains("No player could handle this command")
        {
            return Ok(BTreeMap::new());
        }
        bail!("playerctl metadata failed: {stderr}");
    }

    let stdout =
        String::from_utf8(output.stdout).context("playerctl metadata output was not UTF-8")?;
    let mut players = BTreeMap::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let event = parse_playerctl_event(line)?;
        let _ = apply_player_event(&mut players, event);
    }
    Ok(players)
}

fn reconcile_players(
    players: &mut BTreeMap<String, MediaState>,
    current: BTreeMap<String, MediaState>,
) -> Option<MediaState> {
    let mut refreshed = BTreeMap::new();
    for (player, mut state) in current {
        if state.art_url.is_none()
            && let Some(previous) = players.get(&player)
            && state.title.is_some()
            && previous.title == state.title
            && (state.artist.is_none() || previous.artist == state.artist)
        {
            state.art_url = previous.art_url.clone();
        }
        refreshed.insert(player, state);
    }
    *players = refreshed;
    preferred_player(players)
}

enum MediaEvent {
    Metadata(Result<String>),
    PlayerctlExited,
    OwnersChanged,
    WatchDisconnected,
}

// playerctl --follow does not reliably report that a player disappeared
// when another one remains. Listen for ownership changes before the first
// snapshot so a player cannot vanish between discovery and subscription.
struct OwnerWatch {
    connection: zbus::blocking::Connection,
    task: Option<thread::JoinHandle<()>>,
}

impl OwnerWatch {
    fn start(sender: Sender<MediaEvent>) -> Result<Self> {
        let connection = zbus::blocking::connection::Builder::session()?
            .method_timeout(MEDIA_COMMAND_TIMEOUT)
            .build()?;
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg0ns("org.mpris.MediaPlayer2")?
            .build();
        let signals = zbus::blocking::MessageIterator::for_match_rule(rule, &connection, Some(32))?;
        let task = thread::spawn(move || {
            for message in signals {
                if message.is_err() {
                    break;
                }
                if sender.send(MediaEvent::OwnersChanged).is_err() {
                    return;
                }
            }
            let _ = sender.send(MediaEvent::WatchDisconnected);
        });
        Ok(Self {
            connection,
            task: Some(task),
        })
    }
}

impl Drop for OwnerWatch {
    fn drop(&mut self) {
        // Unblock the iterator even if the session bus stays quiet forever.
        let _ = self.connection.clone().close();
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

fn spawn_playerctl_bridge(events: Sender<MediaEvent>) -> Result<Child> {
    let mut child = Command::new("playerctl")
        .args(["--follow", "--all-players", "metadata", "--format"])
        .arg(playerctl_format())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to execute playerctl --follow metadata")?;
    let stdout = child
        .stdout
        .take()
        .context("playerctl --follow metadata did not provide stdout")?;
    thread::spawn(move || pump_lines(stdout, events));
    Ok(child)
}

fn pump_lines(stdout: ChildStdout, sender: Sender<MediaEvent>) {
    for line in BufReader::new(stdout).lines() {
        let done = line.is_err();
        if sender
            .send(MediaEvent::Metadata(line.map_err(Into::into)))
            .is_err()
            || done
        {
            return;
        }
    }
    let _ = sender.send(MediaEvent::PlayerctlExited);
}

fn refresh_interval(watching_owners: bool) -> Duration {
    if watching_owners {
        MEDIA_RECOVERY_INTERVAL
    } else {
        MEDIA_FALLBACK_INTERVAL
    }
}

fn run_media_worker(sender: &Sender<StateUpdate>, cancelled: &Arc<AtomicBool>) -> Result<bool> {
    let (events, receiver) = mpsc::channel();
    let mut watch = OwnerWatch::start(events.clone())
        .map_err(|error| {
            tracing::warn!(
                "MPRIS owner notifications unavailable, using fallback scans: {error:#}"
            );
        })
        .ok();
    let mut players = read_players(cancelled)?;
    publish_media_state(sender, cancelled, preferred_player(&players));

    let mut child = spawn_playerctl_bridge(events)?;
    let result = (|| {
        let mut next_scan = Instant::now() + refresh_interval(watch.is_some());
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(false);
            }
            // A deadline independent of metadata events repairs lost signals
            // even while another player is continuously sending updates.
            if Instant::now() >= next_scan {
                let selection = reconcile_players(&mut players, read_players(cancelled)?);
                publish_media_state(sender, cancelled, selection);
                next_scan = Instant::now() + refresh_interval(watch.is_some());
            }

            let wait = next_scan
                .saturating_duration_since(Instant::now())
                .min(PLAYERCTL_EVENT_TIMEOUT);
            match receiver.recv_timeout(wait) {
                Ok(MediaEvent::Metadata(Ok(line))) if !line.trim().is_empty() => {
                    let event = parse_playerctl_event(&line)?;
                    let selection = apply_player_event(&mut players, event);
                    publish_media_state(sender, cancelled, selection);
                }
                Ok(MediaEvent::OwnersChanged | MediaEvent::Metadata(Ok(_))) => {
                    // A client can own several names. Coalesce its burst with
                    // the blank line that playerctl emits for the last owner.
                    next_scan = next_scan.min(Instant::now() + OWNER_SETTLE_DELAY);
                }
                Ok(MediaEvent::WatchDisconnected) => {
                    watch = None;
                    next_scan = Instant::now();
                }
                Ok(MediaEvent::Metadata(Err(error))) => return Err(error),
                Ok(MediaEvent::PlayerctlExited) | Err(RecvTimeoutError::Disconnected) => {
                    return Ok(true);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(status) = child
                        .try_wait()
                        .context("failed to poll playerctl --follow")?
                    {
                        if status.success() {
                            return Ok(true);
                        }
                        return Err(anyhow!("playerctl --follow metadata exited with {status}"));
                    }
                }
            }
        }
    })();
    kill_child(&mut child);
    result
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn spawn_media_source(
    sender: Sender<StateUpdate>,
    cancelled: Arc<AtomicBool>,
    retry: Duration,
) -> thread::JoinHandle<()> {
    super::SourceSupervisor::spawn_with_retry(
        cancelled.clone(),
        MEDIA_RESTART_DELAY,
        retry,
        move || match run_media_worker(&sender, &cancelled) {
            Ok(healthy) => Ok(healthy),
            Err(error) => {
                let _ = sender.send(StateUpdate::Health {
                    source: SourceId::Media,
                    health: SourceHealth::Disconnected {
                        message: error.to_string(),
                    },
                });
                Err(error)
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        FIELD_SEPARATOR, apply_player_event, parse_playerctl_event, player_priority,
        reconcile_players,
    };
    use crate::{MediaState, PlaybackStatus};

    fn event_line(player: &str, status: &str, title: &str, artist: &str) -> String {
        format!(
            "{player}{FIELD_SEPARATOR}{status}{FIELD_SEPARATOR}{title}{FIELD_SEPARATOR}{artist}{FIELD_SEPARATOR}"
        )
    }

    fn event_line_with_art(
        player: &str,
        status: &str,
        title: &str,
        artist: &str,
        art_url: &str,
    ) -> String {
        format!(
            "{player}{FIELD_SEPARATOR}{status}{FIELD_SEPARATOR}{title}{FIELD_SEPARATOR}{artist}{FIELD_SEPARATOR}{art_url}"
        )
    }

    #[test]
    fn playerctl_metadata_preserves_user_visible_separators() {
        let event = parse_playerctl_event(&event_line(
            "spotify",
            "Playing",
            "Track | Live",
            "Artist - Guest",
        ))
        .unwrap();

        assert_eq!(event.title.as_deref(), Some("Track | Live"));
        assert_eq!(event.artist.as_deref(), Some("Artist - Guest"));
        assert_eq!(event.art_url, None);
    }

    #[test]
    fn playerctl_metadata_preserves_local_and_remote_artwork_uris() {
        for art_url in [
            "file:///tmp/album%20art.jpg",
            "https://cdn.example.test/artwork.webp",
        ] {
            let event = parse_playerctl_event(&event_line_with_art(
                "spotify", "Playing", "Track", "Artist", art_url,
            ))
            .unwrap();

            assert_eq!(event.art_url.as_deref(), Some(art_url));
        }
    }

    #[test]
    fn playing_players_win_over_paused_players() {
        let mut players = BTreeMap::new();
        let paused = parse_playerctl_event(&event_line(
            "spotify",
            "Paused",
            "Paused track",
            "Paused artist",
        ))
        .unwrap();
        let playing = parse_playerctl_event(&event_line(
            "firefox",
            "Playing",
            "Playing track",
            "Playing artist",
        ))
        .unwrap();

        let first = apply_player_event(&mut players, paused);
        let second = apply_player_event(&mut players, playing);

        assert_eq!(
            first,
            Some(MediaState {
                player: "spotify".to_string(),
                status: PlaybackStatus::Paused,
                title: Some("Paused track".to_string()),
                artist: Some("Paused artist".to_string()),
                art_url: None,
                changed_at: 0,
            })
        );
        assert_eq!(
            second,
            Some(MediaState {
                player: "firefox".to_string(),
                status: PlaybackStatus::Playing,
                title: Some("Playing track".to_string()),
                artist: Some("Playing artist".to_string()),
                art_url: None,
                changed_at: 0,
            })
        );
    }

    #[test]
    fn preferred_players_win_equal_status_ties_over_browsers() {
        for events in [
            [
                event_line("firefox", "Playing", "Video", "Browser"),
                event_line("spotify", "Playing", "Track", "Artist"),
            ],
            [
                event_line("spotify", "Playing", "Track", "Artist"),
                event_line("firefox", "Playing", "Video", "Browser"),
            ],
        ] {
            let mut players = BTreeMap::new();
            let mut selected = None;
            for line in events {
                selected = apply_player_event(
                    &mut players,
                    parse_playerctl_event(&line).expect("parse player event"),
                );
            }

            assert_eq!(selected.unwrap().player, "spotify");
        }
    }

    #[test]
    fn selection_falls_back_when_the_preferred_player_stops() {
        let mut players = BTreeMap::new();
        for line in [
            event_line("firefox", "Playing", "Video", "Browser"),
            event_line("spotify", "Playing", "Track", "Artist"),
        ] {
            let _ = apply_player_event(
                &mut players,
                parse_playerctl_event(&line).expect("parse player event"),
            );
        }

        let selected = apply_player_event(
            &mut players,
            parse_playerctl_event(&event_line("spotify", "Stopped", "", ""))
                .expect("parse stopped event"),
        );

        assert_eq!(selected.unwrap().player, "firefox");
    }

    #[test]
    fn player_families_match_instance_suffixes_case_insensitively() {
        assert!(player_priority("Spotify.instance_2") < player_priority("firefox.instance_1"));
        assert!(player_priority("kdeconnect") < player_priority("firefox.instance_1"));
    }

    #[test]
    fn stopped_players_are_removed_from_the_current_snapshot() {
        let mut players = BTreeMap::new();
        let _ = apply_player_event(
            &mut players,
            parse_playerctl_event(&event_line("spotify", "Playing", "Track", "Artist")).unwrap(),
        );

        let selected = apply_player_event(
            &mut players,
            parse_playerctl_event(&event_line("spotify", "Stopped", "", "")).unwrap(),
        );

        assert_eq!(selected, None);
        assert!(players.is_empty());
    }

    #[test]
    fn partial_updates_keep_artwork_for_the_same_track() {
        let mut players = BTreeMap::new();
        let with_art = parse_playerctl_event(&event_line_with_art(
            "firefox",
            "Playing",
            "Track",
            "Artist",
            "file:///tmp/art.jpg",
        ))
        .unwrap();
        let without_art =
            parse_playerctl_event(&event_line("firefox", "Playing", "Track", "Artist")).unwrap();

        let _ = apply_player_event(&mut players, with_art);
        let selected = apply_player_event(&mut players, without_art).unwrap();

        assert_eq!(selected.art_url.as_deref(), Some("file:///tmp/art.jpg"));
    }

    #[test]
    fn a_new_track_does_not_inherit_previous_artwork() {
        let mut players = BTreeMap::new();
        let with_art = parse_playerctl_event(&event_line_with_art(
            "firefox",
            "Playing",
            "First track",
            "Artist",
            "file:///tmp/first.jpg",
        ))
        .unwrap();
        let next_track =
            parse_playerctl_event(&event_line("firefox", "Playing", "Second track", "Artist"))
                .unwrap();

        let _ = apply_player_event(&mut players, with_art);
        let selected = apply_player_event(&mut players, next_track).unwrap();

        assert_eq!(selected.art_url, None);
    }

    #[test]
    fn refresh_removes_vanished_players_and_preserves_current_track_artwork() {
        let mut players = BTreeMap::new();
        for line in [
            event_line("kdeconnect", "Paused", "Remote track", "Phone"),
            event_line_with_art(
                "firefox.instance_1",
                "Paused",
                "Video",
                "Browser",
                "file:///tmp/art.jpg",
            ),
        ] {
            apply_player_event(&mut players, parse_playerctl_event(&line).unwrap());
        }
        assert_eq!(
            super::preferred_player(&players).unwrap().player,
            "kdeconnect"
        );

        let mut current = BTreeMap::new();
        apply_player_event(
            &mut current,
            parse_playerctl_event(&event_line(
                "firefox.instance_1",
                "Paused",
                "Video",
                "Browser",
            ))
            .unwrap(),
        );
        let selected = reconcile_players(&mut players, current).unwrap();
        assert_eq!(selected.player, "firefox.instance_1");
        assert_eq!(selected.art_url.as_deref(), Some("file:///tmp/art.jpg"));
        assert_eq!(players.len(), 1);

        assert_eq!(reconcile_players(&mut players, BTreeMap::new()), None);
        assert!(players.is_empty());
    }

    struct TestPlayer;

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl TestPlayer {
        #[zbus(property)]
        fn can_play(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn playback_status(&self) -> &str {
            "Paused"
        }

        #[zbus(property)]
        fn metadata(&self) -> std::collections::HashMap<&str, zbus::zvariant::Value<'_>> {
            std::collections::HashMap::from([("xesam:title", "Test track".into())])
        }

        #[zbus(property)]
        fn position(&self) -> i64 {
            0
        }

        #[zbus(property)]
        fn volume(&self) -> f64 {
            1.0
        }
    }

    #[test]
    fn ownership_watch_slows_recovery_scans_and_keeps_fallback_coverage() {
        assert_eq!(
            super::refresh_interval(false),
            std::time::Duration::from_secs(2)
        );
        assert_eq!(
            super::refresh_interval(true),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            super::MEDIA_COMMAND_TIMEOUT,
            std::time::Duration::from_secs(2)
        );
    }

    #[test]
    fn vanished_players_are_removed_without_stopped_events() {
        use std::process::Command;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        // Keep the fixture and all playerctl children off the desktop session bus.
        const TEST_BUS: &str = "VIGIL_MEDIA_TEST_BUS";
        if std::env::var_os(TEST_BUS).is_none() {
            let output = crate::process::output(
                Command::new("dbus-run-session")
                    .arg("--")
                    .arg(std::env::current_exe().unwrap())
                    .args(["--exact", "sources::media::tests::vanished_players_are_removed_without_stopped_events", "--nocapture"])
                    .env(TEST_BUS, "1"),
                Duration::from_secs(15),
                None,
            ).unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let connection = zbus::blocking::connection::Builder::session()
            .unwrap()
            .serve_at("/org/mpris/MediaPlayer2", TestPlayer)
            .unwrap()
            .build()
            .unwrap();
        // Unrelated D-Bus traffic must never cause a playerctl scan.
        let (events, changes) = mpsc::channel();
        let watch = super::OwnerWatch::start(events).unwrap();
        connection.request_name("org.example.OtherService").unwrap();
        assert!(changes.recv_timeout(Duration::from_millis(100)).is_err());

        let names = [
            "org.mpris.MediaPlayer2.kdeconnect",
            "org.mpris.MediaPlayer2.firefox.instance_1",
            "org.mpris.MediaPlayer2.firefox.instance_2",
        ];
        for name in names {
            connection.request_name(name).unwrap();
            assert!(matches!(
                changes.recv_timeout(Duration::from_secs(1)).unwrap(),
                super::MediaEvent::OwnersChanged
            ));
        }
        drop(watch);
        assert_eq!(
            super::read_players(&AtomicBool::new(false)).unwrap().len(),
            3
        );
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker =
            std::thread::spawn(move || super::run_media_worker(&sender, &worker_cancelled));
        let expect_player = |expected: Option<&str>| {
            // Faster than the old two-second scan, including when a
            // secondary player stays connected but emits no metadata.
            let deadline = Instant::now() + Duration::from_millis(1_500);
            loop {
                let update = receiver
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| panic!("waiting for {expected:?}: {error}"));
                if let crate::StateUpdate::System(crate::SystemUpdate::Media(media)) = update
                    && media.as_ref().map(|state| state.player.as_str()) == expected
                {
                    break;
                }
            }
        };
        expect_player(Some("kdeconnect"));
        connection.release_name(names[0]).unwrap();
        expect_player(Some("firefox.instance_1"));
        connection.release_name(names[1]).unwrap();
        expect_player(Some("firefox.instance_2"));
        connection.release_name(names[2]).unwrap();
        expect_player(None);
        connection.request_name(names[0]).unwrap();
        expect_player(Some("kdeconnect"));
        let shutdown = Instant::now();
        cancelled.store(true, Ordering::Relaxed);
        assert!(!worker.join().unwrap().unwrap());
        assert!(shutdown.elapsed() < Duration::from_secs(1));
    }
}
