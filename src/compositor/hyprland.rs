use std::collections::VecDeque;
use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::swipe::{SwipeFeed, parse_hyprland_swipe};
use crate::{KeyboardLayoutOption, KeyboardLayoutState, StateUpdate};

use super::{
    BlockingEventReader, CommandEnv, Commands, CompositorAction, CompositorAdapter, EventRead,
    EventReader, NormalizedState, PollingEventReader, RawWindow, StateTracker, reconnect_error,
};

pub struct HyprlandAdapter {
    tracker: StateTracker,
    events: Box<dyn EventReader>,
    pending: VecDeque<StateUpdate>,
    commands: Commands,
    active_keyboard: Option<String>,
}

impl HyprlandAdapter {
    pub fn from_env(signature: &str) -> Result<Self> {
        let commands = Commands::hyprland(signature);
        // Queue events during discovery so a hotplug cannot fall between
        // the initial monitor query and the event subscription.
        let socket_path = std::env::var("XDG_RUNTIME_DIR")
            .map(|runtime| format!("{runtime}/hypr/{signature}/.socket2.sock"))
            .context("XDG_RUNTIME_DIR is not set for Hyprland")?;
        let stream = UnixStream::connect(&socket_path)
            .with_context(|| format!("failed to connect to Hyprland event socket {socket_path}"))?;

        let snapshot = HyprSnapshotBundle {
            monitors: read_hyprctl_json("monitors", &commands.env)?,
            workspaces: read_hyprctl_json("workspaces", &commands.env)?,
            clients: read_hyprctl_json("clients", &commands.env)?,
            devices: read_hyprctl_json("devices", &commands.env)?,
        };
        Self::from_sources(
            snapshot,
            Box::new(PollingEventReader::new(stream)),
            commands,
        )
    }

    pub fn new_for_test<F>(snapshot_json: &str, events: &str, command_runner: F) -> Self
    where
        F: FnMut(&str, &[String], &CommandEnv) -> Result<()> + Send + 'static,
    {
        let snapshot: HyprSnapshotBundle =
            serde_json::from_str(snapshot_json).expect("parse Hyprland fixture snapshot");
        Self::from_sources(
            snapshot,
            Box::new(BlockingEventReader::new(Box::new(Cursor::new(
                events.as_bytes().to_vec(),
            )))),
            Commands {
                env: Vec::new(),
                run: Box::new(command_runner),
            },
        )
        .expect("build Hyprland fixture adapter")
    }

    fn from_sources(
        snapshot: HyprSnapshotBundle,
        events: Box<dyn EventReader>,
        commands: Commands,
    ) -> Result<Self> {
        let mut tracker = StateTracker::default();
        let active_keyboard = apply_snapshot(&mut tracker.state, snapshot)?;
        Ok(Self {
            tracker,
            events,
            pending: VecDeque::new(),
            commands,
            active_keyboard,
        })
    }
}

impl CompositorAdapter for HyprlandAdapter {
    fn initial_snapshot(&mut self) -> Result<Vec<StateUpdate>> {
        Ok(self.tracker.snapshot_updates())
    }

    fn next_update(&mut self) -> Result<StateUpdate> {
        self.next_update_inner(None)?
            .ok_or_else(|| reconnect_error("Hyprland event stream cancelled"))
    }

    fn next_update_interruptibly(&mut self, cancelled: &AtomicBool) -> Result<Option<StateUpdate>> {
        self.next_update_inner(Some(cancelled))
    }

    fn execute(&mut self, action: CompositorAction) -> Result<()> {
        self.commands
            .execute_hyprland(action, self.active_keyboard.as_deref())
    }
}

impl Commands {
    pub(super) fn execute_hyprland(
        &mut self,
        action: CompositorAction,
        active_keyboard: Option<&str>,
    ) -> Result<()> {
        match action {
            CompositorAction::SwitchWorkspace { output, workspace } => {
                (self.run)(
                    "hyprctl",
                    &[
                        "dispatch".to_string(),
                        format!("hl.dsp.focus({{ monitor = {output:?} }})"),
                    ],
                    &self.env,
                )?;
                (self.run)(
                    "hyprctl",
                    &[
                        "dispatch".to_string(),
                        format!("hl.dsp.focus({{ workspace = {workspace:?} }})"),
                    ],
                    &self.env,
                )?;
            }
            CompositorAction::CycleWorkspace { output, direction } => {
                (self.run)(
                    "hyprctl",
                    &[
                        "dispatch".to_string(),
                        format!("hl.dsp.focus({{ monitor = {output:?} }})"),
                    ],
                    &self.env,
                )?;
                let step = match direction {
                    crate::Direction::Previous => "e-1",
                    crate::Direction::Next => "e+1",
                };
                (self.run)(
                    "hyprctl",
                    &[
                        "dispatch".to_string(),
                        format!("hl.dsp.focus({{ workspace = {step:?} }})"),
                    ],
                    &self.env,
                )?;
            }
            CompositorAction::FocusWindow { window_id, .. } => {
                let window = if window_id.starts_with("address:") {
                    window_id
                } else {
                    format!("address:{window_id}")
                };
                (self.run)(
                    "hyprctl",
                    &[
                        "dispatch".to_string(),
                        format!("hl.dsp.focus({{ window = {window:?} }})"),
                    ],
                    &self.env,
                )?;
            }
            CompositorAction::CycleKeyboardLayout
            | CompositorAction::SelectKeyboardLayout { .. } => {
                // The command-only backend needs no device query at startup.
                let keyboard = match active_keyboard {
                    Some(keyboard) => keyboard.to_owned(),
                    None => {
                        main_keyboard(read_hyprctl_json("devices", &self.env)?)
                            .context("cannot switch Hyprland layout without a keyboard device")?
                            .name
                    }
                };
                let layout = match action {
                    CompositorAction::SelectKeyboardLayout { index } => index.to_string(),
                    _ => "next".to_string(),
                };
                (self.run)(
                    "hyprctl",
                    &["switchxkblayout".to_string(), keyboard, layout],
                    &self.env,
                )?;
            }
        }

        Ok(())
    }
}

impl HyprlandAdapter {
    fn next_update_inner(&mut self, cancelled: Option<&AtomicBool>) -> Result<Option<StateUpdate>> {
        loop {
            if let Some(update) = self.pending.pop_front() {
                return Ok(Some(update));
            }

            let mut line = String::new();
            let read = self
                .events
                .read_line(&mut line, cancelled)
                .map_err(reconnect_error)?;
            if matches!(read, EventRead::Cancelled) {
                return Ok(None);
            }
            let EventRead::Line(read) = read else {
                unreachable!();
            };
            if read == 0 {
                bail!(reconnect_error("Hyprland event stream reached EOF"));
            }

            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                continue;
            }

            if let Some((event, payload)) = trimmed.split_once(">>") {
                if let Some(swipe) = parse_hyprland_swipe(event, payload) {
                    SwipeFeed::global().apply(swipe);
                    continue;
                }
                if topology_changed(&self.tracker.state, event, payload) {
                    let monitors = read_hyprctl_json("monitors", &self.commands.env)
                        .map_err(reconnect_error)?;
                    let workspaces = read_hyprctl_json("workspaces", &self.commands.env)
                        .map_err(reconnect_error)?;
                    apply_topology(&mut self.tracker.state, monitors, workspaces);
                }
                // The fullscreen event has no window address. Refresh authoritative client
                // state instead of guessing from focus (or treating repeated events as toggles).
                if matches!(event, "fullscreen" | "openwindow" | "closewindow") {
                    let clients = read_hyprctl_json("clients", &self.commands.env)
                        .map_err(reconnect_error)?;
                    apply_clients(&mut self.tracker.state, clients);
                }
            }
            apply_event(
                &mut self.tracker.state,
                &mut self.pending,
                &mut self.active_keyboard,
                trimmed,
            )?;
            self.tracker.push_diffs(&mut self.pending);
        }
    }
}

#[derive(Deserialize)]
struct HyprSnapshotBundle {
    monitors: Vec<HyprMonitor>,
    workspaces: Vec<HyprWorkspace>,
    clients: Vec<HyprClient>,
    devices: HyprDevices,
}

#[derive(Deserialize)]
struct HyprMonitor {
    name: String,
    focused: bool,
    #[serde(rename = "activeWorkspace")]
    active_workspace: HyprWorkspaceRef,
    #[serde(rename = "lastWindow")]
    last_window: Option<String>,
}

#[derive(Deserialize)]
struct HyprWorkspace {
    id: i64,
    name: String,
    monitor: String,
}

#[derive(Deserialize)]
struct HyprWorkspaceRef {
    id: i64,
}

#[derive(Deserialize)]
struct HyprClient {
    address: String,
    workspace: HyprClientWorkspace,
    class: Option<String>,
    title: Option<String>,
    #[serde(default)]
    urgent: bool,
    #[serde(default = "default_true")]
    mapped: bool,
    #[serde(default)]
    fullscreen: u8,
}

#[derive(Deserialize)]
struct HyprClientWorkspace {
    id: i64,
}

#[derive(Deserialize)]
struct HyprDevices {
    keyboards: Vec<HyprKeyboard>,
}

#[derive(Deserialize)]
struct HyprKeyboard {
    name: String,
    #[serde(default)]
    layout: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    active_layout_index: usize,
    active_keymap: Option<String>,
    #[serde(default)]
    main: bool,
}

fn default_true() -> bool {
    true
}

fn apply_snapshot(
    state: &mut NormalizedState,
    snapshot: HyprSnapshotBundle,
) -> Result<Option<String>> {
    apply_topology(state, snapshot.monitors, snapshot.workspaces);
    apply_clients(state, snapshot.clients);
    let keyboard = main_keyboard(snapshot.devices);
    if let Some(keyboard) = keyboard.as_ref() {
        state.keyboard_layout = keyboard_layout_state(keyboard);
    }
    Ok(keyboard.map(|keyboard| keyboard.name))
}

fn main_keyboard(devices: HyprDevices) -> Option<HyprKeyboard> {
    let mut keyboards = devices.keyboards;
    keyboards
        .iter()
        .position(|keyboard| keyboard.main)
        .map(|index| keyboards.remove(index))
        .or_else(|| keyboards.into_iter().next())
}

// Hyprland emits legacy and v2 variants for one operation. Check the latest
// authoritative assignment so that a burst of moves costs a single refresh.
fn topology_changed(state: &NormalizedState, event: &str, payload: &str) -> bool {
    match event {
        "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" => {
            let name = if event.ends_with("v2") {
                payload.split(',').nth(1).unwrap_or(payload)
            } else {
                payload
            };
            if event.starts_with("monitorremoved") {
                state.outputs.contains_key(name)
            } else {
                !state.outputs.contains_key(name)
                    || !state
                        .workspaces
                        .values()
                        .any(|workspace| workspace.output == name)
            }
        }
        "moveworkspace" | "moveworkspacev2" => {
            let Some((workspace, output)) = payload.rsplit_once(',') else {
                return true;
            };
            let current = if event.ends_with("v2") {
                state
                    .workspaces
                    .get(workspace.split(',').next().unwrap_or_default())
            } else {
                state
                    .workspaces
                    .values()
                    .find(|candidate| candidate.label == workspace)
            };
            current.is_none_or(|current| current.output != output)
        }
        _ => false,
    }
}

fn apply_topology(
    state: &mut NormalizedState,
    monitors: Vec<HyprMonitor>,
    workspaces: Vec<HyprWorkspace>,
) {
    state.outputs.clear();
    state.workspaces.clear();
    state.focused_output = None;
    let mut workspace_to_output = std::collections::BTreeMap::new();

    for monitor in monitors {
        state.ensure_output(&monitor.name);
        if let Some(output) = state.outputs.get_mut(&monitor.name) {
            output.last_window_id = monitor
                .last_window
                .filter(|value| !value.trim().is_empty())
                .map(|value| super::normalize_window_id(&value));
        }
        if monitor.focused {
            state.focused_output = Some(monitor.name.clone());
        }
        workspace_to_output.insert(
            monitor.active_workspace.id.to_string(),
            monitor.name.clone(),
        );
    }

    for workspace in workspaces {
        // The two queries can straddle a disconnect. A stale workspace
        // must never recreate an output absent from the monitor list.
        if !state.outputs.contains_key(&workspace.monitor) {
            continue;
        }
        state.workspaces.insert(
            workspace.id.to_string(),
            super::RawWorkspace {
                id: workspace.id.to_string(),
                position: workspace.id,
                label: workspace.name,
                output: workspace.monitor.clone(),
                active: workspace_to_output
                    .get(&workspace.id.to_string())
                    .map(|output| output == &workspace.monitor)
                    .unwrap_or(false),
                urgent_hint: false,
            },
        );
    }
}

fn apply_clients(state: &mut NormalizedState, clients: Vec<HyprClient>) {
    state.windows.clear();
    for client in clients.into_iter().filter(|client| client.mapped) {
        let window_id = super::normalize_window_id(&client.address);
        state.windows.insert(
            window_id.clone(),
            RawWindow {
                id: window_id,
                fullscreen: client.fullscreen & 2 != 0,
                app_id: client.class,
                title: client.title.unwrap_or_default(),
                workspace_id: Some(client.workspace.id.to_string()),
                urgent: client.urgent,
            },
        );
    }
}

fn keyboard_layout_state(keyboard: &HyprKeyboard) -> KeyboardLayoutState {
    let layouts = split_layout_slots(keyboard.layout.as_deref());
    let variants = split_layout_slots(keyboard.variant.as_deref());
    let options = layouts
        .iter()
        .enumerate()
        .filter_map(|(index, layout)| {
            let index = u8::try_from(index).ok()?;
            let variant = variants
                .get(index as usize)
                .filter(|value| !value.is_empty());
            Some(KeyboardLayoutOption {
                index,
                name: friendly_layout_name(layout, variant.map(String::as_str)),
                layout: (!layout.is_empty()).then(|| layout.clone()),
                variant: variant.cloned(),
            })
        })
        .collect::<Vec<_>>();
    let current_index = u8::try_from(keyboard.active_layout_index)
        .ok()
        .filter(|index| options.iter().any(|option| option.index == *index));

    KeyboardLayoutState {
        current_index,
        current_name: keyboard.active_keymap.clone(),
        layouts: options,
    }
}

fn split_layout_slots(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(|part| part.trim().to_string())
        .collect()
}

fn friendly_layout_name(layout: &str, variant: Option<&str>) -> String {
    match (
        layout.to_ascii_lowercase().as_str(),
        variant.map(str::to_ascii_lowercase),
    ) {
        ("us", None) => "English (US)".to_string(),
        ("us", Some(variant)) if variant == "dvorak" => "English (Dvorak)".to_string(),
        ("de", Some(variant)) if variant == "koy" => "German (KOY)".to_string(),
        (_, Some(variant)) => format!("{} ({})", layout.to_ascii_uppercase(), variant),
        _ => layout.to_ascii_uppercase(),
    }
}

fn layout_index_for_name(state: &KeyboardLayoutState, name: &str) -> Option<u8> {
    let normalized = name.to_ascii_lowercase();
    state.layouts.iter().find_map(|option| {
        if option.name.eq_ignore_ascii_case(name) {
            return Some(option.index);
        }
        let variant_matches = option
            .variant
            .as_deref()
            .is_some_and(|variant| normalized.contains(&variant.to_ascii_lowercase()));
        let standard_us = option.layout.as_deref() == Some("us")
            && option.variant.is_none()
            && (normalized.contains("english (us)") || normalized == "us");
        let layout_matches = option.variant.is_none()
            && option
                .layout
                .as_deref()
                .is_some_and(|layout| normalized == layout.to_ascii_lowercase());
        (variant_matches || standard_us || layout_matches).then_some(option.index)
    })
}

fn apply_event(
    state: &mut NormalizedState,
    _pending: &mut VecDeque<StateUpdate>,
    active_keyboard: &mut Option<String>,
    line: &str,
) -> Result<()> {
    let Some((event, payload)) = line.split_once(">>") else {
        bail!(reconnect_error(format!(
            "malformed Hyprland event line: {line}"
        )));
    };

    match event {
        "focusedmonv2" => {
            let mut parts = payload.splitn(2, ',');
            let output = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("focusedmonv2 missing output"))?;
            let workspace_id = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("focusedmonv2 missing workspace id"))?;
            state.ensure_output(output);
            state.focused_output = Some(output.to_string());
            for workspace in state.workspaces.values_mut() {
                if workspace.output == output {
                    workspace.active = workspace.id == workspace_id;
                }
            }
        }
        "activewindowv2" => {
            let Some(output) = state.focused_output.clone() else {
                return Ok(());
            };
            let window_id = if payload.trim().is_empty() {
                None
            } else {
                Some(super::normalize_window_id(payload))
            };
            let Some(raw_output) = state.outputs.get_mut(&output) else {
                return Ok(());
            };
            raw_output.last_window_id = window_id.clone();
            if let Some(window_id) = window_id
                && let Some(window) = state.windows.get_mut(&window_id)
            {
                window.urgent = false;
            }
        }
        "windowtitlev2" => {
            let mut parts = payload.splitn(2, ',');
            let address = parts
                .next()
                .ok_or_else(|| reconnect_error("windowtitlev2 missing window address"))?;
            let title = parts
                .next()
                .ok_or_else(|| reconnect_error("windowtitlev2 missing window title"))?;
            let window_id = super::normalize_window_id(address);
            let window = state
                .windows
                .entry(window_id.clone())
                .or_insert_with(|| RawWindow {
                    id: window_id,
                    ..RawWindow::default()
                });
            window.title = title.to_string();
        }
        "movewindowv2" => {
            let mut parts = payload.splitn(3, ',');
            let address = parts
                .next()
                .ok_or_else(|| reconnect_error("movewindowv2 missing window address"))?;
            let workspace_id = parts
                .next()
                .ok_or_else(|| reconnect_error("movewindowv2 missing workspace id"))?;
            let window_id = super::normalize_window_id(address);
            let window = state
                .windows
                .entry(window_id.clone())
                .or_insert_with(|| RawWindow {
                    id: window_id,
                    ..RawWindow::default()
                });
            window.workspace_id = Some(workspace_id.to_string());
        }
        "urgent" => {
            let window_id = super::normalize_window_id(payload);
            if let Some(window) = state.windows.get_mut(&window_id) {
                window.urgent = true;
            }
        }
        "activelayout" => {
            let mut parts = payload.splitn(2, ',');
            let keyboard = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("activelayout missing keyboard name"))?;
            let layout = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("activelayout missing layout name"))?;
            if active_keyboard
                .as_deref()
                .is_some_and(|active| active != keyboard)
            {
                return Ok(());
            }
            if active_keyboard.is_none() {
                *active_keyboard = Some(keyboard.to_string());
            }
            state.keyboard_layout.current_index =
                layout_index_for_name(&state.keyboard_layout, layout);
            state.keyboard_layout.current_name = Some(layout.to_string());
        }
        "createworkspacev2" => {
            let mut parts = payload.splitn(2, ',');
            let workspace_id = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("createworkspacev2 missing workspace id"))?;
            let name = parts
                .next()
                .filter(|value| !value.is_empty())
                .unwrap_or(workspace_id);
            if state.workspaces.contains_key(workspace_id) {
                return Ok(());
            }
            let output = state.focused_output.clone().unwrap_or_default();
            state.workspaces.insert(
                workspace_id.to_string(),
                super::RawWorkspace {
                    id: workspace_id.to_string(),
                    position: workspace_id.parse().map_err(reconnect_error)?,
                    label: name.to_string(),
                    output,
                    active: false,
                    urgent_hint: false,
                },
            );
        }
        "destroyworkspacev2" => {
            let workspace_id = payload
                .split(',')
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("destroyworkspacev2 missing workspace id"))?;
            state.workspaces.remove(workspace_id);
        }
        "workspacev2" => {
            let mut parts = payload.splitn(2, ',');
            let workspace_id = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| reconnect_error("workspacev2 missing workspace id"))?;
            if let Some(target_output) = state
                .workspaces
                .get(workspace_id)
                .map(|workspace| workspace.output.clone())
            {
                for workspace in state.workspaces.values_mut() {
                    if workspace.output == target_output {
                        workspace.active = workspace.id == workspace_id;
                    }
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn read_hyprctl_json<T>(command: &str, env: &CommandEnv) -> Result<T>
where
    T: for<'de> Deserialize<'de>,
{
    let output = crate::process::output(
        Command::new("hyprctl")
            .arg("-j")
            .arg(command)
            .envs(env.iter().map(|(key, value)| (key, value))),
        crate::process::COMMAND_TIMEOUT,
        None,
    )
    .with_context(|| format!("failed to execute hyprctl -j {command}"))?;
    if !output.status.success() {
        bail!(
            "hyprctl -j {command} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8(output.stdout).context("hyprctl JSON output was not UTF-8")?;
    serde_json::from_str(&stdout)
        .with_context(|| format!("failed to parse hyprctl -j {command} output"))
}
