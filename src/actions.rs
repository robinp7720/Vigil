use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::{
    ActionIntent, BluetoothCommand, BluetoothControlClient, CompositorAction, CompositorAdapter,
    ControlRequest, Direction, MediaControlAction, NetworkCommand, NetworkControlClient,
    PowerProfile,
    compositor::{CompositorExecutor, compositor_executor},
    timers::TimerController,
};

/// Optional settings app from the surrounding desktop.
pub const SETTINGS_PROGRAM: &str = "shell-settings";

pub trait ActionBackend: Send {
    fn execute_compositor(&mut self, action: CompositorAction) -> Result<()>;
    fn execute_service_command(&mut self, spec: ProcessSpec) -> Result<()>;
    fn set_audio_output(&mut self, sink_name: &str) -> Result<()>;
    fn control_bluetooth(&mut self, command: BluetoothCommand) -> Result<()>;
    fn control_network(&mut self, command: NetworkCommand) -> Result<()>;
    fn launch_process(&mut self, spec: ProcessSpec) -> Result<()>;
    fn control_timer(&mut self, request: ControlRequest) -> Result<()>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl ProcessSpec {
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    fn display(&self) -> String {
        if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionResult {
    Completed,
    Failed { summary: String, detail: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionCompletion {
    pub origin: String,
    pub intent: ActionIntent,
    pub result: ActionResult,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionRequest {
    pub origin: String,
    pub intent: ActionIntent,
}

pub struct ActionRouter<B> {
    backend: B,
    power_profile: Arc<Mutex<PowerProfile>>,
}

impl<B> ActionRouter<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            power_profile: Arc::new(Mutex::new(PowerProfile::Balanced)),
        }
    }

    pub fn with_power_profile_state(self, power_profile: PowerProfile) -> Self {
        *self.power_profile.lock().unwrap() = power_profile;
        self
    }

    pub(crate) fn power_profile_state(&self) -> Arc<Mutex<PowerProfile>> {
        self.power_profile.clone()
    }
}

impl<B: ActionBackend> ActionRouter<B> {
    pub fn execute(&mut self, intent: ActionIntent) -> ActionResult {
        match self.route(intent) {
            Ok(()) => ActionResult::Completed,
            Err(error) => ActionResult::Failed {
                summary: "Action failed".to_string(),
                detail: format!("{error:#}"),
            },
        }
    }

    fn route(&mut self, intent: ActionIntent) -> Result<()> {
        match intent {
            ActionIntent::SwitchWorkspace { output, workspace } => self
                .backend
                .execute_compositor(CompositorAction::SwitchWorkspace { output, workspace }),
            ActionIntent::CycleWorkspace { output, direction } => self
                .backend
                .execute_compositor(CompositorAction::CycleWorkspace { output, direction }),
            ActionIntent::FocusWindow { output, window_id } => self
                .backend
                .execute_compositor(CompositorAction::FocusWindow { output, window_id }),
            ActionIntent::ToggleKeyboardLayout => self
                .backend
                .execute_compositor(CompositorAction::CycleKeyboardLayout),
            ActionIntent::SelectKeyboardLayout { index } => self
                .backend
                .execute_compositor(CompositorAction::SelectKeyboardLayout { index }),
            ActionIntent::OpenLauncher { output } => {
                self.backend.launch_process(luma_launcher_process(&output))
            }
            ActionIntent::OpenWindowSearch { output } => {
                self.backend.launch_process(luma_window_process(&output))
            }
            ActionIntent::OpenSettings => self
                .backend
                .launch_process(ProcessSpec::new(SETTINGS_PROGRAM, [] as [&str; 0])),
            ActionIntent::OpenContextQuery { context, output } => self
                .backend
                .launch_process(luma_context_process(context, &output)),
            ActionIntent::ControlMedia { player, action } => self
                .backend
                .execute_service_command(media_process(&player, action)),
            ActionIntent::SetVolumePercent { percent } => self
                .backend
                .execute_service_command(volume_process(percent)),
            ActionIntent::ToggleMute => self.backend.execute_service_command(mute_process()),
            ActionIntent::SetAudioOutput { sink_name } => self.backend.set_audio_output(&sink_name),
            ActionIntent::SetWifiEnabled { enabled } => {
                self.backend.execute_service_command(wifi_process(enabled))
            }
            ActionIntent::SetWifiScanning { enabled } => self
                .backend
                .control_network(NetworkCommand::SetScanning(enabled)),
            ActionIntent::JoinWifiNetwork { id, credentials } => self
                .backend
                .control_network(NetworkCommand::Join { id, credentials }),
            ActionIntent::ConnectNetwork { uuid } => {
                self.backend.control_network(NetworkCommand::Connect(uuid))
            }
            ActionIntent::DisconnectNetwork { uuid } => self
                .backend
                .control_network(NetworkCommand::Disconnect(uuid)),
            ActionIntent::CancelWifiConnection => {
                self.backend.control_network(NetworkCommand::CancelWifi)
            }
            ActionIntent::ForgetNetwork { uuid } => {
                self.backend.control_network(NetworkCommand::Forget(uuid))
            }
            ActionIntent::SetNetworkAutoconnect { uuid, enabled } => self
                .backend
                .control_network(NetworkCommand::SetAutoconnect { uuid, enabled }),
            ActionIntent::OpenNetworkEditor => self
                .backend
                .launch_process(ProcessSpec::new("nm-connection-editor", [""; 0])),
            ActionIntent::SetBluetoothPowered { powered } => self
                .backend
                .control_bluetooth(BluetoothCommand::SetPowered(powered)),
            ActionIntent::SetBluetoothDiscovery { enabled } => self
                .backend
                .control_bluetooth(BluetoothCommand::SetDiscovery(enabled)),
            ActionIntent::ConnectBluetoothDevice { address } => self
                .backend
                .control_bluetooth(BluetoothCommand::Connect(address)),
            ActionIntent::DisconnectBluetoothDevice { address } => self
                .backend
                .control_bluetooth(BluetoothCommand::Disconnect(address)),
            ActionIntent::PairBluetoothDevice { address } => self
                .backend
                .control_bluetooth(BluetoothCommand::Pair(address)),
            ActionIntent::ForgetBluetoothDevice { address } => self
                .backend
                .control_bluetooth(BluetoothCommand::Forget(address)),
            ActionIntent::RespondBluetoothPairing {
                prompt_id,
                response,
            } => self
                .backend
                .control_bluetooth(BluetoothCommand::RespondPairing {
                    prompt_id,
                    response,
                }),
            ActionIntent::CancelBluetoothPairing { address } => self
                .backend
                .control_bluetooth(BluetoothCommand::CancelPairing(address)),
            ActionIntent::SetBrightnessPercent { device, percent } => self
                .backend
                .execute_service_command(brightness_process(&device, percent)),
            ActionIntent::CyclePowerProfile { direction } => {
                let next = cycle_power_profile(&self.power_profile.lock().unwrap(), direction);
                self.backend
                    .execute_service_command(power_profile_process(&next))?;
                *self.power_profile.lock().unwrap() = next;
                Ok(())
            }
            ActionIntent::SetPowerProfile { profile } => {
                self.backend
                    .execute_service_command(power_profile_process(&profile))?;
                *self.power_profile.lock().unwrap() = profile;
                Ok(())
            }
            ActionIntent::OpenCalendar => self
                .backend
                .launch_process(ProcessSpec::new("evolution", ["-c", "calendar"])),
            ActionIntent::StartTimer {
                label,
                duration_seconds,
            } => self.backend.control_timer(ControlRequest::TimerStart {
                label,
                duration_seconds,
            }),
            ActionIntent::PauseTimer { id } => self
                .backend
                .control_timer(ControlRequest::TimerPause { id }),
            ActionIntent::ResumeTimer { id } => self
                .backend
                .control_timer(ControlRequest::TimerResume { id }),
            ActionIntent::CancelTimer { id } => self
                .backend
                .control_timer(ControlRequest::TimerCancel { id }),
            ActionIntent::SetDisplayMode { mode } => {
                let spec = display_mode_process(&mode)?;
                self.backend.execute_service_command(spec)
            }
            ActionIntent::ToggleNightLight => self
                .backend
                .execute_service_command(dotfiles_process("scripts/night_light.sh", ["toggle"])),
            ActionIntent::ReapplyTheme => self.backend.execute_service_command(ProcessSpec::new(
                "systemctl",
                ["--user", "restart", "awww-wallpaper.service"],
            )),
        }
    }
}

/// The monitor layouts `hypr/scripts/modes/` ships; anything else is refused.
pub const DISPLAY_MODES: [&str; 3] = ["default", "game", "game_external"];

fn display_mode_process(mode: &str) -> Result<ProcessSpec> {
    if !DISPLAY_MODES.contains(&mode) {
        bail!("unknown display mode: {mode}");
    }
    Ok(dotfiles_process(
        &format!("hypr/scripts/modes/{mode}.sh"),
        [] as [&str; 0],
    ))
}

fn dotfiles_process<I, S>(relative: &str, args: I) -> ProcessSpec
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let home = std::env::var("HOME").unwrap_or_default();
    ProcessSpec::new(format!("{home}/.dotfiles/{relative}"), args)
}

pub fn spawn_action_worker<B>(
    mut router: ActionRouter<B>,
    sender: Sender<ActionCompletion>,
    cancelled: std::sync::Arc<AtomicBool>,
) -> (Sender<ActionRequest>, JoinHandle<()>)
where
    B: ActionBackend + 'static,
{
    let (request_sender, request_receiver) = mpsc::channel::<ActionRequest>();
    let handle = thread::spawn(move || {
        loop {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }

            match request_receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(request) => {
                    let result = router.execute(request.intent.clone());
                    if sender
                        .send(ActionCompletion {
                            origin: request.origin,
                            intent: request.intent,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    (request_sender, handle)
}

pub struct SystemActionBackend {
    compositor: CompositorExecutor,
    timers: TimerController,
    bluetooth: BluetoothControlClient,
    network: NetworkControlClient,
    cancelled: std::sync::Arc<AtomicBool>,
}

impl SystemActionBackend {
    pub fn with_cancellation(mut self, cancelled: std::sync::Arc<AtomicBool>) -> Self {
        self.cancelled = cancelled;
        self
    }

    pub fn from_env(
        bluetooth: BluetoothControlClient,
        network: NetworkControlClient,
        timers: TimerController,
    ) -> Result<Self> {
        let env = std::env::vars().collect::<Vec<_>>();
        let env_refs = env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<Vec<_>>();

        Ok(Self {
            compositor: compositor_executor(&env_refs)?,
            timers,
            bluetooth,
            network,
            cancelled: Default::default(),
        })
    }

    pub fn from_parts(
        mut compositor: Box<dyn CompositorAdapter>,
        timers: TimerController,
        bluetooth: BluetoothControlClient,
        network: NetworkControlClient,
    ) -> Self {
        Self {
            compositor: Box::new(move |action| compositor.execute(action)),
            timers,
            bluetooth,
            network,
            cancelled: Default::default(),
        }
    }
}

impl ActionBackend for SystemActionBackend {
    fn execute_compositor(&mut self, action: CompositorAction) -> Result<()> {
        (self.compositor)(action)
    }

    fn execute_service_command(&mut self, spec: ProcessSpec) -> Result<()> {
        run_process(spec, Some(&self.cancelled))
    }

    fn set_audio_output(&mut self, sink_name: &str) -> Result<()> {
        set_audio_output(sink_name, Some(&self.cancelled))
    }

    fn control_bluetooth(&mut self, command: BluetoothCommand) -> Result<()> {
        self.bluetooth.send(command)
    }

    fn control_network(&mut self, command: NetworkCommand) -> Result<()> {
        self.network.send(command)
    }

    fn launch_process(&mut self, spec: ProcessSpec) -> Result<()> {
        spawn_process(spec)
    }

    fn control_timer(&mut self, request: ControlRequest) -> Result<()> {
        self.timers.apply(&request).map(|_| ())
    }
}

fn run_process(spec: ProcessSpec, cancelled: Option<&AtomicBool>) -> Result<()> {
    let output = crate::process::output(
        Command::new(&spec.program).args(&spec.args),
        crate::process::COMMAND_TIMEOUT,
        cancelled,
    )
    .with_context(|| format!("failed to execute {}", spec.display()))?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        bail!("{} exited with {}", spec.display(), output.status);
    }

    bail!("{} exited with {}: {stderr}", spec.display(), output.status)
}

fn spawn_process(spec: ProcessSpec) -> Result<()> {
    let spec = application_process(spec, std::env::var_os("INVOCATION_ID").is_some());
    let mut child = Command::new(&spec.program)
        .args(&spec.args)
        .spawn()
        .with_context(|| format!("failed to spawn {}", spec.display()))?;
    // A bar outlives the launchers it opens. Reap each child without blocking
    // the action worker while an application remains open.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn application_process(spec: ProcessSpec, supervised: bool) -> ProcessSpec {
    if !supervised {
        return spec;
    }
    // A separate scope inherits the live Wayland environment while keeping
    // launched applications outside vigil.service's restart/stop kill group.
    let mut args = ["--user", "--scope", "--quiet", "--collect", "--"]
        .map(str::to_string)
        .to_vec();
    args.push(spec.program);
    args.extend(spec.args);
    ProcessSpec::new("systemd-run", args)
}

fn luma_launcher_process(output: &str) -> ProcessSpec {
    ProcessSpec::new(
        "Luma",
        ["--toggle", "--output", output, "--placement", "bar-start"],
    )
}

fn luma_window_process(output: &str) -> ProcessSpec {
    ProcessSpec::new("Luma", ["--mode", "windows", "--output", output])
}

fn luma_context_process(context: crate::DesktopContext, output: &str) -> ProcessSpec {
    ProcessSpec::new(
        "Luma",
        [
            "--context",
            context.as_str(),
            "--output",
            output,
            "--placement",
            "bar",
        ],
    )
}

fn media_process(player: &str, action: MediaControlAction) -> ProcessSpec {
    let verb = match action {
        MediaControlAction::Previous => "previous",
        MediaControlAction::Next => "next",
        MediaControlAction::PlayPause => "play-pause",
    };
    ProcessSpec::new(
        "playerctl",
        [format!("--player={player}"), verb.to_string()],
    )
}

fn volume_process(percent: u8) -> ProcessSpec {
    ProcessSpec::new(
        "wpctl",
        [
            "set-volume".to_string(),
            "@DEFAULT_AUDIO_SINK@".to_string(),
            format!("{}%", percent.min(100)),
        ],
    )
}

fn mute_process() -> ProcessSpec {
    ProcessSpec::new("wpctl", ["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
}

#[derive(Debug, Deserialize)]
struct PactlSinkInput {
    index: u64,
}

fn set_audio_output(sink_name: &str, cancelled: Option<&AtomicBool>) -> Result<()> {
    run_process(default_sink_process(sink_name), cancelled)?;
    let stream_indices = read_sink_input_indices(cancelled)
        .context("output selected, but current playback streams could not be inspected")?;
    let mut failures = Vec::new();
    for index in stream_indices {
        if let Err(error) = run_process(move_sink_input_process(index, sink_name), cancelled) {
            let stream_still_exists = read_sink_input_indices(cancelled)
                .map(|current| current.contains(&index))
                .unwrap_or(true);
            if stream_still_exists {
                failures.push(format!("stream {index}: {error}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!(
            "output selected, but {} playback stream(s) could not be moved: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

fn read_sink_input_indices(cancelled: Option<&AtomicBool>) -> Result<Vec<u64>> {
    let spec = ProcessSpec::new("pactl", ["-f", "json", "list", "sink-inputs"]);
    let output = crate::process::output(
        Command::new(&spec.program).args(&spec.args),
        crate::process::COMMAND_TIMEOUT,
        cancelled,
    )
    .with_context(|| format!("failed to execute {}", spec.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("{} exited with {}: {stderr}", spec.display(), output.status);
    }
    let inputs: Vec<PactlSinkInput> = serde_json::from_slice(&output.stdout)
        .context("pactl sink-input list was not valid JSON")?;
    Ok(inputs.into_iter().map(|input| input.index).collect())
}

fn default_sink_process(sink_name: &str) -> ProcessSpec {
    ProcessSpec::new("pactl", ["set-default-sink", sink_name])
}

fn move_sink_input_process(index: u64, sink_name: &str) -> ProcessSpec {
    ProcessSpec::new(
        "pactl",
        [
            "move-sink-input".to_string(),
            index.to_string(),
            sink_name.to_string(),
        ],
    )
}

fn wifi_process(enabled: bool) -> ProcessSpec {
    ProcessSpec::new("nmcli", ["radio", "wifi", on_off(enabled)])
}

fn brightness_process(device: &str, percent: u8) -> ProcessSpec {
    ProcessSpec::new(
        "brightnessctl",
        [
            "--class=backlight".to_string(),
            "--device".to_string(),
            device.to_string(),
            "set".to_string(),
            format!("{}%", percent.min(100)),
        ],
    )
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn power_profile_process(profile: &PowerProfile) -> ProcessSpec {
    ProcessSpec::new("powerprofilesctl", ["set", power_profile_name(profile)])
}

fn power_profile_name(profile: &PowerProfile) -> &'static str {
    match profile {
        PowerProfile::Performance => "performance",
        PowerProfile::Balanced => "balanced",
        PowerProfile::PowerSaver => "power-saver",
    }
}

fn cycle_power_profile(current: &PowerProfile, direction: Direction) -> PowerProfile {
    const ORDER: [PowerProfile; 3] = [
        PowerProfile::PowerSaver,
        PowerProfile::Balanced,
        PowerProfile::Performance,
    ];

    let index = ORDER
        .iter()
        .position(|candidate| candidate == current)
        .unwrap_or(1);
    let next_index = match direction {
        Direction::Next => (index + 1) % ORDER.len(),
        Direction::Previous => (index + ORDER.len() - 1) % ORDER.len(),
    };
    ORDER[next_index].clone()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    use anyhow::{Result, anyhow};

    use crate::{
        ActionBackend, ActionCompletion, ActionIntent, ActionRequest, ActionResult, ActionRouter,
        BluetoothCommand, CompositorAction, ControlRequest, Direction, MediaControlAction,
        NetworkCommand, PowerProfile, ProcessSpec, spawn_action_worker,
    };

    use super::{default_sink_process, move_sink_input_process};

    #[test]
    fn supervised_applications_leave_the_bars_lifetime_without_shell_quoting() {
        let original =
            super::ProcessSpec::new("Luma", ["--query", "a title with spaces; $literal"]);
        assert_eq!(
            super::application_process(original.clone(), false),
            original
        );
        let scoped = super::application_process(original, true);
        assert_eq!(scoped.program, "systemd-run");
        assert_eq!(
            scoped.args,
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--",
                "Luma",
                "--query",
                "a title with spaces; $literal"
            ]
        );
    }

    #[test]
    fn workspace_click_routes_to_compositor_backend() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        let result = router.execute(ActionIntent::SwitchWorkspace {
            output: "DP-5".to_string(),
            workspace: "3".to_string(),
        });

        assert_eq!(result, ActionResult::Completed);
        assert_eq!(
            state.lock().unwrap().compositor_actions,
            vec![CompositorAction::SwitchWorkspace {
                output: "DP-5".to_string(),
                workspace: "3".to_string(),
            }]
        );
    }

    #[test]
    fn media_controls_target_the_selected_player_without_shell_expansion() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        let previous = router.execute(ActionIntent::ControlMedia {
            player: "spotify".to_string(),
            action: MediaControlAction::Previous,
        });
        let next = router.execute(ActionIntent::ControlMedia {
            player: "spotify".to_string(),
            action: MediaControlAction::Next,
        });
        let play_pause = router.execute(ActionIntent::ControlMedia {
            player: "spotify".to_string(),
            action: MediaControlAction::PlayPause,
        });

        assert_eq!(previous, ActionResult::Completed);
        assert_eq!(next, ActionResult::Completed);
        assert_eq!(play_pause, ActionResult::Completed);
        let commands = state.lock().unwrap().service_commands.clone();
        assert_eq!(
            commands,
            vec![
                ProcessSpec::new("playerctl", ["--player=spotify", "previous"]),
                ProcessSpec::new("playerctl", ["--player=spotify", "next"]),
                ProcessSpec::new("playerctl", ["--player=spotify", "play-pause"]),
            ]
        );
        assert_no_shell_expansion(&commands);
    }

    #[test]
    fn power_profile_scroll_cycles_fixed_order() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()))
            .with_power_profile_state(PowerProfile::Balanced);

        let up = router.execute(ActionIntent::CyclePowerProfile {
            direction: Direction::Next,
        });
        let down = router.execute(ActionIntent::CyclePowerProfile {
            direction: Direction::Previous,
        });

        assert_eq!(up, ActionResult::Completed);
        assert_eq!(down, ActionResult::Completed);
        let commands = state.lock().unwrap().service_commands.clone();
        assert_eq!(
            commands,
            vec![
                ProcessSpec::new("powerprofilesctl", ["set", "performance"]),
                ProcessSpec::new("powerprofilesctl", ["set", "balanced"]),
            ]
        );
        assert_no_shell_expansion(&commands);
    }

    #[test]
    fn power_profile_scroll_uses_a_late_power_snapshot() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));
        let observed = router.power_profile_state();
        *observed.lock().unwrap() = PowerProfile::PowerSaver;
        assert_eq!(
            router.execute(ActionIntent::CyclePowerProfile {
                direction: Direction::Next
            }),
            ActionResult::Completed
        );
        assert_eq!(
            state.lock().unwrap().service_commands,
            vec![ProcessSpec::new("powerprofilesctl", ["set", "balanced"])]
        );
    }

    #[test]
    fn essential_controls_use_direct_argv_and_clamp_percentages() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        let intents = [
            ActionIntent::SetVolumePercent { percent: 140 },
            ActionIntent::ToggleMute,
            ActionIntent::SetWifiEnabled { enabled: false },
            ActionIntent::SetBluetoothPowered { powered: true },
            ActionIntent::SetBrightnessPercent {
                device: "intel_backlight".to_string(),
                percent: 0,
            },
        ];

        for intent in intents {
            assert_eq!(router.execute(intent), ActionResult::Completed);
        }

        let commands = state.lock().unwrap().service_commands.clone();
        assert_eq!(
            commands,
            vec![
                ProcessSpec::new("wpctl", ["set-volume", "@DEFAULT_AUDIO_SINK@", "100%"],),
                ProcessSpec::new("wpctl", ["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]),
                ProcessSpec::new("nmcli", ["radio", "wifi", "off"]),
                ProcessSpec::new(
                    "brightnessctl",
                    [
                        "--class=backlight",
                        "--device",
                        "intel_backlight",
                        "set",
                        "0%",
                    ],
                ),
            ]
        );
        assert_no_shell_expansion(&commands);
        assert_eq!(
            state.lock().unwrap().bluetooth_commands,
            vec![BluetoothCommand::SetPowered(true)]
        );
    }

    #[test]
    fn audio_output_selection_uses_a_typed_backend_operation() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        assert_eq!(
            router.execute(ActionIntent::SetAudioOutput {
                sink_name: "bluez_output.headphones; echo unsafe".to_string(),
            }),
            ActionResult::Completed
        );
        assert_eq!(
            state.lock().unwrap().audio_outputs,
            vec!["bluez_output.headphones; echo unsafe".to_string()]
        );
        let specs = [
            default_sink_process("bluez_output.headphones; echo unsafe"),
            move_sink_input_process(42, "bluez_output.headphones; echo unsafe"),
        ];
        assert_eq!(
            specs[0],
            ProcessSpec::new(
                "pactl",
                ["set-default-sink", "bluez_output.headphones; echo unsafe"],
            )
        );
        assert_eq!(
            specs[1],
            ProcessSpec::new(
                "pactl",
                [
                    "move-sink-input",
                    "42",
                    "bluez_output.headphones; echo unsafe",
                ],
            )
        );
        assert_no_shell_expansion(&specs);
    }

    #[test]
    fn network_actions_keep_passwords_out_of_process_arguments() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));
        let credentials = crate::WifiCredentials::Password(crate::Secret::new("hunter22"));
        let uuid = "b5c6".to_string();
        for intent in [
            ActionIntent::SetWifiScanning { enabled: true },
            ActionIntent::JoinWifiNetwork {
                id: "home".into(),
                credentials: credentials.clone(),
            },
            ActionIntent::ConnectNetwork { uuid: uuid.clone() },
            ActionIntent::DisconnectNetwork { uuid: uuid.clone() },
            ActionIntent::CancelWifiConnection,
            ActionIntent::ForgetNetwork { uuid: uuid.clone() },
            ActionIntent::SetNetworkAutoconnect {
                uuid: uuid.clone(),
                enabled: false,
            },
            ActionIntent::OpenNetworkEditor,
        ] {
            assert_eq!(router.execute(intent), ActionResult::Completed);
        }
        let state = state.lock().unwrap();
        assert_eq!(
            state.network_commands,
            vec![
                NetworkCommand::SetScanning(true),
                NetworkCommand::Join {
                    id: "home".into(),
                    credentials,
                },
                NetworkCommand::Connect(uuid.clone()),
                NetworkCommand::Disconnect(uuid.clone()),
                NetworkCommand::CancelWifi,
                NetworkCommand::Forget(uuid.clone()),
                NetworkCommand::SetAutoconnect {
                    uuid,
                    enabled: false,
                },
            ]
        );
        assert!(state.service_commands.is_empty());
        assert_eq!(
            state.launched_processes,
            vec![ProcessSpec::new("nm-connection-editor", [""; 0])]
        );
    }

    #[test]
    fn bluetooth_manager_actions_use_typed_controller_commands() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));
        let address = "AA:BB:CC:DD:EE:FF".to_string();
        for intent in [
            ActionIntent::SetBluetoothDiscovery { enabled: true },
            ActionIntent::ConnectBluetoothDevice {
                address: address.clone(),
            },
            ActionIntent::DisconnectBluetoothDevice {
                address: address.clone(),
            },
            ActionIntent::PairBluetoothDevice {
                address: address.clone(),
            },
            ActionIntent::ForgetBluetoothDevice {
                address: address.clone(),
            },
            ActionIntent::RespondBluetoothPairing {
                prompt_id: 7,
                response: crate::BluetoothPairingResponse::Accept,
            },
            ActionIntent::CancelBluetoothPairing {
                address: address.clone(),
            },
        ] {
            assert_eq!(router.execute(intent), ActionResult::Completed);
        }
        assert_eq!(
            state.lock().unwrap().bluetooth_commands,
            vec![
                BluetoothCommand::SetDiscovery(true),
                BluetoothCommand::Connect(address.clone()),
                BluetoothCommand::Disconnect(address.clone()),
                BluetoothCommand::Pair(address.clone()),
                BluetoothCommand::Forget(address.clone()),
                BluetoothCommand::RespondPairing {
                    prompt_id: 7,
                    response: crate::BluetoothPairingResponse::Accept,
                },
                BluetoothCommand::CancelPairing(address),
            ]
        );
    }

    #[test]
    fn title_secondary_click_launches_luma_windows_query() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        let result = router.execute(ActionIntent::OpenWindowSearch {
            output: "DP-5".to_string(),
        });

        assert_eq!(result, ActionResult::Completed);
        let processes = state.lock().unwrap().launched_processes.clone();
        assert_eq!(
            processes,
            vec![ProcessSpec::new(
                "Luma",
                ["--mode", "windows", "--output", "DP-5"],
            )]
        );
        assert_no_shell_expansion(&processes);
    }

    #[test]
    fn calendar_handoff_launches_evolution_calendar_view() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        assert_eq!(
            router.execute(ActionIntent::OpenCalendar),
            ActionResult::Completed
        );
        let processes = state.lock().unwrap().launched_processes.clone();
        assert_eq!(
            processes,
            vec![ProcessSpec::new("evolution", ["-c", "calendar"])]
        );
        assert_no_shell_expansion(&processes);
    }

    #[test]
    fn desktop_mode_actions_run_the_shared_scripts() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        assert_eq!(
            router.execute(ActionIntent::SetDisplayMode {
                mode: "game".to_string()
            }),
            ActionResult::Completed
        );
        assert_eq!(
            router.execute(ActionIntent::ToggleNightLight),
            ActionResult::Completed
        );
        assert_eq!(
            router.execute(ActionIntent::ReapplyTheme),
            ActionResult::Completed
        );
        assert!(matches!(
            router.execute(ActionIntent::SetDisplayMode {
                mode: "../../evil".to_string()
            }),
            ActionResult::Failed { .. }
        ));

        let commands = state.lock().unwrap().service_commands.clone();
        assert!(
            commands[0]
                .program
                .ends_with("/.dotfiles/hypr/scripts/modes/game.sh")
        );
        assert!(
            commands[1]
                .program
                .ends_with("/.dotfiles/scripts/night_light.sh")
        );
        assert_eq!(commands[1].args, vec!["toggle"]);
        assert_eq!(
            commands[2],
            ProcessSpec::new("systemctl", ["--user", "restart", "awww-wallpaper.service"])
        );
        assert_eq!(commands.len(), 3);
    }

    #[test]
    fn launcher_button_opens_luma_under_the_button() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        let result = router.execute(ActionIntent::OpenLauncher {
            output: "DP-3".to_string(),
        });

        assert_eq!(result, ActionResult::Completed);
        let processes = state.lock().unwrap().launched_processes.clone();
        assert_eq!(
            processes,
            vec![ProcessSpec::new(
                "Luma",
                ["--toggle", "--output", "DP-3", "--placement", "bar-start"],
            )]
        );
        assert_no_shell_expansion(&processes);
    }

    #[test]
    fn context_secondary_click_launches_card_query() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        let result = router.execute(ActionIntent::OpenContextQuery {
            context: crate::DesktopContext::Power,
            output: "DP-5".to_string(),
        });

        assert_eq!(result, ActionResult::Completed);
        let processes = state.lock().unwrap().launched_processes.clone();
        assert_eq!(
            processes,
            vec![ProcessSpec::new(
                "Luma",
                [
                    "--context",
                    "power",
                    "--output",
                    "DP-5",
                    "--placement",
                    "bar",
                ],
            )]
        );
        assert_no_shell_expansion(&processes);
    }

    #[test]
    fn timer_actions_use_typed_control_requests() {
        let state = SpyState::default_shared();
        let mut router = ActionRouter::new(SpyBackend::new(state.clone()));

        assert_eq!(
            router.execute(ActionIntent::StartTimer {
                label: "Focus".to_string(),
                duration_seconds: 1500,
            }),
            ActionResult::Completed
        );
        assert_eq!(
            router.execute(ActionIntent::PauseTimer {
                id: "timer-1".to_string(),
            }),
            ActionResult::Completed
        );
        assert_eq!(
            router.execute(ActionIntent::ResumeTimer {
                id: "timer-1".to_string(),
            }),
            ActionResult::Completed
        );
        assert_eq!(
            router.execute(ActionIntent::CancelTimer {
                id: "timer-1".to_string(),
            }),
            ActionResult::Completed
        );

        assert_eq!(
            state.lock().unwrap().timer_requests,
            vec![
                ControlRequest::TimerStart {
                    label: "Focus".to_string(),
                    duration_seconds: 1500,
                },
                ControlRequest::TimerPause {
                    id: "timer-1".to_string(),
                },
                ControlRequest::TimerResume {
                    id: "timer-1".to_string(),
                },
                ControlRequest::TimerCancel {
                    id: "timer-1".to_string(),
                },
            ]
        );
    }

    #[test]
    fn backend_failures_return_failed_result_for_popovers() {
        let state = SpyState::default_shared();
        state.lock().unwrap().launch_error = Some("launcher missing".to_string());
        let mut router = ActionRouter::new(SpyBackend::new(state));

        let result = router.execute(ActionIntent::OpenWindowSearch {
            output: "DP-5".to_string(),
        });

        assert_eq!(
            result,
            ActionResult::Failed {
                summary: "Action failed".to_string(),
                detail: "launcher missing".to_string(),
            }
        );
    }

    #[test]
    fn threaded_worker_preserves_power_profile_state_across_requests() {
        let state = SpyState::default_shared();
        let router = ActionRouter::new(SpyBackend::new(state.clone()))
            .with_power_profile_state(PowerProfile::Balanced);
        let (completion_tx, completion_rx) = mpsc::channel();
        let (request_tx, handle) =
            spawn_action_worker(router, completion_tx, Arc::new(AtomicBool::new(false)));

        request_tx
            .send(ActionRequest {
                origin: "power-popover-1".to_string(),
                intent: ActionIntent::CyclePowerProfile {
                    direction: Direction::Next,
                },
            })
            .unwrap();
        request_tx
            .send(ActionRequest {
                origin: "power-popover-2".to_string(),
                intent: ActionIntent::CyclePowerProfile {
                    direction: Direction::Next,
                },
            })
            .unwrap();

        let first = completion_rx.recv().unwrap();
        let second = completion_rx.recv().unwrap();
        drop(request_tx);
        handle.join().unwrap();

        assert_eq!(first.result, ActionResult::Completed);
        assert_eq!(second.result, ActionResult::Completed);
        assert_eq!(
            state.lock().unwrap().service_commands,
            vec![
                ProcessSpec::new("powerprofilesctl", ["set", "performance"]),
                ProcessSpec::new("powerprofilesctl", ["set", "power-saver"]),
            ]
        );
    }

    #[test]
    fn threaded_worker_completion_carries_caller_supplied_origin() {
        let state = SpyState::default_shared();
        let router = ActionRouter::new(SpyBackend::new(state));
        let (completion_tx, completion_rx) = mpsc::channel();
        let (request_tx, handle) =
            spawn_action_worker(router, completion_tx, Arc::new(AtomicBool::new(false)));

        request_tx
            .send(ActionRequest {
                origin: "context-popover:42".to_string(),
                intent: ActionIntent::OpenContextQuery {
                    context: crate::DesktopContext::Power,
                    output: "DP-5".to_string(),
                },
            })
            .unwrap();

        let completion = completion_rx.recv().unwrap();
        drop(request_tx);
        handle.join().unwrap();

        assert_eq!(
            completion,
            ActionCompletion {
                origin: "context-popover:42".to_string(),
                intent: ActionIntent::OpenContextQuery {
                    context: crate::DesktopContext::Power,
                    output: "DP-5".to_string(),
                },
                result: ActionResult::Completed,
            }
        );
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct SpyState {
        compositor_actions: Vec<CompositorAction>,
        service_commands: Vec<ProcessSpec>,
        audio_outputs: Vec<String>,
        bluetooth_commands: Vec<BluetoothCommand>,
        network_commands: Vec<NetworkCommand>,
        launched_processes: Vec<ProcessSpec>,
        timer_requests: Vec<ControlRequest>,
        launch_error: Option<String>,
    }

    impl SpyState {
        fn default_shared() -> Arc<Mutex<Self>> {
            Arc::new(Mutex::new(Self::default()))
        }
    }

    struct SpyBackend {
        state: Arc<Mutex<SpyState>>,
    }

    impl SpyBackend {
        fn new(state: Arc<Mutex<SpyState>>) -> Self {
            Self { state }
        }
    }

    impl ActionBackend for SpyBackend {
        fn execute_compositor(&mut self, action: CompositorAction) -> Result<()> {
            self.state.lock().unwrap().compositor_actions.push(action);
            Ok(())
        }

        fn execute_service_command(&mut self, spec: ProcessSpec) -> Result<()> {
            self.state.lock().unwrap().service_commands.push(spec);
            Ok(())
        }

        fn set_audio_output(&mut self, sink_name: &str) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .audio_outputs
                .push(sink_name.to_string());
            Ok(())
        }

        fn control_bluetooth(&mut self, command: BluetoothCommand) -> Result<()> {
            self.state.lock().unwrap().bluetooth_commands.push(command);
            Ok(())
        }

        fn control_network(&mut self, command: NetworkCommand) -> Result<()> {
            self.state.lock().unwrap().network_commands.push(command);
            Ok(())
        }

        fn launch_process(&mut self, spec: ProcessSpec) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            state.launched_processes.push(spec);
            if let Some(message) = state.launch_error.clone() {
                return Err(anyhow!(message));
            }
            Ok(())
        }

        fn control_timer(&mut self, request: ControlRequest) -> Result<()> {
            self.state.lock().unwrap().timer_requests.push(request);
            Ok(())
        }
    }

    fn assert_no_shell_expansion(specs: &[ProcessSpec]) {
        for spec in specs {
            assert_ne!(spec.program, "sh");
            assert_ne!(spec.program, "/bin/sh");
            assert_ne!(spec.program, "bash");
            assert_ne!(spec.program, "/bin/bash");
        }
    }
}
