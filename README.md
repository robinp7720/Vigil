# Vigil

A desktop bar and notification center for Hyprland and Niri. Includes workspaces,
media controls, timers, quick settings, and system status.

## Setup

Requires Rust, a C compiler, `pkg-config`, GTK 4.20+, and gtk4-layer-shell.
Install their development packages before building. The stylesheet uses Cantarell
and Symbols Nerd Font.

```sh
git clone https://github.com/robinp7720/Vigil.git
cd Vigil
cargo build --release --locked
install -Dm755 target/release/vigil ~/.local/bin/vigil
mkdir -p ~/.config/vigil
cp config.example.toml ~/.config/vigil/config.toml
curl -fL https://raw.githubusercontent.com/robinp7720/dotfiles/master/bar/style.css \
  -o ~/.config/vigil/style.css
```

Set `primary_output` in `~/.config/vigil/config.toml` to your monitor name
(`hyprctl monitors` or `niri msg outputs`). Run `~/.local/bin/vigil` from your
Wayland session, then add it to your compositor's startup configuration.
Add `~/.local/bin` to your `PATH` to use the commands below.
Vigil provides notifications, so stop any other notification daemon first.

When the optional vigil-auth Polkit agent opens a prompt, Vigil dismisses Quick
Settings on that output and shows an authentication indicator. The agent owns
`org.vigil.Auth.Output_<connector>` on the session bus while the prompt is open.
The badge only indicates activity. It receives no credentials and doesn't verify
the identity of the bus name owner.

Audio uses `wpctl` and `pactl`. Media uses `playerctl` and the session bus.
Network controls use NetworkManager. Bluetooth and power profiles use BlueZ
and power-profiles-daemon. Install `brightnessctl` for backlight controls and
[Luma](https://github.com/robinp7720/Luma) for desktop search. The optional
dotfiles calendar helper uses Python 3 and either khal or gcalcli.

## Usage

Click a status icon for its settings. Each clock opens the calendar and timers
on that display. Right-click the bell to toggle Do Not Disturb, scroll over the
speaker to change tracks or scroll over Power to switch profiles. Press Escape
or click outside Quick Settings to dismiss it.

Open Network to join, disconnect or forget Wi-Fi networks and to switch saved
VPNs. Vigil scans only while the page is open. Personal networks ask for their
password. Enterprise networks support PEAP, TTLS and EAP-PWD, with the login
server checked against the system certificates and a server name, or against a
certificate file. A new network is saved once it connects. Passwords go straight
to NetworkManager over D-Bus. Certificate logins (EAP-TLS), WEP, hidden networks
and address settings open in `nm-connection-editor` when it is installed.

Open Cast to find AirPlay, Miracast and Chromecast displays. Discovery runs only
while the page is open. The selected session runs separately in
`vigil-cast.service`. Reopen Cast to stop it. All three use a screencast
portal and the [dotfiles cast helper](https://github.com/robinp7720/dotfiles/blob/master/scripts/cast_display.sh).

- AirPlay uses `avahi-browse`, [Doubletake](https://github.com/omarroth/doubletake)
  0.7 and `pinentry-qt`. The list includes IPv4 receivers advertising screen
  mirroring. Select the **doubletake** audio output to send sound.
- Miracast and Chromecast use GNOME Network Displays 0.99. The optional local
  daemon under `~/.dotfiles/tools/network-displays/target` takes precedence
  over the packaged daemon.

Open Power to see the last hour of battery level and draw. Hover over either
graph to compare the nearest readings at the same time. Draw measures power
leaving the battery, so charging and idle periods appear as gaps. Vigil imports
available UPower history at startup for a single system battery. It keeps live
samples in memory and hides graphs with no readings.

Open AI Usage to see today's Codex and Claude Code tokens and how much of each
plan limit is left. Codex limits come from its session logs. Claude limits come
from the cache Claude Code keeps in `~/.claude.json`. Vigil runs `claude -p
/usage` to refresh it, at most every five minutes while Claude is in use and
every half hour otherwise. This uses no tokens.

```sh
vigil control-center toggle
vigil control-center open --context cast
vigil timer start 25m --label Focus
vigil media play-pause
```

The center shows actions for the displayed item. Dismissing a timer action
keeps it hidden across ticks until the timer is paused, resumed or completed.
Open Quick Settings to see other suggestions.

### Dictation

The dictation overlay shows microphone level, mute status and elapsed time
without taking keyboard focus. It stays visible alongside the volume display.
Send a newline-terminated JSON message to `$XDG_RUNTIME_DIR/vigil.sock` for
each update. Vigil receives no audio or transcript.

```json
{"type":"dictation","state":{"phase":"listening","seconds":7,"level":72,"muted":false}}
```

Use a level from 0 to 100. Set `state` to `{"phase":"transcribing"}` while
processing speech and `{"phase":"idle"}` to hide the overlay. Send updates
at least once per second. The overlay disappears after two seconds of silence
from the client.

## Configuration

Start with [config.example.toml](config.example.toml). The primary bar uses
`modules.full`. If the configured output disappears, Vigil chooses a connected
fallback and keeps it until the preferred display returns or the fallback
disconnects. The launcher stays on the left. Workspaces and the focused app
follow it. The center shows context or the focused title. The remaining status
buttons follow the order in the list. Use `critical_warning` in place of
`context` for critical alerts only.

Other displays use `modules.reduced`. They support `workspaces`, `focused_app`,
`focused_title`, `critical_warning` and `clock` in fixed positions. Remove a
module to hide it. Unsupported reduced modules produce a configuration error.

Send SIGHUP to reload the output choice, module lists, thresholds, experience,
routines, `style.css` and optional `colors.css`. Restart after changing geometry
in `[style]`, locale, freshness, retry delays, command rules or notification
settings. Other changes in the same reload apply immediately, and the log names
the sections waiting for a restart. The Zsh hook rereads changed command rules on the
next command. Start a new shell after installing an updated hook.

```sh
systemctl --user kill --kill-whom=main --signal=HUP vigil.service
systemctl --user restart vigil.service
```

Settings for one machine can live in `config.local.toml` beside the main config.
It takes precedence key by key, and lists are replaced whole. Vigil can edit it
without touching your comments in `config.toml`:

```sh
vigil config set '{"experience":{"motion":"calm"}}'
vigil config set '{"experience":{"motion":null}}'  # back to config.toml
vigil config show
vigil config reset
```

Each command prints JSON with the effective settings, the overrides and any
sections in `restart_required`. `reload_error` means the change was saved but the
running bar did not load it. Invalid changes are not saved. If the file becomes
invalid later, Vigil logs a warning and uses `config.toml` alone. Quick Settings
shows a settings button when a `shell-settings` program is installed.

The next event refreshes at most two minutes apart under the default policy.
Monthly agenda queries run only while the calendar is visible. Cached responses
retain the original fetch time. A failed refresh reports the provider error.
The `freshness` keys for compositor, network, Bluetooth, media and activity
and `retry_backoff.activity_seconds` are deprecated. Remove those keys from
older configurations. The streams report disconnects directly and activity
arrives through local commands.

`notifications.preview_seconds` limits the visible preview for ordinary
server-timed notifications. Their actions remain available in history until
the low or normal timeout expires. Explicit client timeouts, critical alerts
and persistent alerts retain their own lifetimes. Transient notifications
never enter history or unread counts.

## Testing

`cargo test --locked` covers the model and providers. The network controller also
has a test against a fake NetworkManager on a private bus, which needs
`dbus-daemon`, python-dbus and python-gobject:

```sh
cargo test --locked --test network -- --ignored
```

The following tests
create private Niri, D-Bus and state directories. Install Niri, Xvfb,
`xvfb-run`, `dbus-run-session`, `xdotool`, `grim` and `notify-send` to run them.
The second test saves synthetic screenshots in `target/desktop-test/`. Pointer
checks for the dotfiles layout run when its stylesheet and palette are present.

```sh
cargo build --release --locked
python3 tests/nested_lifecycle.py target/release/vigil
python3 tests/nested_bar.py target/release/vigil
```

## Screenshots

Example config and the stylesheet installed above, with sample status data.

![Vigil bar and quick settings](docs/screenshots/quick-settings.png)

![Vigil battery level, draw and power profiles](docs/screenshots/power.png)
