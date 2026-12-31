<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/roundhouse-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/roundhouse-light.svg">
    <img alt="Roundhouse" src="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/roundhouse-dark.svg" height="64">
  </picture>
</p>

<p align="center">
  <img src="docs/assets/hero.svg" width="100%" alt="A dark desktop under a floating Gantry bar of frosted pills, whose Roundhouse gauge shows three calm frost rings. A click on it springs the Roundhouse drawer out of it and the view rises with it: FROSTYARCH, calm, a sentence saying nothing is waiting and T3code-agents is busiest, then CPU, CPU temperature, GPU, memory, waiting and network each on a gauge with its last minute's low and high, the CPU temperature charted under them with its heads-up line, and CPU by app split into one bar. A click on Memory charts memory instead, and a click on 24h shows the last day as a band. The Network tab shows the way out from here to the router, with the internet and DNS not checked, the public IP hidden behind a button, the links, and each app's download and upload on a log scale. The Storage tab splits all local space by disk and lists each drive's temperature against its limit and its filesystems' fill. A click outside closes the drawer and the view comes back down to the bar.">
</p>

<!-- docs -->
<p align="center"><a href="https://lamproom.github.io/roundhouse/"><b>Docs</b></a>: setup, every command and every config key, on one page.</p>
<!-- /docs -->

<p align="center">
  <b>One lamp in your bar. Click it and the whole machine slides out of that icon.</b><br>
  CPU, GPU and memory pressure, every disk and network share, memory by app,<br>
  who is talking out and what is listening. For Gantry or waybar.
</p>

<p align="center">
  <a href="https://github.com/Lamproom/roundhouse/releases/latest"><img src="https://img.shields.io/github/v/release/Lamproom/roundhouse?color=88c0d0&amp;label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/status-early%20(0.15.0)-ebcb8b" alt="Early, version 0.15.0">
  <img src="https://img.shields.io/badge/Arch%20first-Linux%20%28macOS%2C%20Windows%20planned%29-a3be8c" alt="Arch first; macOS and Windows planned">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

A roundhouse is the building where a railroad brings locomotives in to inspect
and service them. Roundhouse tells you whether your machine is fit to run.

## Why

My waybar had a `group/details` drawer that slid open into network traffic,
temperature, three disk modules, memory, CPU and a public IP. Every new drive
added another module, two drives never made it in at all, and none of it
remembered anything or told me which number mattered. That drawer is what
Roundhouse replaces.

- **One lamp.** The bar shows a single dot. It turns amber or red only when
  something needs you: a filesystem filling up or turned read-only, a
  degraded array, a drive or CPU running hot, memory pressure, a process
  killed for memory, a program that crashed, a drive that says it is
  failing, a failed service, a kernel or NVIDIA driver that was
  replaced under you and waits for a reboot. The tooltip says why, and a click shows the rest. A
  two-second spike does not change it, a CPU boosting to its limit is not an
  alarm until it sits there, and a value hovering at a line does not make it
  flicker.
- **Temperatures against their limits.** What counts as hot depends on the
  part, so Roundhouse asks each one: the drive's own warning temperature,
  the CPU's TjMax, the point where the GPU slows down. Every reading shows
  next to that limit (`58 / 95°C`), green while it is well under.
- **It opens from the icon you clicked.** The drawer springs out of the bar on
  any edge, on whichever monitor you clicked.
- **It looks like the other drawers.** Roundhouse shares its colors, type
  and widgets with the other bar drawers (Switchyard, Tannoy, Timetable and
  the rest), so they read as one family.
- **No config to start.** Disks, shares, GPUs and sensors are found on their
  own. An empty config file is a working setup.

## What's in the drawer

| Tab | What it answers |
|---|---|
| **Machine** | Why is it slow right now? A sentence first ("Calm. Nothing is waiting on CPU, memory or disk. Busiest is Godot, 2.4 of 16 cores, and it yields to you."), then the vital signs, each on a gauge that runs up to the part's own limit, tinted where the lamp would turn yellow and red, with the last minute's low and high as a band: CPU, CPU temperature, GPU, memory, how much work is waiting (pressure stall, PSI), and the network against the link's speed. Click one to chart it with its high and low labelled, over the last minute, hour or day (the daemon keeps a day of each, saved across restarts). CPU by app is one bar of every core split by app, counted from each app's cgroup and hatched where the work yields (idle weight or nice, like a `lowprio` build). One click down: each core's load, each app's cap, wait and busiest commands, memory by app (40 Chrome processes read as one line, Switchyard jobs as their repo and step), audio (PipeWire's quantum, latency, DSP load and dropouts, each sound card playing or recording, MIDI devices), fans, and any program that crashed in the last day. When the CPU runs hot, the lamp's reason names the app doing most of the work. |
| **Network** | Is it the cable, the LAN or the internet? Other machines running Roundhouse (`[remote]`) light this lamp under their own name. The way out drawn as a path, here, router, internet, DNS, with how fast each answered and the lamp naming the first hop that fails (the internet and DNS checks are opt-in). VPNs: WireGuard and other tunnels with their addresses, whether each is the way out or only reaches its own networks, and their traffic, and Tailscale's state and peers when it runs. Each interface with its negotiated speed, how full it is, Wi-Fi signal, bad frames and link drops per minute; one that renegotiates below its best speed (a bad cable) is a heads-up. Apps: download left and upload right of each app's name on one log scale, counted from its TCP connections, idle apps on one line, a "Not counted" line when UDP (QUIC) carries traffic it cannot attribute, and every app's peers one click down. |
| **Ports** | What is listening, and who can reach it? Grouped by exposure: open on every interface first (a dev server open to the café Wi-Fi stands out), then one address, then this machine only. Each with its process and the directory it runs in (which repo started that `:5173`); one app's ports fold into one line. |
| **Storage** | Where did my space go? All local space as one bar split by disk, then each physical disk with its model and its temperature on a gauge up to the drive's own limit, and the filesystems on it, each filling toward the lamp's 85% and 95% lines. btrfs subvolumes and bind mounts fold into one line. Network shares are sized on a helper thread with a deadline, so a NAS that went away never stalls anything, and automount points that nobody has opened are listed without being woken. Then each drive's own health report (wear, spare blocks, media errors), how much the trash, pacman's cache and other caches hold, with buttons to look inside or clean them, and Snapper's snapshots with how full `/boot` is against the point where limine-snapper-sync drops old entries. |
| **Updates** | What would an update do, and does this machine need a reboot? (Arch and other pacman systems.) A sentence first ("73 updates, and 48 are only rebuilds. This one ends in a reboot, so let plos-origins build finish first."), then the kernel and driver, new versions with the big jumps on top, rebuilds in a fold, Arch news since your last update, config files to merge, firmware fwupd has an update for, and how old the check is. Buttons start your own update command (`topgrade` by default) in a terminal now, after the running Switchyard job or at a time you pick; the lamp lights when it stops to ask you something, a click on the lamp goes to its terminal, and the tab says how the last run ended. It counts the security fixes in the pending updates from Debian's security tracker, and the lamp turns red only when one fixes a bug on CISA's list of bugs attackers use. |

`rh doctor --audio` says whether the machine is fit to record: the CPU
governor and EPP, whether PipeWire's data thread runs realtime, your realtime
limit, kernel preemption and threaded IRQs, and USB autosuspend on each
audio interface, each with its fix.

`rh history` says what the lamp said while you were away (`--since 7d`,
`--json`); the daemon keeps every change on disk.

`rh ack` is for what you already know: `rh ack /data` (or the Ack button next
to a reason in the drawer) stops that reason lighting the lamp until it clears
or gets worse, and `--for 7d` until then. `rh unack` takes it back.

`rh updates check` is what fills the Updates tab. It asks the repositories
(`checkupdates`, from pacman-contrib), the AUR (through paru or yay) and Arch
news, downloads Debian's security tracker and CISA's list of exploited bugs
(again only when they changed) to compare here, asks fwupd for new firmware
and each drive for its health, and saves the answer; the daemon itself never
does. Run it once a day
from a timer, cron or [Switchyard](https://github.com/Lamproom/switchyard).
It exits 1 with an `error:` line when it could not ask. Packages you install
in the meantime leave the list on their own, and the reboot check needs no
timer. `rh updates` prints the tab.

`rh smart check` reads each drive's own health report through `smartctl`
(smartmontools), which on most machines only root may do. With
`smart_sudo = true` under `[health]` it uses `sudo -n`, which works where your
sudo needs no password for `smartctl`, and `rh updates check` then keeps the
reading fresh.

`rh clean` lists what the trash and the caches hold. `rh clean trash` and
`rh clean packages` (pacman's cache, keeping two versions of each package)
show what would go and ask before they delete.

`rh updates start` opens a terminal that runs `rh updates run`, which runs
your update command there and watches it: the step it is on, when it stops at
a question (the lamp lights, and clicking the lamp brings that terminal
forward), and how it ended. `--after-job` waits for the running Switchyard
job, `--at 03:00` for a time of day. `rh updates log` lists how recent runs
ended, and what each printed is kept for the last 10. A run that finished
restarts the Lamproom apps it replaced (`lamproom session reload --upgraded`).

`rh session on` starts a recording session, which lasts until `rh session
off` or a click on the session line in the drawer. While it is on, PipeWire
dropouts and loud fans light the lamp as a heads-up (outside a session a
stray xrun from a Bluetooth headset is not worth a light), and the session
itself leaves the lamp's color alone.

`rh status` prints the same thing in a terminal, and `rh status --json` gives
it to scripts and agents.

## Install

**On Arch**, add [Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds#install) to your paru config once, then:

```sh
paru -Sy --pkgbuilds && paru -S lamproom-roundhouse-bin
rh doctor
```

Roundhouse is at 0.15.0. It runs on Linux with Wayland; on macOS and Windows it
compiles, but reads nothing yet. Under Hyprland the
drawer opens at the icon you clicked; under sway and niri it opens on the
monitor you clicked, at the end of the bar that holds the module (left,
center or right in waybar's config).

**Release tarball:** each [release](https://github.com/Lamproom/roundhouse/releases)
has `rh`, `rh-board` and `roundhouse.service` for x86_64 Linux (aarch64 builds from source).
Put the binaries in `~/.local/bin`; the drawer needs `gtk4` and
`gtk4-layer-shell`.

**From source:**

```sh
# Arch: the drawer's libraries, and Rust
sudo pacman -S --needed gtk4 gtk4-layer-shell rust

git clone https://github.com/Lamproom/roundhouse
cd roundhouse
cargo build --release
install -Dm755 target/release/rh target/release/rh-board -t ~/.local/bin/
~/.local/bin/rh doctor
```

To upgrade, install the new binaries the same way. The daemon, the drawer
and the bar module notice that their binary was replaced and switch to the
new one within a few seconds; `rh restart` does it at once, and the drawer
comes back on the next click. (Coming from 0.3, stop the old daemon once
with `pkill -x rh` and restart waybar.)

NVIDIA GPUs are read through NVML, which ships with the driver. Without it the
GPU reading shows AMD cards or hides.

## Put it in your bar

**[Gantry](https://github.com/Lamproom/gantry)** needs nothing: it finds `rh`
on your `PATH` and shows Roundhouse as three rings (CPU, memory, GPU) in the
lamp's color. A click opens the drawer.

**Waybar:** in `config.jsonc`, define the module and list it where you want it:

```jsonc
"modules-right": ["custom/roundhouse", "clock"],

"custom/roundhouse": {
  "exec": "~/.local/bin/rh bar",
  "return-type": "json",
  "on-click": "~/.local/bin/rh toggle",
  "on-click-right": "~/.local/bin/rh toggle --tab storage"
}
```

Use full paths: a waybar started by systemd usually does not have
`~/.local/bin` on its `PATH`. From the Arch package, `rh` is in `/usr/bin`, so
write plain `rh bar` and `rh toggle`. `rh doctor` checks that the module is
listed and that its command exists.

**The daemon.** `rh bar` starts the daemon the first time it
runs, and the daemon starts the drawer the first time you click. To have
systemd keep the daemon running instead (then the bar, a click and `rh
restart` all start it through systemd), enable the user unit
(`systemctl --user enable --now roundhouse`). The package installs it; from
the release tarball, put `roundhouse.service` in `~/.config/systemd/user/`;
from source, copy `packaging/systemd/roundhouse.service` there and replace
`@BINDIR@` with the directory `rh` is in. systemd restarts it after a crash,
an upgrade or `rh restart`; if the bar starts a daemon first, the unit's own
start finds it running and stops without an error. The unit starts with
`graphical-session.target`, which uwsm and most desktops reach; a plain
Hyprland or sway login does not, and there the bar starting the daemon is the
simpler way.

The waybar module's class follows the lamp (`calm`, `heads-up`, `act`, `offline`), so
the bar can color it:

```css
#custom-roundhouse.calm { color: #a3be8c; }
#custom-roundhouse.heads-up { color: #ebcb8b; }
#custom-roundhouse.act { color: #bf616a; }
#custom-roundhouse.offline { color: #616e88; }
```

In the drawer, <kbd>1</kbd>-<kbd>5</kbd> or <kbd>Tab</kbd> switch tabs,
<kbd>[</kbd> and <kbd>]</kbd> switch machines (linked Switchyard peers),
<kbd>o</kbd> (or the **Ops** button) opens the full-screen **Fleet Operations
& Storage** window, and <kbd>Esc</kbd> or a click outside closes it (on
Hyprland the click still lands where you aimed it).

## Fleet Operations window and new commands

The bar lamp and 460 px drawer stay focused on fast triage. Open the full
desktop window with <kbd>o</kbd> or:

```sh
rh open [--view fleet|snapshots|storage] [--host NAME]
```

- **Fleet Maintenance**: unified view of this machine and Switchyard/TCP peers,
  preflight readiness checks (`rh preflight [--json]`), safe upgrade
  orchestration (including `lamproom session reload --upgraded --json` and
  orphan cleanup), and categorized package/firmware/kernel/NVIDIA diffs.
- **Snapshots & Rollback**: Snapper configs paired with `limine-snapper-sync`
  boot headroom, snapshot diffs, pin/unpin, baseline creation, and guarded
  pruning (`rh snapshots [list|diff|pin|unpin|prune|create]`).
- **Storage & Write-Amp**: daily SMART TBW/wear/temp history and charts
  (`rh smart history [--host NAME] [--json]`), per-cgroup/process I/O write
  attribution, and top growing directories (`rh storage [scan|growth] [--json]`).
- **Orphan cleanup**: `rh clean orphans [--window]` lists and asks before
  removing unused dependencies reported by `pacman -Qdtq`.

## Config

Everything is optional. `~/.config/roundhouse/config.toml`:

```toml
[bar]                 # icon* and namespace are for waybar; Gantry draws its own
icon = "\U000F0765"   # the dot (Nerd Font md-circle); any glyph works
icon_heads_up = "\U000F0028"  # per-state glyphs, so the lamp reads without
icon_act = "\U000F0029"       # color; set them to icon for one plain dot
icon_offline = "\U000F0766"
# icon_session = "\U000F036C" # while a recording session is on
pin = "none"          # a number beside the dot: cpu.temp, cpu, memory, gpu.temp, gpu or none
namespace = "waybar"  # the bar's layer-shell namespace

[theme]
# font = "JetBrains Mono"   # the drawer's font family

[drawer]
width = 460
max_height = 0.8     # most height, as a share of the monitor; past it the drawer scrolls
gap = 8              # pixels between the bar and the drawer
tabs = ["machine", "storage", "network", "ports", "updates"]

[storage]
hide = ["/boot"]      # mount points to leave out
caches = ["~/.cache/paru", "~/.cache/yay"]  # directories to size beside the trash
watch_growth = ["~/.t3", "~/.claude", "/scratch", "~/.cache", "~/.local/state", "/var/cache/pacman/pkg"]

[health]
# Crashes of these programs light nothing (* is anything); this is the default:
ignore_coredumps = ["/tmp/*", "/var/tmp/*", "/scratch/*", "*/target/*"]
ignore_coredump_cgroups = []  # cgroup globs whose crashes light nothing
smart_sudo = false    # true reads drive health through sudo -n smartctl

[lamp]
disk_warn = 85        # percent full
disk_act = 95
disk_ample_gb = 200   # with this much free, percent alone is not a heads-up
# Temperatures follow each part's own limit: heads-up 10°C under it, act at
# it. Set a key only to override that.
# cpu_temp_act = 90   # °C
fan_loud_rpm = 1600   # while recording, a fan this fast is a heads-up
fan_loud_pct = 60     # the same for a GPU fan, in percent
units = true          # failed systemd units are a heads-up
reboot = true         # so is a kernel or NVIDIA driver replaced while it runs
attack = 10           # seconds a temperature stays high before the lamp rises
sustain = 30          # seconds at its limit before act (CPUs boost to it)
release = 30          # seconds clear before the lamp falls

[network]
public_ip = false     # true asks two STUN servers once a minute while the drawer is open;
                      # the drawer keeps it hidden until you click "Show public IP"
stun = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"]
units = "bytes"       # or "bits": rates in Mb/s, like link speeds
internet_check = false  # true pings probe_host and looks up probe_name
probe_host = "1.1.1.1"
probe_name = "example.com"

[remote]
# switchyard = true           # watch linked Switchyard peers from yard.sock
# switchyard_socket = ""      # override the yard.sock path
# switchyard_sleeps = ["deck"] # peers that are often off: down lights nothing
# listen = "100.101.102.103"  # serve this lamp on one address (a tailnet IP); never 0.0.0.0
# token = "long-random-string"
# [[remote.hosts]]            # watch other machines' lamps
# name = "rime"
# addr = "100.64.0.5"
# token = "their-token"
# sleeps = true               # often off: not answering lights nothing

[updates]
command = "topgrade"  # what the Updates tab's buttons run, through sh -c
terminal = ""         # where: empty is $TERMINAL, else kitty, foot, alacritty...

[session]
auto = false          # a recording app starts a recording session
cards = ["Yeti X"]    # only these cards start one (empty: any, webcams too)
```

A typo costs only the key it is in: the rest of the file applies, and the
bar's tooltip, the top of the drawer and `rh doctor` say what is wrong.

The drawer's look is shared with the other bar drawers.
`~/.config/bar-anchor/style.css` restyles all of them, and
`~/.config/roundhouse/style.css` restyles Roundhouse's alone, over it;
redefining one of the `@define-color ba_*` tokens (`ba_accent`, `ba_go`,
`ba_caution`, `ba_stop` and the rest) recolors everything that uses it.
Roundhouse's own widgets are in [style.css](crates/rh-board/src/style.css).
An edit to either file shows at once, even with the drawer open.

## When something does not work

Run `rh doctor` first: it checks the config, the daemon, the bar,
the drawer and its libraries, and the sensors.

- **The waybar module does not show.** It must be listed in `modules-left`,
  `modules-center` or `modules-right`, and its `exec` must exist. A box
  instead of a dot means the bar's font has no Nerd Font glyphs: set
  `bar.icon` to `"\u25CF"`.
- **Clicking does nothing.** Run `rh toggle` in a terminal; it says why the
  drawer did not start. The daemon logs to
  `~/.local/state/roundhouse/daemon.log` and the drawer to `board.log` beside
  it.
- **It works from a terminal but not from the systemd unit.** The unit's
  environment has no display: `systemctl --user import-environment
  WAYLAND_DISPLAY`, then `rh restart`.
- **The lamp is grey (`offline`).** No daemon is running; `rh restart` starts
  one, and `daemon.log` says why the last one ended.

## Cost

The daemon reads `/proc`, `/sys` and NVML directly. The one thing it starts
programs for is the journal: once a minute a helper thread asks `journalctl`
and `coredumpctl` what was killed or crashed, about 20 ms of work. With the drawer closed it samples every 5 seconds and only what
the lamp needs; storage refreshes every 30 seconds. With the drawer open it
samples every second and adds the lists by app, every second for the tab you
are looking at and every few seconds for the rest.

## What's next

1. **Timeline:** what happened while I was away? OOM kills, thermal spikes,
   shares dropping and updates, folded into episodes. Dragging across its
   graph zooms in and filters the episodes to that stretch.
2. **Dev:** repos with unpushed work; containers.
3. **Script widgets:** any waybar custom-module script as a widget, unchanged.
4. **macOS and Windows** through a tray app.

## Development

```sh
cargo test --workspace
# A dev daemon that leaves an installed one alone:
export ROUNDHOUSE_RUNTIME_DIR=/tmp/rh-dev/run ROUNDHOUSE_STATE_DIR=/tmp/rh-dev/state
cargo run -p rh -- daemon &
cargo build -p rh-board && cargo run -p rh -- toggle
```

See [AGENTS.md](AGENTS.md) for the crate layout and [docs/design.md](docs/design.md)
for how it works.

## License

MIT
