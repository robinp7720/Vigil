use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, Read};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    Direction, KeyboardLayoutState, OutputState, StateUpdate, SystemUpdate, WindowState,
    WorkspaceState,
};

pub mod hyprland;
pub mod niri;

pub use hyprland::HyprlandAdapter;
pub use niri::NiriAdapter;

pub trait CompositorAdapter: Send {
    fn initial_snapshot(&mut self) -> Result<Vec<StateUpdate>>;
    fn next_update(&mut self) -> Result<StateUpdate>;
    fn next_update_interruptibly(&mut self, cancelled: &AtomicBool) -> Result<Option<StateUpdate>> {
        if cancelled.load(Ordering::Relaxed) {
            Ok(None)
        } else {
            self.next_update().map(Some)
        }
    }
    fn execute(&mut self, action: CompositorAction) -> Result<()>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompositorAction {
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
    CycleKeyboardLayout,
    SelectKeyboardLayout {
        index: u8,
    },
}

enum Session<'a> {
    Niri(&'a str),
    Hyprland(&'a str),
}

fn session<'a>(env: &[(&str, &'a str)]) -> Result<Session<'a>> {
    let get = |key| {
        env.iter()
            .find_map(|&(k, v)| (k == key && !v.is_empty()).then_some(v))
    };
    if let Some(socket) = get("NIRI_SOCKET") {
        return Ok(Session::Niri(socket));
    }
    if let Some(signature) = get("HYPRLAND_INSTANCE_SIGNATURE") {
        return Ok(Session::Hyprland(signature));
    }
    bail!(
        "unsupported session: expected NIRI_SOCKET or HYPRLAND_INSTANCE_SIGNATURE in the environment"
    )
}

pub fn detect_compositor(env: &[(&str, &str)]) -> Result<Box<dyn CompositorAdapter>> {
    match session(env)? {
        Session::Niri(socket) => Ok(Box::new(NiriAdapter::from_env(socket)?)),
        Session::Hyprland(signature) => Ok(Box::new(HyprlandAdapter::from_env(signature)?)),
    }
}

pub(crate) type CompositorExecutor = Box<dyn FnMut(CompositorAction) -> Result<()> + Send>;

// Only the compositor worker subscribes to events and reads the initial snapshot.
// Commands can be prepared even when the compositor socket is not ready yet.
pub(crate) fn compositor_executor(env: &[(&str, &str)]) -> Result<CompositorExecutor> {
    match session(env)? {
        Session::Niri(socket) => {
            let mut commands = Commands::niri(socket);
            Ok(Box::new(move |action| commands.execute_niri(action)))
        }
        Session::Hyprland(signature) => {
            let mut commands = Commands::hyprland(signature);
            Ok(Box::new(move |action| {
                commands.execute_hyprland(action, None)
            }))
        }
    }
}

pub(crate) type CommandEnv = Vec<(String, String)>;
type CommandRunner = Box<dyn FnMut(&str, &[String], &CommandEnv) -> Result<()> + Send>;

struct Commands {
    env: CommandEnv,
    run: CommandRunner,
}

impl Commands {
    fn niri(socket: &str) -> Self {
        Self {
            env: vec![("NIRI_SOCKET".into(), socket.into())],
            run: Box::new(default_command_runner),
        }
    }

    fn hyprland(signature: &str) -> Self {
        Self {
            env: vec![("HYPRLAND_INSTANCE_SIGNATURE".into(), signature.into())],
            run: Box::new(default_command_runner),
        }
    }
}

fn default_command_runner(program: &str, args: &[String], env: &CommandEnv) -> Result<()> {
    let status = crate::process::output(
        Command::new(program).args(args).envs(
            env.iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        ),
        crate::process::COMMAND_TIMEOUT,
        None,
    )
    .with_context(|| {
        format!(
            "failed to execute compositor command: {program} {}",
            args.join(" ")
        )
    })?;
    if !status.status.success() {
        bail!("compositor command failed: {program} {}", args.join(" "));
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NormalizedState {
    pub outputs: BTreeMap<String, RawOutput>,
    pub workspaces: BTreeMap<String, RawWorkspace>,
    pub windows: BTreeMap<String, RawWindow>,
    pub focused_output: Option<String>,
    pub keyboard_layout: KeyboardLayoutState,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StateTracker {
    pub state: NormalizedState,
    outputs_cache: Vec<OutputState>,
    focused_output_cache: Option<String>,
    keyboard_layout_cache: KeyboardLayoutState,
}

impl StateTracker {
    pub(crate) fn snapshot_updates(&mut self) -> Vec<StateUpdate> {
        let mut pending = VecDeque::new();
        // This might replace a previous connection with monitors still
        // cached by the UI. Empty outputs and absent focus are meaningful.
        self.push_diffs(&mut pending);
        if self.outputs_cache.is_empty() {
            pending.push_front(StateUpdate::Outputs(Vec::new()));
        }
        if self.focused_output_cache.is_none() {
            pending.push_back(StateUpdate::FocusedOutput(None));
        }
        pending.into_iter().collect()
    }

    pub(crate) fn push_diffs(&mut self, pending: &mut VecDeque<StateUpdate>) {
        let outputs = self.state.render_outputs();
        if outputs != self.outputs_cache {
            self.outputs_cache = outputs.clone();
            pending.push_back(StateUpdate::Outputs(outputs));
        }

        if self.state.focused_output != self.focused_output_cache {
            self.focused_output_cache = self.state.focused_output.clone();
            pending.push_back(StateUpdate::FocusedOutput(
                self.focused_output_cache.clone(),
            ));
        }

        if self.state.keyboard_layout != self.keyboard_layout_cache {
            self.keyboard_layout_cache = self.state.keyboard_layout.clone();
            pending.push_back(StateUpdate::System(SystemUpdate::KeyboardLayout(
                self.keyboard_layout_cache.clone(),
            )));
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RawOutput {
    pub name: String,
    pub last_window_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RawWorkspace {
    pub id: String,
    pub position: i64,
    pub label: String,
    pub output: String,
    pub active: bool,
    pub urgent_hint: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RawWindow {
    pub id: String,
    pub fullscreen: bool,
    pub app_id: Option<String>,
    pub title: String,
    pub workspace_id: Option<String>,
    pub urgent: bool,
}

impl NormalizedState {
    pub(crate) fn ensure_output(&mut self, output: &str) {
        self.outputs
            .entry(output.to_string())
            .or_insert_with(|| RawOutput {
                name: output.to_string(),
                ..RawOutput::default()
            });
    }

    pub(crate) fn render_outputs(&self) -> Vec<OutputState> {
        self.outputs
            .values()
            .map(|output| {
                let mut workspaces = self
                    .workspaces
                    .values()
                    .filter(|workspace| workspace.output == output.name)
                    .collect::<Vec<_>>();
                workspaces.sort_by_key(|workspace| workspace.position);
                let workspaces = workspaces
                    .into_iter()
                    .map(|workspace| WorkspaceState {
                        id: workspace.id.clone(),
                        label: workspace.label.clone(),
                        output: workspace.output.clone(),
                        active: workspace.active,
                        urgent: self.workspace_is_urgent(&workspace.id),
                        changed_at: 0,
                    })
                    .collect::<Vec<_>>();

                let focused_window = output.last_window_id.as_ref().and_then(|window_id| {
                    self.windows.get(window_id).map(|window| WindowState {
                        id: window.id.clone(),
                        app_id: window.app_id.clone(),
                        title: window.title.clone(),
                        urgent: window.urgent,
                        workspace_id: window.workspace_id.clone(),
                        changed_at: 0,
                    })
                });
                let mut windows = self
                    .windows
                    .values()
                    .filter(|window| {
                        window
                            .workspace_id
                            .as_ref()
                            .and_then(|workspace_id| self.workspaces.get(workspace_id))
                            .map(|workspace| workspace.output == output.name)
                            .unwrap_or(false)
                    })
                    .map(|window| WindowState {
                        id: window.id.clone(),
                        app_id: window.app_id.clone(),
                        title: window.title.clone(),
                        urgent: window.urgent,
                        workspace_id: window.workspace_id.clone(),
                        changed_at: 0,
                    })
                    .collect::<Vec<_>>();
                windows.sort_by(window_sort_key);

                let urgent = workspaces.iter().any(|workspace| workspace.urgent)
                    || self
                        .windows
                        .values()
                        .filter(|window| {
                            window
                                .workspace_id
                                .as_ref()
                                .and_then(|workspace_id| self.workspaces.get(workspace_id))
                                .map(|workspace| workspace.output == output.name)
                                .unwrap_or(false)
                        })
                        .any(|window| window.urgent);

                let fullscreen = self.windows.values().any(|window| {
                    window.fullscreen
                        && window
                            .workspace_id
                            .as_ref()
                            .and_then(|id| self.workspaces.get(id))
                            .is_some_and(|workspace| {
                                workspace.output == output.name && workspace.active
                            })
                });
                OutputState {
                    fullscreen,
                    name: output.name.clone(),
                    workspaces,
                    windows,
                    focused_window,
                    urgent,
                    changed_at: 0,
                }
            })
            .collect()
    }

    fn workspace_is_urgent(&self, workspace_id: &str) -> bool {
        self.workspaces
            .get(workspace_id)
            .map(|workspace| workspace.urgent_hint)
            .unwrap_or(false)
            || self
                .windows
                .values()
                .any(|window| window.workspace_id.as_deref() == Some(workspace_id) && window.urgent)
    }
}

fn window_sort_key(left: &WindowState, right: &WindowState) -> std::cmp::Ordering {
    match (&left.workspace_id, &right.workspace_id) {
        (Some(left_workspace), Some(right_workspace)) => left_workspace
            .cmp(right_workspace)
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.id.cmp(&right.id)),
        _ => left
            .title
            .cmp(&right.title)
            .then_with(|| left.id.cmp(&right.id)),
    }
}

pub(crate) fn reconnect_error(detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("compositor stream requires resync: {detail}")
}

pub(crate) fn normalize_window_id(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(hex) = trimmed.strip_prefix("0x") {
        return u64::from_str_radix(hex, 16)
            .map(|parsed| parsed.to_string())
            .unwrap_or_else(|_| trimmed.to_string());
    }
    trimmed.to_string()
}

pub(crate) enum EventRead {
    Line(usize),
    Cancelled,
}

pub(crate) trait EventReader: Send {
    fn read_line(
        &mut self,
        line: &mut String,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<EventRead>;
}

pub(crate) struct BlockingEventReader {
    reader: Box<dyn BufRead + Send>,
}

impl BlockingEventReader {
    pub(crate) fn new(reader: Box<dyn BufRead + Send>) -> Self {
        Self { reader }
    }
}

impl EventReader for BlockingEventReader {
    fn read_line(
        &mut self,
        line: &mut String,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<EventRead> {
        if cancelled.is_some_and(|cancelled| cancelled.load(Ordering::Relaxed)) {
            return Ok(EventRead::Cancelled);
        }
        self.reader.read_line(line).map(EventRead::Line)
    }
}

pub(crate) struct PollingEventReader<R> {
    reader: R,
    pending: Vec<u8>,
    poll_interval: Duration,
}

impl<R> PollingEventReader<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            pending: Vec::new(),
            poll_interval: Duration::from_millis(100),
        }
    }
}

impl<R> EventReader for PollingEventReader<R>
where
    R: Read + AsRawFd + Send,
{
    fn read_line(
        &mut self,
        line: &mut String,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<EventRead> {
        loop {
            if let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
                let bytes = self.pending.drain(..=position).collect::<Vec<_>>();
                line.push_str(&String::from_utf8_lossy(&bytes));
                return Ok(EventRead::Line(bytes.len()));
            }

            if cancelled.is_some_and(|cancelled| cancelled.load(Ordering::Relaxed)) {
                return Ok(EventRead::Cancelled);
            }

            let mut pollfd = libc::pollfd {
                fd: self.reader.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            };
            let timeout = i32::try_from(self.poll_interval.as_millis()).unwrap_or(i32::MAX);
            let polled = unsafe { libc::poll(&mut pollfd, 1, timeout) };
            if polled < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if polled == 0 {
                continue;
            }

            let mut buffer = [0_u8; 4096];
            match self.reader.read(&mut buffer) {
                Ok(0) => {
                    if self.pending.is_empty() {
                        return Ok(EventRead::Line(0));
                    }
                    let bytes = std::mem::take(&mut self.pending);
                    line.push_str(&String::from_utf8_lossy(&bytes));
                    return Ok(EventRead::Line(bytes.len()));
                }
                Ok(read) => self.pending.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn compositor_commands_need_no_listener_and_use_stable_niri_workspace_ids() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("niri.sock");
        // Neither the CLI nor an accessible compositor socket is required at startup.
        let mut execute = compositor_executor(&[
            ("NIRI_SOCKET", socket.to_str().unwrap()),
            ("HYPRLAND_INSTANCE_SIGNATURE", "ignored"),
        ])
        .unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for reply in [r#"{"Ok":"Handled"}"#, r#"{"Err":"workspace closed"}"#] {
                let (mut client, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&client).read_line(&mut line).unwrap();
                let payload: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(
                    payload["Action"]["FocusWorkspace"]["reference"],
                    serde_json::json!({"Id": 312})
                );
                writeln!(client, "{reply}").unwrap();
            }
        });
        let action = CompositorAction::SwitchWorkspace {
            output: "DP-1".into(),
            workspace: "312".into(),
        };
        execute(action.clone()).unwrap();
        assert!(
            execute(action)
                .unwrap_err()
                .to_string()
                .contains("workspace closed")
        );
        server.join().unwrap();
    }
}
