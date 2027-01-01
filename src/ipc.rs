use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::{
    ContextAction, ContextSnapshot, DesktopContext, LockscreenSnapshot, MediaControlAction,
    MediaState, NotificationState, TimerState,
};

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(6);
const TRY_SERVE_READ_TIMEOUT: Duration = Duration::from_millis(50);

struct DeadlineReader {
    stream: UnixStream,
    deadline: Instant,
}

impl Read for DeadlineReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(bytes)
    }
}

fn deadline_reader(stream: &UnixStream, timeout: Duration) -> Result<BufReader<DeadlineReader>> {
    Ok(BufReader::new(DeadlineReader {
        stream: stream.try_clone()?,
        deadline: Instant::now() + timeout,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    TimerStart {
        label: String,
        duration_seconds: u64,
    },
    TimerPause {
        id: String,
    },
    TimerResume {
        id: String,
    },
    TimerCancel {
        id: String,
    },
    TimerList,
    /// Clear locally learned routine observations and feedback.
    RoutinesClear,
    /// Reread the configuration and report the sections that need a restart.
    ConfigReload {
        /// Only report pending sections, without applying anything.
        #[serde(default)]
        check: bool,
    },
    ActivityStart {
        id: String,
        label: String,
        cwd: PathBuf,
        started_at: i64,
    },
    ActivityFinish {
        id: String,
        exit_code: i32,
        finished_at: i64,
    },
    ContextGet {
        context: Option<DesktopContext>,
    },
    ContextExecute {
        action: ContextAction,
    },
    ControlCenterOpen {
        context: DesktopContext,
        output: Option<String>,
    },
    ControlCenterToggle {
        context: DesktopContext,
        output: Option<String>,
    },
    ControlCenterClose,
    LockscreenGet,
    NotificationsGet,
    NotificationInvoke {
        id: u32,
        action_key: String,
    },
    NotificationDismiss {
        id: u32,
    },
    NotificationsClear,
    NotificationsSetDnd {
        enabled: bool,
    },
    PresentationGet,
    PresentationSet {
        hidden: bool,
    },
    OsdShow {
        content: OsdContent,
        output: Option<String>,
    },
    OsdHide,
    /// Live meter only. No audio, window name, or transcript is sent to Vigil.
    Dictation {
        state: DictationState,
    },
    /// The player Vigil shows, so scripts and Luma agree on the active one.
    MediaGet,
    /// Controls `player`, or the player Vigil shows when it is omitted.
    MediaControl {
        action: MediaControlAction,
        #[serde(default)]
        player: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum DictationState {
    Listening { seconds: u8, level: u8, muted: bool },
    Transcribing,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsdKind {
    Volume,
    Microphone,
    Brightness,
}

/// What the transient on-screen display shows. The sender resolves levels so
/// the UI thread never waits on `wpctl` or `brightnessctl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "content", rename_all = "snake_case")]
pub enum OsdContent {
    Level {
        kind: OsdKind,
        percent: u8,
        muted: bool,
    },
    /// Counts down to an idle lock; dismissed with `OsdHide` on activity.
    LockCountdown { seconds: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlResponse {
    Accepted,
    Timers {
        timers: Vec<TimerState>,
    },
    Contexts {
        contexts: Vec<ContextSnapshot>,
    },
    Notifications {
        state: NotificationState,
    },
    Presentation {
        hidden: bool,
    },
    Lockscreen {
        snapshot: LockscreenSnapshot,
    },
    Media {
        media: Option<MediaState>,
    },
    ActionResult {
        success: bool,
        message: Option<String>,
    },
    ConfigReload {
        restart_required: Vec<String>,
    },
    Error {
        message: String,
    },
}

#[derive(Debug)]
pub struct ControlClient {
    socket_path: PathBuf,
}

#[derive(Debug)]
pub struct ControlSocket {
    listener: UnixListener,
    socket_path: PathBuf,
    legacy_socket_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExistingPathKind {
    Socket,
    NonSocket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExistingPathAction {
    RemoveSocket,
    RejectNonSocket,
    RejectForeignOwner,
}

pub fn control_socket_path() -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is required for Vigil's control socket"))?;
    Ok(PathBuf::from(runtime_dir).join("vigil.sock"))
}

fn legacy_control_socket_path() -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is required for Vigil's control socket"))?;
    Ok(PathBuf::from(runtime_dir).join("cockpit-bar.sock"))
}

impl ControlClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            socket_path: control_socket_path()?,
        })
    }

    pub fn with_path(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn send(&self, request: &ControlRequest) -> Result<ControlResponse> {
        let mut stream = UnixStream::connect(&self.socket_path).with_context(|| {
            format!(
                "failed to connect to control socket {}",
                self.socket_path.display()
            )
        })?;
        write_json_line(&mut stream, request).context("failed to write control request")?;
        let mut reader = deadline_reader(&stream, CLIENT_TIMEOUT)?;
        read_json_line(&mut reader).context("failed to read control response")
    }
}

impl ControlSocket {
    pub fn bind() -> Result<Self> {
        let mut socket = Self::bind_at(control_socket_path()?)?;
        let legacy_socket_path = legacy_control_socket_path()?;
        prepare_socket_path(&legacy_socket_path)?;
        fs::hard_link(&socket.socket_path, &legacy_socket_path).with_context(|| {
            format!(
                "failed to expose legacy control socket {}",
                legacy_socket_path.display()
            )
        })?;
        socket.legacy_socket_path = Some(legacy_socket_path);
        Ok(socket)
    }

    pub fn bind_at(path: impl AsRef<Path>) -> Result<Self> {
        let socket_path = path.as_ref().to_path_buf();
        prepare_socket_path(&socket_path)?;
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("failed to bind {}", socket_path.display()))?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod {}", socket_path.display()))?;
        Ok(Self {
            listener,
            socket_path,
            legacy_socket_path: None,
        })
    }

    pub fn local_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> Result<()> {
        self.listener.set_nonblocking(nonblocking).with_context(|| {
            format!(
                "failed to update blocking mode for {}",
                self.socket_path.display()
            )
        })
    }

    /// Sleep until a client arrives, while bounding shutdown latency.
    pub fn wait_for_request(&self, timeout: Duration) -> Result<bool> {
        let mut descriptor = libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: descriptor points to one initialized pollfd; the listener
        // remains owned by self for the entire call.
        let ready = unsafe {
            libc::poll(
                &mut descriptor,
                1,
                timeout.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error).context("failed to wait for control connection");
        }
        if descriptor.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            bail!("control listener became unavailable");
        }
        Ok(descriptor.revents & libc::POLLIN != 0)
    }

    pub fn serve_once<F>(&self, handler: F) -> Result<()>
    where
        F: FnOnce(ControlRequest) -> Result<ControlResponse>,
    {
        let (mut stream, _) = self
            .listener
            .accept()
            .context("failed to accept control connection")?;
        let request = {
            let mut reader = deadline_reader(&stream, TRY_SERVE_READ_TIMEOUT)?;
            try_read_json_line(&mut reader)?.context("incomplete control request")?
        };
        let response = match handler(request) {
            Ok(response) => response,
            Err(error) => ControlResponse::Error {
                message: error.to_string(),
            },
        };
        write_json_line(&mut stream, &response).context("failed to write control response")
    }

    pub fn try_serve_once<F>(&self, handler: F) -> Result<bool>
    where
        F: FnOnce(ControlRequest) -> Result<ControlResponse>,
    {
        let Some(connection) = self.try_accept()? else {
            return Ok(false);
        };
        connection.serve(handler)
    }

    pub(crate) fn try_accept(&self) -> Result<Option<ControlConnection>> {
        match self.listener.accept() {
            Ok((stream, _)) => Ok(Some(ControlConnection(stream))),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error).context("failed to accept control connection"),
        }
    }
}

pub(crate) struct ControlConnection(UnixStream);

impl ControlConnection {
    pub(crate) fn serve<F>(self, handler: F) -> Result<bool>
    where
        F: FnOnce(ControlRequest) -> Result<ControlResponse>,
    {
        let Self(mut stream) = self;
        stream
            .set_read_timeout(Some(TRY_SERVE_READ_TIMEOUT))
            .context("failed to set accepted control stream read timeout")?;
        let request = {
            let mut reader = deadline_reader(&stream, TRY_SERVE_READ_TIMEOUT)?;
            match try_read_json_line(&mut reader).context("failed to read control request")? {
                Some(request) => request,
                None => return Ok(false),
            }
        };
        let response = match handler(request) {
            Ok(response) => response,
            Err(error) => ControlResponse::Error {
                message: error.to_string(),
            },
        };
        write_json_line(&mut stream, &response).context("failed to write control response")?;
        Ok(true)
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        if let Some(path) = &self.legacy_socket_path {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn prepare_socket_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => match existing_path_action(
            if metadata.file_type().is_socket() {
                ExistingPathKind::Socket
            } else {
                ExistingPathKind::NonSocket
            },
            metadata.uid(),
            current_uid(),
        ) {
            ExistingPathAction::RemoveSocket => fs::remove_file(path)
                .with_context(|| format!("failed to remove stale socket {}", path.display())),
            ExistingPathAction::RejectNonSocket => {
                bail!(
                    "existing control socket path is not a socket: {}",
                    path.display()
                )
            }
            ExistingPathAction::RejectForeignOwner => {
                bail!(
                    "existing control socket is owned by a different user: {}",
                    path.display()
                )
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to inspect control socket path {}", path.display())),
    }
}

fn existing_path_action(
    kind: ExistingPathKind,
    owner_uid: u32,
    current_uid: u32,
) -> ExistingPathAction {
    match kind {
        ExistingPathKind::NonSocket => ExistingPathAction::RejectNonSocket,
        ExistingPathKind::Socket if owner_uid == current_uid => ExistingPathAction::RemoveSocket,
        ExistingPathKind::Socket => ExistingPathAction::RejectForeignOwner,
    }
}

fn write_json_line<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).context("serialize control payload")?;
    bytes.push(b'\n');
    let deadline = Instant::now() + WRITE_TIMEOUT;
    let mut pending = bytes.as_slice();
    while !pending.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("control payload write timed out");
        }
        stream.set_write_timeout(Some(remaining))?;
        match stream.write(pending) {
            Ok(0) => bail!("control socket closed while writing"),
            Ok(count) => pending = &pending[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("write control payload"),
        }
    }
    Ok(())
}

fn bounded_line(reader: &mut impl BufRead, limit: usize) -> std::io::Result<String> {
    let mut line = String::new();
    reader.take((limit + 1) as u64).read_line(&mut line)?;
    if line.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "control payload exceeds size limit",
        ));
    }
    Ok(line)
}

fn read_json_line<T: for<'de> Deserialize<'de>>(reader: &mut impl BufRead) -> Result<T> {
    let line = bounded_line(reader, MAX_RESPONSE_BYTES).context("read control payload line")?;
    if line.is_empty() {
        bail!("control socket closed before sending a newline-delimited JSON payload");
    }
    serde_json::from_str(line.trim_end()).context("parse control payload")
}

fn try_read_json_line<T: for<'de> Deserialize<'de>>(
    reader: &mut impl BufRead,
) -> Result<Option<T>> {
    let line = match bounded_line(reader, MAX_REQUEST_BYTES) {
        Ok(line) => line,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).context("read control payload line"),
    };

    if line.is_empty() {
        bail!("control socket closed before sending a newline-delimited JSON payload");
    }
    if !line.ends_with('\n') {
        return Ok(None);
    }
    serde_json::from_str(line.trim_end())
        .map(Some)
        .context("parse control payload")
}

fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    #[test]
    fn oversized_request_is_rejected_without_reading_whole_stream() {
        let bytes = vec![b'x'; super::MAX_REQUEST_BYTES * 2];
        let mut reader = std::io::Cursor::new(bytes);
        assert!(super::try_read_json_line::<super::ControlRequest>(&mut reader).is_err());
        assert_eq!(reader.position(), (super::MAX_REQUEST_BYTES + 1) as u64);
    }

    #[test]
    fn slow_reader_cannot_hold_response_writer() {
        let (mut writer, _reader) = std::os::unix::net::UnixStream::pair().unwrap();
        let start = std::time::Instant::now();
        assert!(super::write_json_line(&mut writer, &"x".repeat(2 * 1024 * 1024)).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn trickling_request_has_absolute_deadline() {
        use std::io::Write;
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..20 {
                if writer.write_all(b" ").is_err() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let start = std::time::Instant::now();
        let mut reader =
            super::deadline_reader(&reader, std::time::Duration::from_millis(50)).unwrap();
        assert!(
            super::try_read_json_line::<super::ControlRequest>(&mut reader)
                .unwrap()
                .is_none()
        );
        assert!(start.elapsed() < std::time::Duration::from_millis(150));
        drop(reader);
        handle.join().unwrap();
    }

    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock, mpsc};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use crate::{ContextAction, DesktopContext, TimerState};

    use super::{
        ControlClient, ControlRequest, ControlResponse, ControlSocket, ExistingPathAction,
        ExistingPathKind, control_socket_path, existing_path_action,
    };

    static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    #[test]
    fn control_protocol_round_trips_over_json_and_socket() {
        let request = ControlRequest::ActivityStart {
            id: "build-42".to_string(),
            label: "cargo test".to_string(),
            cwd: PathBuf::from("/tmp/project"),
            started_at: 1_800_000_000,
        };
        let serialized = serde_json::to_string(&request).expect("serialize request");
        let deserialized: ControlRequest =
            serde_json::from_str(&serialized).expect("deserialize request");
        assert_eq!(deserialized, request);

        let response = ControlResponse::Timers {
            timers: vec![TimerState {
                id: "focus".to_string(),
                label: "Focus".to_string(),
                remaining_seconds: 1_500,
                target_epoch: Some(1_800_001_500),
                completed: false,
                changed_at: 0,
            }],
        };
        let serialized = serde_json::to_string(&response).expect("serialize response");
        let deserialized: ControlResponse =
            serde_json::from_str(&serialized).expect("deserialize response");
        assert_eq!(deserialized, response);

        let runtime_dir = TempDir::new("ipc-roundtrip");
        let _guard = EnvVarGuard::set("XDG_RUNTIME_DIR", runtime_dir.path());
        let socket = ControlSocket::bind().expect("bind control socket");
        let socket_path = socket.local_path().to_path_buf();
        let server = thread::spawn(move || {
            socket
                .serve_once(|incoming| {
                    assert_eq!(incoming, ControlRequest::TimerList);
                    Ok(ControlResponse::Timers { timers: Vec::new() })
                })
                .expect("serve request");
        });

        let client = ControlClient::new().expect("create client");
        let response = client
            .send(&ControlRequest::TimerList)
            .expect("send request");
        server.join().expect("join server");

        assert_eq!(response, ControlResponse::Timers { timers: Vec::new() });
        assert_eq!(socket_path, runtime_dir.path().join("vigil.sock"));
    }

    #[test]
    fn routine_clear_roundtrips_over_control_socket() {
        let runtime_dir = TempDir::new("ipc-routines");
        let socket = ControlSocket::bind_at(runtime_dir.path().join("vigil.sock")).unwrap();
        let path = socket.local_path().to_path_buf();
        let server = thread::spawn(move || {
            socket
                .serve_once(|incoming| {
                    assert_eq!(incoming, ControlRequest::RoutinesClear);
                    Ok(ControlResponse::Accepted)
                })
                .unwrap();
        });
        assert_eq!(
            ControlClient::with_path(path)
                .send(&ControlRequest::RoutinesClear)
                .unwrap(),
            ControlResponse::Accepted
        );
        server.join().unwrap();
    }

    #[test]
    fn context_protocol_uses_stable_tagged_json() {
        let request = ControlRequest::ContextExecute {
            action: ContextAction::SetVolumePercent { percent: 42 },
        };
        let json = serde_json::to_string(&request).expect("serialize context action");
        assert_eq!(
            json,
            r#"{"type":"context_execute","action":{"type":"set_volume_percent","percent":42}}"#
        );
        assert_eq!(
            serde_json::from_str::<ControlRequest>(
                r#"{"type":"control_center_open","context":"bluetooth","output":"DP-5"}"#,
            )
            .expect("deserialize page request"),
            ControlRequest::ControlCenterOpen {
                context: DesktopContext::Bluetooth,
                output: Some("DP-5".to_string()),
            }
        );
    }

    #[test]
    fn media_protocol_defaults_to_the_shown_player() {
        assert_eq!(
            serde_json::from_str::<ControlRequest>(r#"{"type":"media_control","action":"Next"}"#)
                .unwrap(),
            ControlRequest::MediaControl {
                action: crate::MediaControlAction::Next,
                player: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::MediaGet).unwrap(),
            r#"{"type":"media_get"}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlResponse::Media { media: None }).unwrap(),
            r#"{"type":"media","media":null}"#
        );
    }

    #[test]
    fn control_center_toggle_carries_page_and_output() {
        let request = ControlRequest::ControlCenterToggle {
            context: DesktopContext::Notifications,
            output: Some("DP-2".to_string()),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<ControlRequest>(&json).unwrap(),
            request
        );
        assert!(json.contains("control_center_toggle"));
    }

    #[test]
    fn lockscreen_protocol_has_read_only_stable_tags() {
        assert_eq!(
            serde_json::to_string(&ControlRequest::LockscreenGet).expect("serialize request"),
            r#"{"type":"lockscreen_get"}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlRequest::ControlCenterClose)
                .expect("serialize close request"),
            r#"{"type":"control_center_close"}"#
        );
    }

    #[test]
    fn control_socket_path_uses_runtime_dir() {
        let runtime_dir = TempDir::new("ipc-runtime");
        let _guard = EnvVarGuard::set("XDG_RUNTIME_DIR", runtime_dir.path());

        assert_eq!(
            control_socket_path().expect("resolve socket path"),
            runtime_dir.path().join("vigil.sock")
        );
    }

    #[test]
    fn binding_exposes_legacy_cockpit_socket_until_drop() {
        let runtime_dir = TempDir::new("ipc-legacy");
        let _guard = EnvVarGuard::set("XDG_RUNTIME_DIR", runtime_dir.path());
        let legacy_path = runtime_dir.path().join("cockpit-bar.sock");

        let socket = ControlSocket::bind().expect("bind control socket");
        let server = thread::spawn(move || {
            socket
                .serve_once(|request| {
                    assert_eq!(request, ControlRequest::TimerList);
                    Ok(ControlResponse::Timers { timers: Vec::new() })
                })
                .expect("serve legacy request");
        });
        let legacy_client = ControlClient::with_path(legacy_path.clone());
        let response = legacy_client
            .send(&ControlRequest::TimerList)
            .expect("send through legacy socket");

        server.join().expect("join legacy server");
        assert_eq!(response, ControlResponse::Timers { timers: Vec::new() });
        assert!(!legacy_path.exists());
    }

    #[test]
    fn binding_socket_sets_user_only_permissions() {
        let runtime_dir = TempDir::new("ipc-perms");
        let _guard = EnvVarGuard::set("XDG_RUNTIME_DIR", runtime_dir.path());

        let socket = ControlSocket::bind().expect("bind socket");
        let metadata = fs::metadata(socket.local_path()).expect("stat socket");

        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn binding_rejects_non_socket_paths_without_deleting_them() {
        let runtime_dir = TempDir::new("ipc-nonsocket");
        let socket_path = runtime_dir.path().join("vigil.sock");
        fs::write(&socket_path, "occupied").expect("write regular file");

        let error = ControlSocket::bind_at(&socket_path).expect_err("reject regular file");
        assert!(
            error
                .to_string()
                .contains("existing control socket path is not a socket"),
            "unexpected error: {error:#}"
        );
        assert_eq!(
            fs::read_to_string(&socket_path).expect("read regular file"),
            "occupied"
        );
    }

    #[test]
    fn foreign_owned_socket_paths_are_rejected_without_removal() {
        assert_eq!(
            existing_path_action(ExistingPathKind::Socket, 4_242, 1_000),
            ExistingPathAction::RejectForeignOwner
        );
    }

    #[test]
    fn missing_runtime_dir_is_rejected() {
        let _guard = EnvVarGuard::unset("XDG_RUNTIME_DIR");
        let error = control_socket_path().expect_err("missing runtime dir should fail");

        assert!(
            error.to_string().contains("XDG_RUNTIME_DIR"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn same_user_socket_can_be_replaced() {
        assert_eq!(
            existing_path_action(ExistingPathKind::Socket, 1_000, 1_000),
            ExistingPathAction::RemoveSocket
        );
    }

    #[test]
    fn non_socket_paths_are_rejected_by_policy() {
        assert_eq!(
            existing_path_action(ExistingPathKind::NonSocket, 1_000, 1_000),
            ExistingPathAction::RejectNonSocket
        );
    }

    #[test]
    fn presentation_protocol_uses_stable_tagged_json() {
        let request = ControlRequest::PresentationSet { hidden: true };
        assert_eq!(
            serde_json::to_string(&request).expect("serialize request"),
            r#"{"type":"presentation_set","hidden":true}"#
        );
        let response = ControlResponse::Presentation { hidden: false };
        assert_eq!(
            serde_json::to_string(&response).expect("serialize response"),
            r#"{"type":"presentation","hidden":false}"#
        );
    }

    #[test]
    fn try_serve_once_does_not_block_on_stalled_client_without_newline() {
        let runtime_dir = TempDir::new("ipc-stalled-client");
        let socket_path = runtime_dir.path().join("vigil.sock");
        let socket = ControlSocket::bind_at(&socket_path).expect("bind socket");
        socket.set_nonblocking(true).expect("set nonblocking");

        let stalled_client = UnixStream::connect(&socket_path).expect("connect stalled client");
        let (result_tx, result_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let result = socket.try_serve_once(|_| Ok(ControlResponse::Accepted));
            result_tx.send(result).expect("send result");
        });

        let result = match result_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = stalled_client.shutdown(std::net::Shutdown::Both);
                server.join().expect("join stalled server");
                panic!("try_serve_once blocked on a connected client without a newline");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("stalled server disconnected before reporting a result");
            }
        };

        let _ = stalled_client.shutdown(std::net::Shutdown::Both);
        server.join().expect("join stalled server");

        assert!(!result.expect("nonblocking stalled serve result"));
    }

    #[test]
    fn listener_wakes_for_a_client_and_returns_to_idle_after_serving() {
        let runtime_dir = TempDir::new("ipc-readiness");
        let socket =
            ControlSocket::bind_at(runtime_dir.path().join("vigil.sock")).expect("bind socket");
        socket.set_nonblocking(true).expect("nonblocking listener");
        assert!(!socket.wait_for_request(Duration::ZERO).expect("idle"));
        let mut client = UnixStream::connect(socket.local_path()).expect("connect");
        super::write_json_line(&mut client, &ControlRequest::ControlCenterClose)
            .expect("write request");
        assert!(socket.wait_for_request(Duration::ZERO).expect("ready"));
        assert!(
            socket
                .try_serve_once(|_| Ok(ControlResponse::Accepted))
                .expect("serve")
        );
        assert!(!socket.wait_for_request(Duration::ZERO).expect("idle again"));
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time")
                .as_nanos();
            let path = std::env::temp_dir().join(format!("vigil-{label}-{unique}"));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &Path) -> Self {
            let lock = ENV_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .expect("lock env");
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self {
                key,
                previous,
                _lock: lock,
            }
        }

        fn unset(key: &'static str) -> Self {
            let lock = ENV_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .expect("lock env");
            let previous = std::env::var_os(key);
            unsafe {
                std::env::remove_var(key);
            }
            Self {
                key,
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe {
                    std::env::set_var(self.key, value);
                },
                None => unsafe {
                    std::env::remove_var(self.key);
                },
            }
        }
    }
}
