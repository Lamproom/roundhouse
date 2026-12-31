# Roundhouse design

Roundhouse is a system drawer for a Wayland desktop. The bar shows one lamp;
clicking it opens a panel that springs out of that icon and shows what the
machine is doing. This document is the reference for how it works and why.
The README is the tour; this is the spec.

## Goals

1. **One lamp.** The bar module is a single dot (and a pinned number only
   if you ask for one). Its color says whether anything needs you; the
   tooltip and the drawer say why. Each state has its own glyph
   (`bar.icon_heads_up`, `icon_act`, `icon_offline`, and `icon_session` if
   you set one), so the lamp also reads without color.
2. **Answers, not numbers.** Each tab answers one question ("why is it
   slow?", "where did my space go?"). Raw counters are there to back the
   answer up.
3. **Zero setup.** Disks, shares, sensors and GPUs are discovered. The look
   is the one every bar drawer shares.
4. **Cheap when closed.** The daemon samples only the lamp's inputs while the
   drawer is hidden, and a sample never starts a program. The one thing only
   programs can read, the journal, a helper thread asks for once a minute
   (about 20 ms). It talks to the internet only when asked to
   (`network.public_ip`, `network.internet_check`).

## Non-goals

- **Not a bar.** Roundhouse is one module in the bar you already have. It
  never draws a bar of its own and never owns more than one icon.
- **Not a process manager.** It shows memory by app and will offer a few
  actions; btop stays the tool for digging.
- **Not a package manager.** The Updates tab says what an update is and what
  it needs from you. Roundhouse never installs one.

## Architecture

```mermaid
flowchart LR
  K["/proc, /sys, NVML"] --> D["rh daemon"]
  D <-- "local socket, JSON lines" --> B["rh-board (GTK4 layer-shell)"]
  D -- socket --> W["rh bar<br/>waybar module"]
  D <-- socket --> C["rh CLI"]
  C -. "anchor from" .-> H["Hyprland, sway or niri IPC"]
```

| Crate | Role |
|---|---|
| [`bar-anchor`](https://github.com/Lamproom/bar-anchor) | Anchoring and panel placement, shared by the waybar apps and pinned by tag in the root `Cargo.toml`. |
| `rh-core` | Collectors, the snapshot model, lamp rules, config, the socket protocol and the waybar reader. No UI. |
| `rh` | The `rh` binary: daemon, CLI and waybar module. |
| `rh-board` | The Linux drawer: GTK4 on `gtk4-layer-shell`, overlay layer, holds the keyboard while open. The window, placement, motion and click-outside watch are `bar_anchor::drawer`, shared with the other drawers. |

## Paths

| What | Where | Override |
|---|---|---|
| Config | `~/.config/roundhouse/config.toml` | `ROUNDHOUSE_CONFIG_DIR` |
| User stylesheet | `~/.config/roundhouse/style.css` | `ROUNDHOUSE_CONFIG_DIR` |
| Stylesheet for every drawer | `~/.config/bar-anchor/style.css` | `XDG_CONFIG_HOME` |
| Logs | `~/.local/state/roundhouse/` | `ROUNDHOUSE_STATE_DIR` |
| Socket | `$XDG_RUNTIME_DIR/roundhouse/rh.sock` | `ROUNDHOUSE_RUNTIME_DIR` |
| Daemon lock | `$XDG_RUNTIME_DIR/roundhouse/daemon.lock` | `ROUNDHOUSE_RUNTIME_DIR` |
| Lamp history | `~/.local/state/roundhouse/history.jsonl` | `ROUNDHOUSE_STATE_DIR` |
| A day of vital signs | `~/.local/state/roundhouse/trend.json` | `ROUNDHOUSE_STATE_DIR` |
| What `rh updates check` found | `~/.local/state/roundhouse/updates.json` | `ROUNDHOUSE_STATE_DIR` |
| What `rh smart check` read from the drives | `~/.local/state/roundhouse/smart.json` | `ROUNDHOUSE_STATE_DIR` |
| Security lists (Debian's tracker, CISA's exploited list) | `~/.cache/roundhouse/` | `ROUNDHOUSE_CACHE_DIR` |
| The update run under way, or the last | `~/.local/state/roundhouse/update-run.json` | `ROUNDHOUSE_STATE_DIR` |
| How each update run ended | `~/.local/state/roundhouse/update-runs.jsonl` | `ROUNDHOUSE_STATE_DIR` |
| What the last 10 update runs printed | `~/.local/state/roundhouse/update-logs/` | `ROUNDHOUSE_STATE_DIR` |
| Acknowledged reasons | `~/.local/state/roundhouse/acks.json` | `ROUNDHOUSE_STATE_DIR` |
| Recording session | `~/.local/state/roundhouse/session.json` | `ROUNDHOUSE_STATE_DIR` |
| Drawer binary | `rh-board` next to `rh`, else on `PATH` | `ROUNDHOUSE_BOARD` |

The config is read key by key, including each `[[remote.hosts]]` entry. A key
that does not exist, has the wrong type or a value that means nothing
(`pin = "cpu.tmp"`) is left out and said in the bar's tooltip, the drawer and
`rh doctor`; invalid enum values reset to defaults, bad remote entries are
dropped, and every other key applies. Parse errors never include configured
`token` strings. An unreadable file or broken TOML leaves a running daemon and
drawer on the config they had.

The runtime and state directories are verified or created as real directories
owned by the effective UID with mode 0700, and the socket is 0600. State files
(`history.jsonl`, `acks.json`, `session.json`, `daemon.log`, `board.log`, and
`daemon.lock`) are opened with mode 0600 and `O_NOFOLLOW`. The daemon checks
both binary replacement and socket `(dev, ino)` ownership before unlinking
`rh.sock` on exit or signal, so it never removes another daemon's socket. It
holds `daemon.lock` (flock) while it runs, so two started at once (both bar
modules after an upgrade) cannot both bind the socket: the second exits with
status 75, not 1. `packaging/systemd/roundhouse.service` uses `Restart=always`
with `RestartPreventExitStatus=75` and `SuccessExitStatus=75`, so whichever
daemon starts first (the unit, the bar, a click) is the one, and the unit
neither loops nor reports a failure when it is not. It also brings the
daemon back after an upgrade retires the old one.

## Sampling

The daemon samples on a timer: every second while the drawer reports it is
visible, every five seconds otherwise. A drawer whose connection closes is
not visible, whatever it last said. A visibility change wakes the sampler
at once, so the drawer never opens on old data for long. The drawer also says
which tab it shows: the walks behind the lists by app are most of a sample's
cost, so they run every second only for the tab that draws them, and the
others get the last list.

| Data | Source | When |
|---|---|---|
| CPU usage | `/proc/stat` deltas, the total and each `cpuN` line (busy and nice per thread), grouped into cores by `topology/thread_siblings_list`; cores outside `cpuset.cpus.effective` of `user@UID.service` are fenced (kept for the compositor) | every sample |
| CPU model, clock | `/proc/cpuinfo` once for model and threads; `/sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq` while open (falling back to `/proc/cpuinfo`) | first sample, then while open |
| Temperatures | `/sys/class/hwmon`: `k10temp`/`zenpower` Tctl, `coretemp` package, `amdgpu` edge mapped to PCI devices; each with its limit (see the lamp) | every sample |
| Drive temperatures | `nvme`/`drivetemp` Composite, mapped to block devices, for every drive that has one, mounted or not (a pool member, a spare). Opened and read on a helper thread with a deadline: a dying drive can hold a read for seconds | every sample |
| Memory, swap | `/proc/meminfo` | every sample |
| Fans | `/sys/class/hwmon/*/fan*_input` (spinning ones; label or "chip fanN"), NVML fan percent (polled every 5 s while open or during a session) | every sample |
| Pressure | `/proc/pressure/{cpu,memory,io}` | every sample |
| NVIDIA | NVML, loaded at runtime; while the kernel's driver is there but NVML or a card in it does not answer, tried again every 60 s | every sample |
| AMD | `/sys/class/drm/card*/device` (`gpu_busy_percent`, `mem_info_vram_*`); names from `pci.ids` | every sample |
| Network | `/sys/class/net/*/statistics`, `speed` and `carrier_changes` for interfaces with a `device` link (no loopback, bridges or veths), counted per interface so a replugged NIC never spikes the total; `/proc/net/wireless` for Wi-Fi signal | every sample |
| Way out | `/proc/net/route` and `ipv6_route` for the default route, IPv4's if there is one, else IPv6's, with or without a gateway (PPP has none), skipping route updates if neither proc file opens; an ICMP echo to the gateway on an unprivileged ping socket; opt-in (`network.internet_check`), an echo to `probe_host` and a lookup of `probe_name` through the system resolver; each (and default-route loss) with a 2 s deadline and failed only after two misses in a row | on a helper thread, every 10 s open, 30 s closed |
| Tunnels | interfaces with no `device` link that are WireGuard (`DEVTYPE=wireguard`), tun (`tun_flags`) or PPP (type 512), with addresses from `getifaddrs`; a tunnel is the way out when the kernel picks its address for internet traffic (a UDP socket connected to a documentation address, which sends nothing and follows `0.0.0.0/1` splits and policy routing), else it reads "for its own networks only", and with no traffic it reads "idle"; listed apart from throughput, since their traffic also crosses a real link | every sample |
| Tailscale | `GET /localapi/v0/status` on tailscaled's socket, when it exists, with a 2 s deadline: state, its addresses, peers online | with the way-out probes |
| Public IP | a STUN binding request (RFC 5389) to each `network.stun` server over IPv4 from one socket, and to the first over IPv6, on a helper thread; the reply must carry our random transaction ID. Two servers seeing the same port means the NAT keeps one mapping per socket. Opt-in with `network.public_ip`. The drawer shows it only on the Network tab, as "hidden" until "Show public IP" is clicked, and hides it again after 15 s or when the drawer closes, so a screenshot or a shared screen does not give it away; `rh status` needs `--show-ip` (`--json` always carries it) | while open, at most once a minute |
| Storage | `/proc/self/mountinfo` and `statvfs` | while open, else every 30 s |
| Arrays | `/sys/block/md*/md/{degraded,array_state}`, `/sys/fs/btrfs/*/devinfo/*/{missing,error_stats}`, `/proc/spl/kstat/zfs/*/state`, each with a severity rank | with storage |
| OOM kills | `oom_kill` in `/proc/vmstat`, the ones of the last ten minutes for the rule, and the kernel's own count since boot as `oom_total` | every sample |
| systemd-oomd's kills | `journalctl` for the message id systemd logs them with (`UNIT` for a system unit, `USER_UNIT` for yours), the ones of the last ten minutes. It kills with plain signals, so neither `/proc/vmstat` nor a cgroup's `memory.events` counts them | on a helper thread, every 60 s |
| Crashes | `journalctl` for `SD_MESSAGE_COREDUMP` in the last day (falling back to `coredumpctl list --json=short`), folded by program, without the paths `health.ignore_coredumps` names, the cgroups `health.ignore_coredump_cgroups` names, and signals that ask for a dump (`SIGQUIT`, `SIGXCPU`, `SIGXFSZ`, or `SI_USER` from `kill(2)`) | on a helper thread, every 60 s |
| Drive health | `smart.json` (see Drive health), read again only when it changed, matched to drives by `wwid`, since `nvme0n1` can be another drive after a reboot; `/sys/class/nvme/*/state` for a controller the kernel gave up on | with storage |
| Reclaimable space | the trash, `/var/cache/pacman/pkg` and `storage.caches`, added up like `du -x`: blocks on disk, a hard link once, no links followed, no other filesystem entered, no automount point woken | on a helper thread, on the Storage tab only, at most every 60 s and never more than 2% of the time |
| Snapshots and boot | `/etc/snapper/configs/*` and each subvolume's `.snapshots`, where they may be read; `LIMIT_USAGE_PERCENT`, `BOOT_PATH` and `ESP_PATH` in `/etc/limine-snapper-sync.conf`, each overridden by `/etc/default/limine`; `statvfs` on the boot partition when it is mounted; and `limine-snapper-sync.service` over the system bus | on a helper thread, on the Storage tab only, every 30 s |
| Failed units | `ListUnitsFiltered` on systemd over the system and session buses' sockets, spoken directly, with a 2 s deadline; units in systemd's `transient` directories and scopes are left out. On failure it keeps prior units, retries at open-drawer cadence while stale, and adds `units` to `lamp.unwatched` after three misses in a row | on a helper thread, every 10 s open, 60 s closed |
| Reboot due | `/usr/lib/modules/<running kernel>/kernel` gone while another kernel has one; else `/sys/module/nvidia/version` against the version `libnvidia-ml.so.1` links to | every sample |
| Updates | `updates.json` (see Updates), less every package whose old version is no longer a directory in `/var/lib/pacman/local`; the last upgrade from the end of `pacman.log`; each read again only when it changed | while open |
| Memory by app | `/proc/*/cgroup` and cgroup v2 files | while open: every sample on the Machine tab, else every 4 s |
| CPU by app | the same walk; each cgroup's `cpu.stat`, `cpu.weight`, `cpu.idle`, `cpu.max` and `cpu.pressure`; `/proc/<pid>/stat` for commands and for processes in a shared scope | with memory by app; and, drawer or not, from when the CPU reaches its heads-up line until it is 3°C under it |
| Network by app | netlink `NETLINK_SOCK_DIAG` dumps (what `ss` reads, no privilege needed): TCP connections with `tcp_info`, connected UDP sockets; socket inodes to processes through `/proc/*/fd`, every 5 s or within 1 s while a busy socket has no known owner | while open: every sample on the Network tab, else every 2 s |
| Ports | TCP listeners via netlink `TCPDIAG_GETSOCK` (falling back to `/proc/net/{tcp,tcp6}`) and `/proc/net/{udp,udp6}` bound service sockets (below 32768, no peer); socket inodes matched to `/proc/*/fd` for the process, `/proc/<pid>/cwd` for its directory; exposure from the bound address (`0.0.0.0`/`::` every interface, loopback, or one address); IPv4 and IPv6 fold together | while open, every 5 s, sharing the owner walk with network by app |
| Audio streams | `/proc/asound/cards`, `card*/pcm*/sub*/status` and `hw_params` (running streams, rate, format, owner); `seq/clients` (MIDI devices) | every sample |
| Tablet | a `ping` to its socket (`$TABLET_RUNTIME_DIR/tablet.sock`, else `$XDG_RUNTIME_DIR/tablet/tablet.sock`) with a 1 s deadline: whether Tablet watches this machine's links and way out (see the lamp) | on a helper thread, every 30 s |
| PipeWire | its native socket (`$XDG_RUNTIME_DIR/pipewire-0`), spoken directly: bind the profiler, read quantum, DSP load and xrun counts | on a helper thread while open or during a recording session |

The sampler, the remote watcher, and a freshness watchdog are what the daemon
is for. If the sampler or remote watcher panics, or if no sample finishes for
30 seconds of uptime, the daemon removes only its owned socket, tells open
drawers to quit, and exits with status 101 so systemd or `rh bar` starts a
fresh one instead of serving a frozen lamp. A panic in the PipeWire watcher
counts as a lost connection.

To prevent zombies, CLI callers launch the daemon via a double fork inside a
new session and immediately reap the intermediate child. `rh bar` sets a 10 s
read timeout waiting for the first bar line and a 30 s active timeout while
the daemon sends keepalive lines every 10 s, printing an `offline` line with the
stall reason if no line arrives in time.

`rh status` asks for a `full` snapshot: with the drawer closed, the sampler
takes two deep samples 400 ms apart (rates are the difference between two)
and goes back to the lamp's inputs. It adds what an open drawer collects by
app and the ports, but does not ask STUN servers, probe the way out sooner or
bind PipeWire's profiler. When the daemon is stopped or rejects a stale
snapshot (past 30 s), `rh status` prints a note explaining why and falls back
to a one-shot local sample.

Each history keeps the last 60 samples (CPU and GPU use and temperature,
memory, the worst pressure stall, network both ways), and `machine.times`
says when each was taken. The drawer places them against time over the last
minute, so the five-second samples from while it was closed sit five
seconds apart, not one slot. Ticks keep a fixed rate: the next one is due an interval after the last
was due, not after the work finished.

### Storage rules

- Real filesystems only (ext4, btrfs, xfs, f2fs, vfat, exfat, ntfs, zfs,
  bcachefs and friends) plus network ones (cifs, nfs, sshfs, rclone, 9p).
  Anything under `/proc`, `/sys`, `/dev`, `/run/user`, container storage and
  snaps is skipped.
- Mounts group by source device, so btrfs subvolumes and bind mounts are one
  filesystem. The main mount is `/`, else a mount that shows the
  filesystem's own root (`/scratch`, not its `/tmp` bind), else the shortest
  path.
- ZFS datasets group by pool name rather than repeating every dataset.
  Because `statvfs` on a single ZFS dataset reports only that dataset's used
  bytes alongside pool free space, pool usage is aggregated across unique
  mounted datasets in the pool (skipping bind duplicates and taking `sum(used)`,
  `max(avail)`, and `total = used + avail`). Real ZFS app datasets under
  `/mnt/.ix-apps` count toward pool sizing even though they are omitted from
  displayed mounts. ZFS snapshot mounts (`<dataset>@<snapshot>` or under
  `/.zfs/snapshot/`) are ignored for pool sizing, displayed mounts, and
  turned-read-only detection, because OpenZFS automounts snapshots with
  writable VFS flags over a read-only superblock and their `statvfs` usage
  duplicates the parent dataset.
- Filesystems group into their physical disk through device-mapper slaves and
  partition parents, keyed by `(disk, major:minor)`. The disk's model comes from
  `device/model`.
- Only the mount a path leads to counts. mountinfo also lists mounts another
  one hides (a share mounted over a local directory, an automount over a
  share) as well as chroots without `/` or stacked roots, so each path is
  walked through the mount tree by id, and a hidden mount is left out: asking
  about its path would ask, or wake, what covers it.
- Filesystems are sized on persistent helper threads keyed by `(mount_id, path)`
  with stale entries pruned, local ones too (a failing disk or a FUSE process
  hangs a query as well as a share does), under a shared 300 ms initial deadline
  and 5 ms steady-state wait. A share's
  answer records how long it took (over 300 ms is "slow"). A filesystem that
  keeps its thread busy past two seconds, or answers with an error, is marked
  "not answering" and keeps its last known size; from then on no sample waits
  for it. One that never gave a size is still listed, unless the error is that
  it is not ours to look at. A local filesystem that goes stale keeps its last
  size and raises a `HeadsUp` (`fs.stale:{mount}`), while a stale network share
  still counts nothing toward the lamp. While a share is stale, its server
  (`addr=` from the mount options, else the host in the source) is pinged every
  10 s, so the drawer can say "not answering, but rime is up" (the share is the
  problem) or "rime is unreachable" (the server or the network is).
- An `autofs` mount point with nothing mounted on it is listed as "on
  demand" and is never touched.

### Drive health

Reading SMART takes root on most machines, so the daemon does not do it.
`rh smart check` does, and so does every `rh updates check`: it runs
`smartctl --json -H -A -n standby` on each NVMe and SATA drive (a sleeping
disk stays asleep) and writes `smart.json`. A drive that did not answer keeps
its last reading, and the tab says how old that is.

It tries as you first. When only root may read a drive it uses `sudo -n`, but
only with `health.smart_sudo` set, and it never asks for a password. Without
that, `rh updates check` says nothing about it and `rh smart check` exits 1
with an `error:` line.

"Failing" is the drive's own verdict: NVMe's critical warning bits (all but
the temperature one, which has its own rule), spare blocks at or under the
drive's threshold, or a SATA drive's failed self-assessment. Media errors are
NVMe's own count, or on SATA the sectors moved plus the ones waiting to be.

Every refresh also appends each drive's cumulative bytes written/read, wear,
spare, temperature, hours and media errors to `smart-history.json`, keeping
one latest reading per UTC day for past days (up to 365 days) and today's
oldest and newest readings so daily write burn rates and 7-day deltas work
across reboots. `rh smart history` reads that file (or proxies to a peer via
`smart_history`).

### I/O write attribution and directory growth

The collector attributes disk writes per cgroup (reading `io.stat` and
skipping virtual layers such as loop and device-mapper when physical block
majors are present) with a fallback to `/proc/<pid>/io` per `(pid, start_time)`
for desktop sessions where `user@UID.service` does not delegate the `io`
controller. Rolling 7-day hourly totals persist in `io-totals.json` (saved
every 10 minutes and on daemon exit) and surface on `Snapshot.io_apps`.

`rh storage scan` (also run quietly inside `rh updates check`) walks
`storage.watch_growth` (`~/.t3`, `~/.claude`, `/scratch`, `~/.cache`,
`~/.local/state`, `/var/cache/pacman/pkg` by default) in parallel with a
12-second per-root deadline using `libc::lstat` so unmounted automount points
stay asleep. Daily snapshots and the top 10 child subdirectories persist in
`storage-growth.json` (30-day retention) and are read by the daemon only when
its mtime changes.

### Reclaimable space

The Storage tab sizes the trash, pacman's cache and the directories in
`storage.caches` (paru's and yay's by default). **Open** shows one in Freight,
else in the desktop's file manager. **Clean** opens a terminal running
`rh clean trash` or `rh clean packages`, which lists what would go and asks
first; without a terminal to ask in, it deletes nothing. The trash loses only
the items it listed, never what a link in it points at, and it refuses while a
filesystem is mounted inside. Packages go through `paccache -k2`, so the two
newest versions of each stay to go back to. The other caches can only be
opened: Roundhouse does not know what is safe to delete in them.

### Snapshots and boot

Each Snapper config with its number of snapshots and the newest one's age, or
"not readable" when only root may see them (Snapper's `ALLOW_USERS` and
`SYNC_ACL` change that). The boot partition is drawn against the use at which
limine-snapper-sync starts to drop snapshot entries (85% unless its config
says otherwise), also when `storage.hide` leaves it out of the disks. Its service may be off for good reason: where its Snapper
plugin is installed, Snapper runs it after each snapshot.

### Updates

Asking what is new takes programs and the network, so the daemon does not do
it. `rh updates check` does, from whatever timer you have, and writes
`updates.json`:

- `checkupdates` (pacman-contrib) for the repositories. It syncs a copy of
  the databases, so it needs no root and leaves no half-synced system.
- `paru -Qua`, or `yay`, for the AUR, when one is installed. This sends the
  names of your AUR packages to aur.archlinux.org, as updating them does.
- `https://archlinux.org/feeds/news/` through `curl`.
- `pacdiff --output` for `.pacnew` and `.pacsave` files. It cannot see into
  directories only root may read.
- `fwupdmgr get-updates --no-authenticate --json` for firmware, where fwupd is
  installed. fwupd's own timer fetches the list it compares with. When it does
  not answer, the last answer stands and the check does not fail.
- `pacman -Qdtq` for orphan packages (exit 1 with empty output means none),
  pruned against `/var/lib/pacman/local` between checks.
- SMART from every drive (see Drive health), which does not fail it either.
- A quiet directory growth scan (`storage-growth.json`), which does not fail
  it either.

A part that fails keeps what an earlier check found, is named in the tab,
and makes the command exit 1 with an `error:` line. A check over two days old
says its age in the sentence.

Between checks the daemon keeps the list honest by itself: a package whose
old version left pacman's database has been updated or removed, so it leaves
the list, and a merged config file does too.

Each update is in one group: **kernel and driver** (an installed kernel's
package, read from each `pkgbase` under `/usr/lib/modules`, its headers, and
`nvidia*`), **rebuilds** (the upstream version is the same; only the epoch or
package release moved), or **apps and libraries**. A "big jump" is a leading
version number that went up. An update "ends in a reboot" when it holds an
installed kernel, or an `nvidia-utils` whose version moves. While a Switchyard
job is busy, the sentence names it, since a reboot would cut it short.

News is what Arch published since the last full upgrade that installed
something.

#### Security fixes

Arch's own tracker publishes too little to go on (two advisories from June
2025 to December 2026), so `rh updates check` also downloads two lists into
`~/.cache/roundhouse/` (`ROUNDHOUSE_CACHE_DIR`) and compares them here; no
package name leaves the machine:

- Debian's security tracker (`security-tracker.debian.org/tracker/data/json`,
  about 17 MB compressed, fetched again only when it changed): for each bug in
  each source package, the version unstable fixed it in and its urgency.
- CISA's known exploited vulnerabilities, the bugs attackers are known to use.

An update fixes a bug when Debian fixed it in an upstream version newer than
the installed one and no newer than the pending one (epochs, package releases
and marks such as `+dfsg` and `.arch1` dropped, `+really` keeping the reverted
version after it, `.pN` normalized to `pN`; versions compared the way `vercmp`
does, with Debian `~` prereleases such as `8.21.0~rc2` sorting before their
final release `8.21.0`). Arch names are mapped to Debian's source packages by a
table (`linux-zen` is `linux`, `google-chrome` is `chromium`, `python` 3.13 is
`python3.13`, `go` 1.26 is `golang-1.26`); an update Debian has no data for
is counted as such, and the tab says so. When the pending version is ahead of
Debian unstable (`releases.sid.repositories.sid`), matches below unstable are
still reported, and the update is marked "Debian is behind" so newer fixes are
never shown as covered. A rebuild is never checked: its version did not move.

Fixes recorded only in a later Debian revision (`-2`, `-3`, ...) may be
backports whose upstream fix version differs, so they are skipped unless listed
in `UPSTREAM_FIXES` (for example `sudo` CVE-2025-32463 at `1.9.17p1`); the plain
fix count is therefore a lower bound (at least N fixes), and matching exploited
backports whose upstream fix may lie in the update are noted as uncertain
instead of lighting the lamp.
Security results store the exact `(old, new)` versions they checked, so when a
security refresh fails after a package check succeeds, changed or newly pending
updates are marked not checked rather than keeping stale alerts or reporting
silence.

A pending update that fixes a bug on CISA's list lights the lamp red, unless
Debian marks that bug `unimportant` (not a bug in the package as shipped: the
OpenSSH bug of November 2026 needed a build without PAM). The kernel's fix
count, hundreds every release, is shown and never alarmed on. Replaying every
upgrade from 2026-11-06 to 2026-12-24 through the rule lights nothing
(`security::tests`). The tab says "none known", never "safe".

The tab shows only where `/var/lib/pacman/local` exists. The reboot rule
works anywhere.

#### Update runs

The tab's buttons start an update: **Update now**, **After** the Switchyard
job that is running (shown only while one is), and **Pick a time**. Each runs
`rh updates start`, which opens a terminal (`[updates] terminal`, else
`$TERMINAL`, else the first of kitty, foot, alacritty, ghostty, wezterm,
konsole, gnome-terminal and xterm) with the window class
`roundhouse-update`, running `rh updates run`. The terminal gets a systemd
scope of its own where there is a user manager: as the drawer's child it would
be in the bar's control group, and an update that restarts the bar would end
itself. `rh updates run` runs `[updates] command`
(`topgrade` by default) through `sh -c` on a pseudo-terminal of its own and
passes keys and output through, so the command looks and behaves as it would
run bare. A queued run waits in its terminal: for the job (on Linux, watching
the Switchyard job's cgroup by `<task>-<run>` across phase transitions such as
`-build` to `-launch` and retries suffixed `.<try>`, though a retry absent past
two polls (about 5 to 15 s) counts as finished; elsewhere, falling back to daemon
snapshots, with bounded retries when unreachable before a job is locked), or for
the time; closing the window calls it off.

The runner, not the daemon, watches the command, and writes
`update-run.json` when anything changes:

- **The step**: the last topgrade heading (`―― 14:12:51 - System update ――`).
- **Waiting on you**: nothing printed for 15 s, no CPU used by the
  command's processes for 10 s, and either an unfinished line on screen (a
  prompt: `[Y/n]`, sudo's password) or one of its processes asleep reading the
  terminal (`wchan`; `wait_woken` also checks for a tty on fd 0 or `/dev/tty`
  when `/proc/<pid>/fd` is readable). Output or a key ends it.
- **How it ended**: the exit code, and the steps topgrade's summary marks
  `FAILED`, else the post-summary headings when multiple ran after `Summary`,
  else the step it was on. It handles `SIGHUP`/`SIGTERM`/`SIGINT` by sending
  `SIGHUP` to the command's process group (when running) and recording `Stopped`
  with the real end time, then restores default signal handlers before the
  closing prompt. Before starting a new run, any dead live record left behind
  (such as from `SIGKILL`) is appended as `Stopped` too. It appends the record to
  `update-runs.jsonl` and keeps what the command printed under
  `update-logs/`, the newest 10 runs. `rh updates log` lists the runs.

A run that finished restarts the Lamproom apps it replaced, with
`lamproom session reload --upgraded`, unless a reboot is due anyway. It runs
in a unit of its own (`lamproom-post-update-reload`), because it restarts
Roundhouse too and closing the window must not stop it half way. A failure, or
no `lamproom` to run, is a warning in the terminal: the update still counts as
finished. A dev run with its own `ROUNDHOUSE_RUNTIME_DIR` leaves the session
alone.

The daemon reads the record when its file changes. A live record whose
runner is gone (its pid no longer runs, or runs with another start time) was
cut short: the window closed. While a run waits, the lamp is a heads-up on the
Updates tab, and `rh toggle` without `--tab` brings the run's terminal
forward instead of opening the drawer (over Hyprland, sway or niri IPC; by window class,
else by the pid of each process above the runner). The tab shows the run in a
card, and while one is live its buttons give way to **Go to terminal**.

### Network by app

The kernel's socket diagnostics list every connection off this machine. A
TCP connection's `tcp_info` counts the bytes the peer acknowledged and the
bytes received, so the difference between two samples is its rate. A
connection that is new since the last sample counts all its bytes, and
samples more than 3 s apart (the drawer was closed) start the counts over
rather than credit a connection's whole life to one second.

Each socket's inode leads to the process holding it, and the process to its
app the way memory by app names it, so Chrome is one line in both lists. A
socket whose process is not ours to look at reads `system` (root) or
`uid N`. Loopback connections are left out: two dev servers talking to each
other are not network traffic.

What it cannot see, and says so:

- UDP sockets carry no byte counts. QUIC, much of a browser's traffic, shows
  its peers on the Ports tab but no rate.
- A connection that opens and closes between two samples.

Apps come and go by the second, so the list is built to hold still:

- Each app carries `recent`, its rate both ways smoothed with a 5 s time
  constant, and the list is ordered by it, so a download that pauses for a
  second keeps its place.
- An app whose last connection closed stays for 10 s as a shadow (`gone`),
  its smoothed rate decaying, before it leaves.

The Machine tab's network reading names the three busiest apps by smoothed
rate when you hover it. The Network tab's Apps card, last on the tab so its
length moves nothing below it, draws each app moving more than 1 kB/s (eight
at most) with its download to the left of its name and its upload to the
right, on one log scale from 100 B/s to 100 MB/s, so a 5 MB/s upload and a
900 B/s trickle both show; one that paused keeps its place and reads
"paused". Apps with connections that move nothing share one line ("Connected,
idle: Slack 2 TCP"). The Connections fold under it lists every app with its
busiest peers (up to eight kept), by address. Naming them would take DNS
snooping or reverse lookups, and neither belongs in the sampling path.
Shadows are dimmed and read "closed". The fold shows eight apps and a "Show
all" button for the rest. When the interfaces carried more than 100 kB/s,
and more than a quarter of it, beyond what the apps account for, a "Not
counted" line shows the difference, so the chart never pretends to explain
traffic it cannot see.

### Memory by app

A process's cgroup decides how it is counted:

- `app-*.scope` or `app-*.service` (apps started by the desktop or uwsm): the
  cgroup's `memory.current` minus `inactive_file`. The name comes from the
  unit: `app-com.google.Chrome-910.scope` is "Chrome".
- `run-*.scope` (from `systemd-run`, which `lowprio` uses): the same, plus
  `memory.max` as the cap.
- Other `*.service` cgroups: the same, named after the service.
- Anything else (the compositor's session scope): RSS per process name.

Two kinds of unit take a better name than their own:

- A Switchyard job, `switchyard-<task>-<run>-<phase>.service`, is its repo
  and phase: `switchyard-exec_plos-origins_dbgh-42-build.service` is
  "plos-origins build".
- A scope an app made for its children inside its own `app-*.slice` (T3
  Code's agents) takes the slice's name.

Names merge case-insensitively, so Chrome's scope and stray `chrome`
processes in the session scope are one line.

### CPU by app

The question is the Machine tab's: why is it slow? A percentage says how
busy the CPU is, not who is using it or whether that work gets in your way,
so the Machine tab names the apps behind its number.

- **Who.** The walk that counts memory by app reads each process's cgroup
  and `/proc/<pid>/stat`. An app's cores are the change in its cgroup's
  `usage_usec` over the time between samples; the counter keeps the time
  of children that already exited, so a build that starts and reaps
  compilers between two samples still adds up. Processes in a shared scope
  count their `utime + stime` and group by name; kernel threads (the root
  cgroup) are "Kernel". Names follow memory by app, so an app is the same
  line in every list.
- **Does it step aside.** A cgroup at idle weight (`cpu.weight` 1 or
  `cpu.idle` 1, which `lowprio` and Switchyard set) or whose time went
  mostly to processes at nice 10 and up only gets cycles nobody else
  wants. It "yields": real use that costs you nothing.
- **Is it held back.** `cpu.max` gives a cap in cores; `nr_throttled`
  rising since the last sample means the cap held it back ("capped at 8").
- **Is anyone waiting.** A cgroup's own `cpu.pressure` some avg10 at 5% or
  more is "waiting 18%": that app is stuck in the queue.
- **What inside it.** An app using half a core or more names its two
  busiest commands by the processes that ran ("rustc ×14, cargo"), unless
  the only busy one is the app itself. A terminal is a different app every
  hour; its commands say which.

Apps are counted in cores ("11.7" of 16), the machine in percent: a
pegged thread reads "1.0", never "6%", and the CPU reading, its chart and
the bar's `pin = "cpu"` stay on one scale. The list follows
the network apps' rules: ordered by load smoothed with a 5 s time
constant, an app whose cgroup went away stays 10 s as a dimmed "ended"
shadow, and apps under 0.005 cores are left out. Samples more than 6 s
apart start the counts over. `rh status` lists the three busiest.

The CPU by app card is one bar of every core, split by app: the four
busiest by name, the rest as one part, hatched where the app yields. The
"Cores and apps" fold under it shows each core as a pair of bars, one per
thread: solid for work at normal priority, hatched for work at nice, and
underlined for a core the desktop's apps are fenced off. One tall bar among
flat ones is a single-threaded job that more cores will not speed up. Under
the cores, five apps with what each is doing.

## The lamp

`rh_core::lamp::evaluate` turns a snapshot into a level and a list of
reasons, most urgent first. Each reason names the tab that explains it, and
the drawer shows reasons as links to that tab.

| Rule | Heads-up | Act |
|---|---|---|
| Filesystem use | `disk_warn` (85%), with under `disk_ample_gb` (200) GiB free (`0` disables exemption) | `disk_act` (95%) |
| Inodes | `disk_warn` of them used, where the filesystem has a fixed number | `disk_act` |
| Turned read-only | a local filesystem read-only (`ro` without an explicit `ro` mount option, or ext4 emergency mode), detected statelessly | a local filesystem read-only as a whole or in emergency mode: what an error does to one |
| Arrays | a btrfs filesystem with device errors logged | a degraded, broken or inactive md array (a container for external metadata, such as Intel RST's, is always inactive and does not count), a btrfs filesystem missing a device, a ZFS pool that is not `ONLINE` |
| OOM kills | any in the last ten minutes | |
| systemd-oomd | a unit it killed in the last ten minutes | |
| Crashes | a program that dumped core in the last day, unless `health.ignore_coredumps` names its path or `health.ignore_coredump_cgroups` names its cgroup | |
| Drive health | media errors logged, or 90% of the rated writes used | the drive says it is failing, or the kernel gave up on its controller |
| Failed units | a failed systemd unit, system or user, unless it is a one-off from `systemd-run` (`lamp.units = false` turns this off) | |
| Exploited bug fixed | | a pending update fixes a bug on CISA's known exploited list that Debian does not mark `unimportant` |
| Update waits | an update run (`rh updates run`) has stopped at a question | |
| Reboot due | the running kernel's modules were replaced, so new hardware may not load its driver; or the NVIDIA driver on disk is not the one in the kernel (`lamp.reboot = false` turns this off) | |
| Drive temperature | `drive_temp_warn` (limit - 10°C), any drive with a sensor, mounted or not | `drive_temp_act` (limit) |
| CPU temperature | `cpu_temp_warn` (limit - 10°C) | `cpu_temp_act` (limit) |
| GPU temperature | `gpu_temp_warn` (limit - 10°C) | `gpu_temp_act` (limit) |
| Memory pressure | PSI `some` avg60 at `mem_pressure_warn` (10) | PSI `full` avg10 at `mem_pressure_act` (10) |
| Free memory | | under `mem_free_act` (5%) |
| Audio dropouts | any PipeWire xrun in the last minute, during a recording session only | |
| Link speed | a link up below the best speed it negotiated since it was plugged in (a bad cable); one gone for over a minute, or through a sleep, was moved and starts over; left to Tablet while it answers | |
| Link errors | 10 receive or transmit errors in a minute (drops do not count; every LAN has them) | |
| Link flaps | 2 down-and-up cycles in a minute | |
| Way out | the first hop that fails: no default route while a link is up; the router not answering (only one that has answered before: some block ping); the internet not answering (one that never answered only counts if DNS fails too: some networks filter ping); DNS failing. Of these, a missing default route is left to Tablet while it answers | |
| Tailscale | tailscaled says `NeedsLogin` | |
| Loud fans | a fan at `fan_loud_rpm` (1600) or a GPU fan at `fan_loud_pct` (60%), during a recording session only | |

Other read-only filesystems, stale shares and automount points never count.

[Tablet](https://github.com/Lamproom/tablet) watches the same links, so while
its daemon answers a ping it says when one is slow or the default route is
gone, and Roundhouse does not say it a second time. Two misses in a row and
Roundhouse says it again. The drawer shows the readings either way.

A part that reports thermal throttling raises act at once: Intel's
`package_throttle_count` rising between samples, or NVML's thermal slowdown
reasons on an NVIDIA card.

### Envelope

`evaluate` is pure and judges one snapshot. The daemon runs its result
through `LampState`, which gives the light an envelope so it does not
chatter:

| Stage | Rule |
|---|---|
| Hysteresis | A level holds until its value falls a margin under the line that raised it: 3°C for temperatures, one point of disk use, two points of pressure, one point of free memory. |
| Attack | A temperature must stay past its heads-up line for `attack` seconds (10) before the lamp rises, and at its limit for `sustain` seconds (30) before it says act. CPUs boost until they reach their limit, so touching it is normal; sitting there is throttling. Disk use, PSI and throttle reports are already averaged or explicit and rise at once. |
| Release | A condition must stay clear for `release` seconds (30) before the lamp falls, one level at a time. |

Each reason carries a `key` naming its rule (`cpu.temp`, `reboot`, `fs:/data`,
`drive:nvme0n1`, `gpu:<id>`, `mem.pressure`, where GPU keys use hardware PCI
bus ID or sysfs device name so identical GPUs stay distinct), stable across
samples, plus a `rank: u64` ordering severity within a level (disk fullness,
temperature degrees over `act`, array errors/missing devices, cumulative
`oom_total`, media errors, and for crashes and systemd-oomd the time of the
latest, so an acknowledged one lights the lamp again when it happens again). Envelope attack/sustain/release timers, timed acks, settle
windows, and auto-session release all use the time since boot, sleep included
(`/proc/uptime`), so wall-clock adjustments never stick or expire rules early
and a night asleep counts as one. `rh status` without a daemon
has no history and shows the bare rules.

### Acknowledging

`rh ack` lists what is lit. `rh ack WHAT` (a key, or words only one reason
has) or a reason's Ack button in the drawer acknowledges it: it moves from
`lamp.reasons` to `lamp.acked`, stays listed and dimmed, and no longer lights
the lamp. The acknowledgement ends when the condition clears, reaches a
higher `level` or higher `rank` within the same level than it was
acknowledged at, so it cannot hide a worsening fault. `--for 7d` gives it a
time limit instead, and then it outlives the condition clearing (but not
getting worse), for things that come and go. `rh unack` and the drawer's Undo
take it back.

In the drawer, verdict rows remain anchored at their position while the
drawer stays open and update text and state in place across 1 Hz ticks so an
active click never jumps or gets dropped; Ack/Undo clicks apply optimistically
and lock the button for 500 ms until the daemon confirms. If writing
`$ROUNDHOUSE_STATE_DIR/acks.json` fails, the daemon reverts in-memory state
and returns an error instead of diverging from disk. When an underlying source
is temporarily unreadable (an offline/stale/blind remote host, a stale mount, a
stale D-Bus bus, or unreadable disks), matching existing acknowledgements are
kept past the ten-minute settle window instead of silently clearing.

### What it cannot see

`lamp.unwatched` names what the machine gives no reading of, out of memory,
memory pressure, CPU temperature, drive temperature (a sensor that is there
but does not answer), a GPU whose driver is loaded but no longer reports,
disks, failed systemd units (`units`, when the D-Bus buses miss three polls in
a row), audio dropouts (a recording session whose PipeWire connection is
gone), and other machines (see there), and the bar tooltip, the drawer's
last line and `rh status` say it: a kernel without PSI has no memory pressure
rule. When all core subsystems (CPU, memory, memory pressure, and disks) are
missing (a platform with no collectors yet) `lamp.blind` is set and the bar
shows `offline`, since calm would be a guess. Missing `units` alone marks
`units` unwatched without setting `blind`.

### Temperature limits

A safe temperature depends on the part: a Ryzen 9000 boosts until 95°C by
design, a Samsung 990 PRO warns at 82°C and a Sabrent at 75°C. So each
sensor's thresholds come from the point where that part protects itself
(throttles), as the hardware reports it:

| Sensor | Limit |
|---|---|
| NVMe | `temp1_max` on the Composite sensor (WCTEMP), else `temp1_crit` |
| SATA (`drivetemp`) | `temp1_max`, else `temp1_crit` |
| Intel (`coretemp`) | the package sensor's `crit` (TjMax) |
| AMD CPU (`k10temp`, which reports none) | AMD's TjMax by model: 89°C for the Ryzen 7000 X3D parts, 90°C for the 5800X3D family, 5800XT, 5900XT, and the 5700X to 5950X; otherwise the 95°C fallback |
| NVIDIA | NVML's slowdown temperature |
| AMD GPU | the edge sensor's `crit` |

Heads-up is 10°C under the limit and act is the limit. A value outside
40-150°C is not a limit (drives report 65261°C on their extra sensors). A
part that reports nothing gets the old fixed thresholds: CPU 85/95, GPU
83/90, drive 65/75. A `[lamp]` key the user sets wins over all of this.

When one app does most of the CPU's work (half a core or more, and at
least half of what every app uses), the CPU temperature reason names it:
"CPU is at 93°C (limit 95°C) · mostly plos-origins build, which yields".
CPU by app starts for this when the CPU reaches its heads-up line, drawer or
not, and stops once it is 3°C under it. The key stays `cpu.temp`, so history sees no new event when
the name changes.

Every client shows a temperature against its act line ("58 / 95°C"), the
drawer colors it by what the lamp says about it (so a boost that touches the
limit is not red while the lamp is calm), and a lamp reason
names the limit ("CPU is at 87°C (limit 95°C)"), so the number
answers whether it is fine without a lookup.

## Anchoring

Waybar does not publish module geometry, so `rh toggle` asks the compositor
while the cursor is still on the icon. Over Hyprland's IPC socket (no
`hyprctl` processes) it reads the cursor position, the monitor under it and
its reserved edges, and the bar's layer surface (namespace `waybar` by
default, `bar.namespace` in the config) to tell which edge the bar is on. The
result is an `Anchor`, sent with the toggle request.

Sway and niri do not tell a client where the cursor is, or where layer
surfaces are, so there the anchor is coarser (`bar_anchor::anchor` picks the
compositor from `HYPRLAND_INSTANCE_SIGNATURE`, `NIRI_SOCKET` or `SWAYSOCK`):

- The monitor is the focused output. Moving onto a bar focuses its output
  under sway's default `focus_follows_mouse yes`, and a click focuses it
  under niri, before waybar runs `on-click`.
- The edge is waybar's `position` (`top` when unset). Sway also reports the
  space bars take from the visible workspace, so its edge and size come from
  there when the config has none.
- The click point is a stand-in: the middle of the bar's thickness, at the
  start, middle or end of the bar for a module in `modules-left`,
  `modules-center` or `modules-right` (`waybar::BarLayout::hint`, which
  finds the bar whose module runs `rh bar`, inside a `group/` too).

The drawer covers the monitor with a transparent layer surface and places
the panel next to the bar's edge, centered on the click and clamped to the
screen (`bar_anchor::place`). The panel unfolds out of the click point from
the bar's side, and the Machine tab's cards slide in after it
(`bar_anchor::motion`). Nothing is drawn scaled while it opens: GTK would
lay out and rasterize the text again at every scale. Under another compositor, or with `--center`,
the panel opens centered.

A click anywhere outside the panel, on any monitor, closes the drawer and
still lands where it was aimed (`bar_anchor::outside`). The surface takes the
pointer on the panel only; while the drawer is open Hyprland binds the mouse
buttons to a non-consuming event, which reports presses elsewhere, and closing
gives up the keyboard and the pointer before the close animation. A press on
the bar icon closes the drawer, and the toggle the bar then sends for that
press is dropped unless it asks for another tab. Without Hyprland's Lua config
(0.55), or with a touch screen, the surface takes the pointer everywhere: a
click on its own monitor closes it and is spent.

## Reading at a glance

A number alone does not say whether it is fine, so the drawer places each
one against what it means.

- **A sentence first.** While nothing is lit, the Machine tab opens with
  what is going on: "Calm. Nothing is waiting on CPU, memory or disk.
  Busiest is Godot, 2.4 of 16 cores, and it yields to you." The worst
  pressure stall picks the middle clause and the busiest app (half a core or
  more) the last. Lit reasons take its place.
- **Gauges.** Each vital sign (CPU, CPU temperature, GPU, memory, waiting,
  network), each drive's temperature and each filesystem sits on one small
  gauge. Its track runs from a floor to the part's limit; it is tinted
  yellow from where the lamp gives a heads-up and red from where it acts,
  using the same thresholds as the lamp. A pale band is the last minute's
  low and high, and a bar is now (a filesystem fills instead). Waiting is
  the worst `some10` stall of CPU, memory and disk; only memory has a lamp
  rule, so only memory's gauge is tinted. Network is the busier direction
  against the links' speed, or against the last minute's peak when the
  speed is unknown.
- **One chart.** A click on a vital sign charts it on its gauge's scale,
  with its high and low labelled where they happened and the heads-up line
  drawn in. It starts on the CPU's temperature over the last minute; 1h and
  24h ask the daemon for its trend (see History) and draw each stretch's
  mean as the line and its low and high as a band, so a spike an hour ago
  still shows. A fetched hour or day serves for a minute.
- **Folds.** Cores and apps, memory by app, audio, fans, and crashes when there are any, sit one click
  down, each with a one-line summary. A fold stays as you left it while
  the drawer runs.
- **The way out as a path.** Here, router, internet, DNS: a box per hop
  (`bar_anchor::kit::flow_node`) with its name and how fast it answered,
  green when it did, dashed when nothing checks it (the internet check is
  off) or it never answers ping, red where it stopped. A mark (a check, `?`, a cross)
  says the same without color.
  The route, Tailscale, tunnels and the public IP are listed under it.
- **Space and ports.** Storage opens with all local space as one bar split
  by disk, and ends with drive health, reclaimable space, and snapshots. Ports group by who can reach them (every interface, one address,
  this machine only), and one owner's ports in a group fold into one line
  (":53 tcp+udp", "6 ports"), listed on hover.

## Look

The drawer looks like the other bar drawers (Switchyard, Tannoy, Timetable
and the rest): one palette, held to readable contrast by bar-anchor's
tests, and one base stylesheet for the panel, header, tabs, notice line,
footer, badges, meters and scrollbars (`bar_anchor::look`). Roundhouse's
`style.css` styles only its own widgets (cards, rows, folds, the verdict)
with the palette's `@ba_` tokens. Gauges and charts are drawn, and look the
tokens up by name, so a stylesheet that redefines one recolors them too. States map by meaning: calm is `go`,
heads-up `caution`, act `stop`. Type is sized in em, so the drawer's scale
presets apply to it, and none of it is under the 0.81em floor of the shared
look. `theme.font` sets the font family; `theme.from` and
`theme.accent` are still read, so an old config is not an error, and do
nothing.

Layers, lowest first: the shared tokens and base stylesheet, Roundhouse's
`style.css`, `~/.config/bar-anchor/style.css` (every drawer), then
`~/.config/roundhouse/style.css`. Both user stylesheets reload when they
change, open or not. The drawer watches the config too: a change of
`drawer.tabs` has it exit once hidden, for the next click to start one with
the new tabs; other changes (the font, the panel's size) apply at once.

## Other machines

`remote.listen` makes a daemon serve a read-only view of itself (host name,
lamp without the reasons other machines lit, recording session) over TCP on
one address, port 7461 by default.
`0.0.0.0` and `::` are refused: the address is meant to be private, such as
a tailnet IP. If binding fails on startup (for instance before a tailnet
interface is ready), the listener retries every 5 s, and refuses to serve
samples older than 30 s. Each connection sends one line,
`{"cmd":"lamp","token":"..."}`, and gets `{"ok":true,"view":{...}}` back
when the token matches `remote.token` (compared in constant time); nothing
is served without a token. A request has 2 s to arrive, however it trickles
in, and at most 32 connections are served at once, four from one address, so
one peer cannot keep the others out. The listen address is read once, at
daemon start.

Each `[[remote.hosts]]` entry (`name`, `addr`, `token`) is asked on its own
thread, with a deadline for resolving its name too, so one that is down does
not delay the rest, every 5 s while the drawer is open or a host is not
answering, failing auth, or stale, and every 15 s otherwise. Peer data is
bounded and sanitized (`MAX_REASONS = 20`, `MAX_TEXT = 200`, `MAX_KEY = 100`,
`MAX_HOST = 100`, stripping ANSI/control sequences and dropping keys beginning
with `remote:`). Each of a host's reasons lights this lamp at its level, under
its name ("rime: /mnt/tank is 96% full") and its key (`remote:rime:fs:/mnt/tank`).
A peer that rejects the token sets `auth_failed` (`HeadsUp`), a peer reporting
`lamp.blind` sets `blind` (`HeadsUp`), a peer whose `now` is more than 30 s off
either way or frozen across checks sets `stale` (`HeadsUp`), and a `!sleeps` host that
has never answered within 120 s sets `overdue` (`HeadsUp`). A host that
answered before and missed two asks in a row is a heads-up, so an upgrade
over there is not; one with `sleeps = true` is off or asleep and lights
nothing. `rh doctor` probes `remote.listen` and every configured host in
`[[remote.hosts]]`. The Network tab lists the hosts.

When `remote.switchyard` is enabled (the default), the daemon also watches
`yard.sock` (`remote.switchyard_socket` overrides it) for linked Switchyard
peers carrying a Roundhouse `health` view. It asks for the `peers`
subscription, which says only how each linked machine is, and for
Switchyard's whole snapshot from one too old to have it. A linked peer
follows the rules of a configured host: down after having answered is a
heads-up, and so is never having answered within 120 s of being linked
(`overdue`), unless its name is in `remote.switchyard_sleeps`, for a machine
that is often off. A peer Switchyard itself has lost, or every peer while
Switchyard's own socket is gone or has said nothing for 100 s, is `unseen`:
nobody knows how it is, so it lights nothing, keeps its acknowledgements and
is named under "other machines" in `lamp.unwatched`. `rh doctor` lists the
peers and which of them are down. Manual `[[remote.hosts]]` entries
win on name collision. Selecting an inspectable peer in the drawer (`[` / `]`,
the fleet pill strip, clicking a `remote:<host>:<key>` reason, or
`rh toggle --host <name>`) sends `{"cmd":"focus","host":"<name>"}`, which
opens an on-demand 1 s stream over Switchyard's read-only link
(`peer_rh_watch`). Closing the drawer or pressing `Esc` once returns focus to
this machine and stops the remote stream. `rh fleet [--json]` lists the local
machine and every remote peer; `rh status --host <name>` queries one peer over
Switchyard. Remote views are read-only (acknowledgements stay on the local
`remote:<host>:<key>` reasons) and overlay the peer's `limits` onto the gauges
and hide the Updates tab when `updates.supported` is false.

Scripts reading `rh status --json` rely on the `lamp` shape (`level`, and
`reasons` with `level`, `text`, `tab` and `key`), and other machines' daemons
on the view, so both change only by adding fields.
`crates/rh-core/testdata/lamp-contract.json` and `view-contract.json` pin
them, the words of `level` included.

## History

Each time what the lamp says changes (its level, which rules are lit at
which level, what is `acked`, the session) the daemon appends one JSON line to
`$ROUNDHOUSE_STATE_DIR/history.jsonl`: time, level, `reasons` and `acked`
with their keys, and the session. A reason whose number changes ("87°C" to
"88°C") is not a change, and a calm start after a restart is not an event
unless the last recorded entry before the restart was not plain calm, in which
case recovery to calm is recorded. The first entry after a start waits until
the lamp has had time to settle (5 s past the longer of 15 s, `attack` and
`sustain`), so a restart does not log a recovery and the same trouble again. Past 1 MiB the file moves to
`history.1.jsonl` and a new one starts. `rh history [--since 24h] [--json]`
prints both lit and acknowledged reasons; the Timeline tab will read it.

The daemon also keeps a day of each vital sign for the chart, one bucket a
minute with its low, high, sum and count: CPU use, CPU temperature, the
first GPU's use, memory, the worst pressure stall and the busier network
direction. Every sample feeds it, drawer open or not. `{"cmd":"trend",
"span":3600}` reads the last `span` seconds (a minute to a day) in `step`
second points (a sixtieth of the span unless asked, never under a minute),
each point's low and high the extremes of its readings and its mean their
mean. It is written to `trend.json` every ten minutes and on the way out
(SIGTERM and SIGINT included), each minute as `[time, low, high, sum,
count]`, so an upgrade or a reboot keeps the day; minutes older than a day are dropped on load.

## Recording sessions

`rh session on` starts a recording session and `rh session off` ends it (the
drawer's session line ends it too). While one is on, audio dropouts and
loud fans count toward the lamp (see its rules), PipeWire's profiler stays
bound, and the lamp keeps its color: a session is not an alarm. The session
is kept in `$ROUNDHOUSE_STATE_DIR/session.json`, so it survives a daemon
restart.

### Audio

`collect/audio.rs` reads `/proc/asound`: each running PCM substream with its
card, direction, rate, format and owning process, and the hardware MIDI
clients. When an app holds a device itself (a DAW on raw ALSA), one period is
its latency; behind PipeWire, ALSA's buffer says nothing about what an app
hears, so the drawer shows PipeWire's quantum instead.

`collect/pipewire.rs` speaks PipeWire's native protocol over its socket with
no library: `Core.Hello`, `Client.UpdateProperties`, `Core.GetRegistry`, then
`Registry.Bind` on the `PipeWire:Interface:Profiler` global, answering
`Core.Ping` with `Pong`. Each profile event carries the driver's clock
(quantum and rate), its DSP load and its running xrun count; xruns in the last
minute are the deltas. Binding the profiler turns profiling on in the graph,
so the watcher connects only while the drawer is open or a session is on and
hangs up otherwise. Without PipeWire the graph line is hidden.

With `session.auto`, a recording app (a capture stream on a card listed in
`session.cards`, or any card when the list is empty) starts a session, which
ends 30 s after the recording stops. `rh session off` ends it until the next
recording.

## Protocol

Newline-delimited JSON on the socket, one request per line, one reply per
request.

```json
{"cmd":"ping"}
{"cmd":"snapshot","full":false,"host":"rime"}
{"cmd":"toggle","anchor":{"monitor":"DP-2","edge":"bottom","x":2310,"y":1428,"width":2560,"height":1440,"reserved":[0,0,0,24],"center":false},"tab":"storage","host":"rime"}
{"cmd":"show","anchor":null}
{"cmd":"focus","host":"rime"}
{"cmd":"hide"}
{"cmd":"board_visible","visible":true,"tab":"machine"}
{"cmd":"subscribe","kind":"board"}
{"cmd":"subscribe","kind":"bar"}
{"cmd":"subscribe","kind":"lamp"}
{"cmd":"subscribe","kind":"remote_board"}
{"cmd":"session","on":true}
{"cmd":"ack","key":"fs:/data","secs":604800}
{"cmd":"unack","key":"fs:/data"}
{"cmd":"trend","span":86400}
{"cmd":"smart_history","host":"rime"}
{"cmd":"quit"}
```

Replies are `{"ok":true}` with optional `snapshot`, `trend`, `smart_history`,
`version` or `error`.
`ack` without `secs` lasts until the condition clears or worsens in rank; both
`ack` and `unack` reply with the snapshot after (or error with state reverted if
persisting fails). `session` without `on` toggles, and its reply carries the
snapshot after the change. A `ping` reply carries the daemon's `pid`
(`rh doctor` says what it has cost), when it `started` (so `rh history` does
not call a stretch nobody watched calm), `sample_age` (seconds since the last
completed sample, checked by `rh doctor` against 30 s), and `"stale":true` from
a daemon whose binary an upgrade replaced. `snapshot` rejects requests with an
error when no fresh sample has completed within 30 s. `quit` replies, tells
the drawer to quit and exits.

Machines run different versions, so readers are forgiving: an unknown field
is ignored, a missing one gets its default, a `level` this build has never
heard of reads as `heads-up`, and an event it does not know is skipped (a
line the drawer cannot read is skipped too, never a reason to drop the
subscription: `bar_anchor::link`). What
that cannot cover raises `rh_core::protocol::PROTO`, which a `ping` reply,
every snapshot event and the view carry as `proto`. A drawer that meets a
higher one than its own exits and says so in `board.log`; the daemon starts
the installed drawer on the next click. While the daemon is away an open
drawer says so and keeps its last numbers marked as old, and when one is back
it reports again that it is visible.

A `board` subscription receives `{"event":"snapshot","proto":1,"snapshot":{...}}` on
every sample, plus `{"event":"show",...}`, `{"event":"toggle",...}` and
`{"event":"hide"}`, and `{"event":"quit"}` when the daemon is going away
for good. A `board` subscription made before the first sample waits up to 3 s
for it rather than get an empty snapshot. A `bar` subscription receives waybar
JSON lines, already formatted, only when they change; beside waybar's own keys
a line has `rings`, `[cpu, memory, gpu]` from 0 to 1 for a bar that draws
them (Gantry), with -1 where there is no reading and no list at all when the
lamp is offline. A `lamp` subscription receives
`{"event":"lamp","proto":1,"view":{...}}` on connect (when sampled) and
whenever the host name, lamp state or session changes (ignoring clock ticks),
for local bridges such as Switchyard. A `remote_board` subscription receives
`{"event":"snapshot","proto":1,"snapshot":{...}}` without desktop `show`,
`toggle` or `hide` events and elevates sampling to 1 s until all remote
watchers disconnect. Snapshots include optional `limits` carrying the host's
lamp thresholds so remote viewers draw gauges against the host's own limits.
When a toggle arrives and no drawer is
subscribed, the daemon starts `rh-board` (next to `rh`, else on `PATH`) and
holds the show until it subscribes. If it cannot be found, or ends with an
error within 400 ms (a missing library, no display), the reply to the toggle
says why and `rh toggle` exits 1.

## Fleet Operations window (Tier 5 Open Mode)

The bar lamp and 460 px drawer stay focused on 5-second health triage. Pressing
`o` or clicking **Ops** in the drawer header (or running `rh open [--view
fleet|snapshots|storage] [--host NAME]`) opens a single-instance desktop window
(`rh-board --window`, coordinated through `window.sock` and `window.lock` via
`bar_anchor::control`) subscribing to `SubKind::RemoteBoard`:

1. **Fleet Maintenance**: unified sidebar for this machine and Switchyard/TCP
   peers, live preflight readiness checks (`rh preflight --json` combining RAM,
   active Switchyard builds, Logbook recording, Coupler flushing drives, active
   update runs, `/boot` and Snapper baseline, Arch news/merges, and pending
   reboots), safe upgrade orchestration (direct or `confirm_button` override
   when blocked, `--after-job`, update check, `lamproom session reload
   --upgraded --json`, orphan cleanup), and categorized diffs.
2. **Snapshots & Rollback**: `/boot` headroom against `limine-snapper-sync`,
   baseline snapshot creation, per-config (`root`, `home`, `sites`) list with
   bootable/pinned/pre-post/timeline filters, side-by-side status diffs,
   pin/unpin, and guarded prune (blocks `#0`, active, default, and pinned
   snapshots).
3. **Storage & Write-Amp**: per-drive SMART endurance cards with Cairo daily
   write charts (using `Ink::of` for all themes), per-cgroup/process I/O write
   attribution, and top growing directories with expandable child breakdowns.

## Upgrades

Installing a new `rh` replaces the file (`install` and `cargo install` write
a new one), and Linux then shows a running copy's `/proc/self/exe` as
`<path> (deleted)`. That is how each process knows it runs old code, and
`rh_core::paths::exe` strips the suffix to find the new binary:

- The daemon checks at the top of every sample, so within a tick of an
  install (5 seconds with the drawer closed) it sends the drawer `quit` and
  exits 0.
- `ping` replies `stale: true` from a replaced daemon. Commands that talk to
  the daemon (`toggle`, `show`, `hide`, `session`) ping first and swap a
  stale daemon for the new one before they send, so the first click after
  an install already reaches new code.
- `rh bar` re-executes itself in the same process (waybar keeps its pipe)
  when its stream ends and its own binary was replaced, and the new bar
  starts the new daemon. A bar whose daemon is missing starts one at most
  every 10 seconds.
- The drawer exits on `quit`; the daemon starts the new one on the next
  click. Every way out (`quit`, a newer protocol, new tabs or a new look,
  SIGTERM or SIGINT) gives the mouse binds back to the compositor first
  (`bar_anchor::drawer`), or they would outlive the drawer.

`rh restart` does the same by hand: it sends `quit`, waits for that daemon's
end of the socket to close, and starts a new one.

Whichever command finds no daemon starts one. Where `roundhouse.service` is
enabled or running, that is `systemctl --user start` (`bar_anchor::systemd`):
a daemon started by a bar's module would live in the bar's control group and
end with it. Elsewhere, and in a dev run with its own
`ROUNDHOUSE_RUNTIME_DIR`, it is a process in its own session.

A daemon from 0.3 does not know `quit` and has to be stopped once with
`pkill -f 'rh daemon'`; its bar modules do not re-execute either, so restart
waybar once too.

## Keyboard

| Key | Action |
|---|---|
| <kbd>1</kbd>-<kbd>9</kbd> | Tab by position |
| <kbd>Tab</kbd>, <kbd>→</kbd>, <kbd>l</kbd> | Next tab |
| <kbd>Shift</kbd>+<kbd>Tab</kbd>, <kbd>←</kbd>, <kbd>h</kbd> | Previous tab |
| <kbd>[</kbd>, <kbd>]</kbd> | Previous, next machine |
| <kbd>Esc</kbd> | Back to this machine, then close |

These are the keys every bar drawer shares (`bar_anchor::keys`): Esc steps
back, then closes; Tab, Shift+Tab and 1-9 switch tabs; letters never fire
with Ctrl, Alt or Super held. The arrows, <kbd>h</kbd> and <kbd>l</kbd> are
Roundhouse's own on top of them. Holding a key steps one tab, not one per
repeat.
