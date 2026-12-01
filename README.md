# cosmic-comp (fork: premium window open/close animations)

Compositor for the COSMIC desktop environment.

This is a fork of [pop-os/cosmic-comp](https://github.com/pop-os/cosmic-comp)
(at the `epoch-1.11.0` tag, matching **COSMIC 1.11.0** on **Pop!_OS 26.04**)
with one addition: **premium, physics-based open and close window animations**.

## What's new

### Open animation
When a window appears on screen it springs in: a **critically-damped spring**
(the same `Spring` implementation that drives COSMIC's workspace-gesture
physics, originally from Niri) scales the window from **94% to 100%** around
its center, while the window fades in over the first ~120ms. The spring is
tuned to settle in roughly **230ms** — quick enough to never feel slow, with
the organic deceleration of a spring rather than a canned easing curve.

Because the transform is applied at render time only, the window is **fully
interactive the instant it opens** — no input delay, exactly like stock COSMIC.

Works for floating windows, tiled windows (the tile itself grows around its
center, so the window settles exactly into its final position), stacks and
sticky windows, on all outputs.

### Close animation
When a window is closed, the compositor takes a **GPU snapshot** of its last
frame — contents *and* shadow — while the client's buffer is still alive, then
fades the snapshot out over **150ms** with a subtle scale-down to **96%**,
while the remaining windows rearrange underneath. This is the same approach
used by macOS and GNOME.

### Engineering notes

- Both animations follow the pattern cosmic-comp already uses for its own
  workspace/minimize animations: the state is a single `Instant`, the
  transform is evaluated from `Instant::now()` at render time, and
  `Shell::animations_going` keeps the render loop ticking until the animation
  settles. No new timers, threads or config.
- Everything is **best effort with a safe fallback**: if a snapshot can't be
  taken (e.g. on exotic multi-GPU setups where the snapshot texture lives on
  a different GPU context), the window simply closes instantly — never a
  visual glitch, never a crash.
- Windows that are not visible (opening on a background workspace, minimized
  windows, fullscreen maps) intentionally get no animation.
- Snapshot textures are capped at 4096px per side, so even huge windows can
  never exhaust GPU memory.
- No configuration, no new dependencies, ~600 lines of diff. It just works.

## Building on Pop!_OS 26.04

Dependencies (Pop!_OS 26.04 package names):

```sh
sudo apt install just cargo rustc libxkbcommon-dev libinput-dev libudev-dev \
    libgbm-dev libegl1-mesa-dev libseat-dev libdisplay-info-dev libsystemd-dev \
    libei-dev libpixman-1-dev libclang-dev clang
```

Build (release profile; a debug build via `just build-debug` also works and
compiles much faster):

```sh
git clone https://github.com/<you>/cosmic-comp.git
cd cosmic-comp
just build-release
```

## Testing on your COSMIC desktop

Two safe ways to try it, in order of preference:

### Option A — side-by-side session (recommended)

Install as a *second* session; your stock COSMIC session stays untouched:

```sh
sudo just install-bare-session
```

Then log out. At the login screen (session picker), you'll find **COSMIC (bare
session)** next to the regular COSMIC entry — the bare session uses the
custom binary. Pick it to test the animations. Switch back any time by
logging into the regular session.

To remove it again:

```sh
sudo just uninstall-bare-session
sudo just uninstall
```

### Option B — swap the binary

Back up the original, install the new binary, log out and back in:

```sh
sudo cp /usr/bin/cosmic-comp /usr/bin/cosmic-comp.orig
sudo install -Dm0755 target/release/cosmic-comp /usr/bin/cosmic-comp
```

Roll back with:

```sh
sudo mv /usr/bin/cosmic-comp.orig /usr/bin/cosmic-comp
```

Note: `apt` may overwrite the binary again whenever the `cosmic-comp` package
is updated, which effectively uninstalls the fork.

If anything ever goes wrong enough that the session won't start, switch to a
TTY with `Ctrl+Alt+F3`, log in, restore the backup (`sudo mv
/usr/bin/cosmic-comp.orig /usr/bin/cosmic-comp`) and reboot.

## Reporting issues

Animation-specific issues are welcome in this fork. Please include your GPU
(`lspci | grep -i vga`), whether the window was Wayland or X11 (`xeyes` shows
up = X11 support working), and whether it was tiled, floating, maximized or
fullscreen.

## Development

This project uses [just](https://github.com/casey/just) as a command runner.

### Available Commands

#### Building
- `just build-debug` - Compile with debug profile
- `just build-release` - Compile with release profile (default)
- `just build-vendored` - Compile release profile with vendored dependencies
    - Requires vendoring first, which can be done with `just vendor`

#### Code Quality
- `just check` - Run clippy linter with pedantic warnings

#### Installation
- `just install` - Install binary and configuration files
- `just install-bare-session` - Install with bare session files (wayland session, systemd units)
- `just uninstall` - Remove installed files
- `just uninstall-bare-session` - Remove installed files including bare session files

#### Cleanup
- `just clean` - Run `cargo clean`
- `just clean-dist` - Run `cargo clean` and remove vendored dependencies

#### Vendoring
- `just vendor` - Vendor dependencies locally and create vendor.tar
- `just vendor-extract` - Extract vendored dependencies from vendor.tar
