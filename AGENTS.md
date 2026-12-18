# Roundhouse

`docs/design.md` is the spec; the README is the tour. Read the spec section
for whatever you change.

## Crates

- `bar-anchor` is no longer in this repo: it's the shared
  [bar-anchor](https://github.com/Lamproom/bar-anchor) crate, pinned by tag in the root `Cargo.toml`.
  Change it there and move the tag; its `Anchor` JSON must stay
  identical across the apps.
- `rh-core`: collectors (`collect/`), the snapshot model, lamp rules, config,
  the socket protocol and the waybar reader. No UI.
- `rh`: the daemon, CLI and waybar module (one binary, `rh`).
- `rh-board`: the Linux GTK4 layer-shell drawer. The window, its placement
  and its open motion are `bar_anchor::drawer`, shared with the other
  drawers; the pages and their widgets are Roundhouse's own.

## Build and test

`cargo fmt --all -- --check`, `cargo build --workspace --locked`,
`cargo test --workspace --locked` and
`cargo clippy --workspace --all-targets --locked -- -D warnings`. The drawer
needs gtk4-layer-shell; CI builds it with bar-anchor's `gtk4-layer-shell`
action.

Parsers are pure functions over text and are tested against real output
(`/proc/stat`, mountinfo, waybar JSONC, compositor replies). Add a
test with a real sample when you touch one.

`crates/rh/tests/daemon.rs` drives a real daemon in a throwaway directory,
with `ROUNDHOUSE_BOARD=/bin/true` so no drawer opens. The lamp's JSON is a
contract with other machines' daemons and scripts:
`lamp-contract.json` and `view-contract.json` in `crates/rh-core/testdata`
hold every field they may read, and a test fails if one disappears, changes
type or (for `level`) changes its words. Add new fields to the fixtures;
never remove one.

## Release

Tag `vX.Y.Z` after bumping `workspace.package.version` (and `Cargo.lock`) and
the README's version badge and line in a `chore(release)` commit that also
adds the release notes, `docs/releases/X.Y.Z.md`, in plain words for the
user. `.github/workflows/release.yml` calls the release every drawer shares
(bar-anchor's `release.yml`), which builds x86_64 and aarch64 tarballs and
publishes the release with those notes (it fails without the file).

## Isolation

The machine you work on may run an installed Roundhouse. Point a dev build
somewhere else with `ROUNDHOUSE_RUNTIME_DIR` and `ROUNDHOUSE_STATE_DIR` (and
`ROUNDHOUSE_CONFIG_DIR` for a test config).

Upgrading the package upgrades the running daemon, drawer and
bar modules on their own within a tick (docs/design.md, Upgrades);
`rh restart` does it at once.

## Rules

- No subprocesses in the daemon's sampling path. Read `/proc`, `/sys`, a
  socket, or a library loaded at runtime.
- Nothing may stall a sample: network filesystems and other machines get a
  deadline.
- Never touch an automount point that is not mounted.

## When behavior changes

Update in the same commit:

- `docs/design.md` for a new config key, protocol message, collector or lamp
  rule.
- The README for anything a new user meets (CLI, keys, install, config).

Commits are conventional, scoped by area: `anchor`, `core`, `collect`,
`lamp`, `cli`, `daemon`, `board`, `docs`, `ci`.

## Platforms

The suite targets Linux, Windows and macOS. In `docs/assets/suite.toml`,
`platforms` lists where this app works today, `planned` where a port still
has to take it, and `checked` where it must build; CI and the pre-push hook
hold it to `checked`. Building is not working: off Linux the collectors are
empty and the lamp reads `offline`.

- Turn the hook on once per clone: `git config core.hooksPath .githooks`.
  It is a verbatim copy of bar-anchor's `tools/pre-push`, shared by every
  drawer: change it there and copy it here. Before a push it runs
  `cargo fmt --all --check` and clippy (`-D warnings`) for the host and
  every platform checked (needs
  `rustup target add x86_64-pc-windows-gnu aarch64-apple-darwin` and, for
  crates with C code, `mingw-w64-gcc`). Fix any failure there rather than
  pushing past it with `--no-verify`.
- Code for one platform goes behind `#[cfg(...)]`, helpers included: a
  function only Linux calls is dead code on Windows, and `-D warnings` fails
  the build there.
- A test that needs something one platform has (a Linux-only binary, Unix
  socket behavior, a POSIX shell, a path layout) is gated with `#[cfg(...)]`
  or skips elsewhere.

## The installed copy

This desk runs the released package, `lamproom-roundhouse-bin` from
[Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds), in `/usr/bin`. After a
release is published:

```sh
gh workflow run update.yml -R Lamproom/pkgbuilds   # or wait up to two hours
paru -Sy --pkgbuilds && paru -S lamproom-roundhouse-bin
```

Never copy a build into `~/.local/bin`: a shell would find that one and the
bar the other. Test a build from `target/`, isolated as above.
