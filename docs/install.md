# Installing Wayroom

## Quick install

For Linux x86_64 and ARM64 with glibc, run the following as your regular user. On [NixOS](#nixos) use the flake. For older systems that cannot run binaries built on Ubuntu 24.04, [build from source](#from-source).

```sh
(
  installer=$(mktemp) || exit 1
  trap 'rm -f "$installer"' EXIT
  url=https://github.com/kakxem/wayroom/releases/latest/download
  curl -fsSL "$url/install.sh" -o "$installer" && sh "$installer"
)
```

The installer selects the archive for your CPU, checks its SHA-256 and installs the binary and documentation. The binary includes a skill you can install separately. It leaves system packages and agent settings alone. If a library is missing, install the [runtime packages](#runtime-packages) and retry.

```sh
export PATH="$HOME/.local/bin:$PATH"
wayroom doctor
```

Keep the PATH setting in your shell profile if needed. [Try a screenshot](usage.md#try-it) to verify rendering.

## Agent setup

1. Check the distribution, architecture and any existing `wayroom` installation. Ask before changing system packages.
2. Follow [Quick install](#quick-install) for your distribution. If a compatible binary is unavailable, [build from source](#from-source).
3. Run `wayroom doctor` in the agent’s environment. Report missing dependencies separately from optional features. A missing host display is normal on a headless server.
4. If the agent supports skills, check `wayroom skill status`. When asked to install the [agent skill](#agent-skill), review it with `wayroom skill show` and install it in the directory the agent reads. Leave existing links and local edits alone.
5. For optional [MCP access](usage.md#connect-an-agent), use the absolute path returned by `command -v wayroom` and the stdio arguments `--session agent mcp`. Give concurrent agents different session names.

## Agent skill

The skill teaches agents how to use screenshots, accessibility and input through the CLI or MCP. Installing it works offline and leaves MCP settings alone. For agents that read `~/.agents/skills`, run

```sh
wayroom skill show
wayroom skill install
wayroom skill status
```

For another location, pass the **parent** directory. For example, `wayroom skill install --dir ~/.claude/skills` writes `~/.claude/skills/wayroom/SKILL.md`. Use the same `--dir` for status, updates and removal. Start a new agent session after changes.

- `wayroom skill show` prints the exact instructions bundled with this binary, even before installation.
- `wayroom skill install` also refreshes a previous installation. Wayroom keeps a local snapshot in `.wayroom-installed` to detect edits.
- `wayroom skill status` compares the installed skill to the current binary. It does not check GitHub.
- `wayroom skill uninstall` removes the managed files and leaves unrelated files in place.

Wayroom refuses to replace or remove locally edited skills, external directories and symlinks. If Home Manager manages the link, update the linked source through your configuration.

## Runtime packages

Desktop systems may already have these. On minimal systems install the libraries, a graphics driver and fonts first. These examples use Mesa. Install the apps you want to run separately.

**Ubuntu 24.04 / Debian 13**

```sh
sudo apt install libwayland-client0 libwayland-server0 libxkbcommon0 libgbm1 libpixman-1-0 \
  libegl1 libgles2 libegl-mesa0 libgl1-mesa-dri dbus-daemon at-spi2-core \
  fontconfig fonts-dejavu-core ca-certificates curl coreutils tar gzip
```

**Fedora**

```sh
sudo dnf install libwayland-client libwayland-server libxkbcommon libglvnd-egl \
  libglvnd-gles mesa-libgbm mesa-libEGL mesa-dri-drivers libdrm pixman systemd-libs \
  dbus-daemon at-spi2-core fontconfig dejavu-sans-fonts ca-certificates curl tar gzip
```

**Arch Linux**

```sh
sudo pacman -Syu --needed wayland libxkbcommon libglvnd mesa libdrm pixman systemd-libs \
  dbus at-spi2-core fontconfig ttf-dejavu ca-certificates curl tar gzip
```

For X11 apps install `xwayland` (Ubuntu/Debian), `xorg-x11-server-Xwayland` (Fedora) or `xorg-xwayland` (Arch). Recording requires FFmpeg with a supported H.264 encoder.

## NixOS

The flake supplies the runtime dependencies. Install it in your profile so the agent can launch Wayroom later.

```sh
nix profile add github:kakxem/wayroom
wayroom doctor
```

With a local checkout, use `nix profile add .` instead. For a one-time check without installing, run `nix run . -- doctor` in the checkout.

## From source

Install current stable [Rust and Cargo](https://rustup.rs/), the [runtime packages](#runtime-packages) and the build dependencies for your distribution.

```sh
# Ubuntu / Debian
sudo apt install build-essential pkg-config git libwayland-dev libxkbcommon-dev \
  libegl-dev libgles-dev libgbm-dev libdrm-dev libudev-dev libpixman-1-dev
```

```sh
# Fedora
sudo dnf install gcc git pkgconf-pkg-config wayland-devel libxkbcommon-devel \
  libglvnd-devel mesa-libgbm-devel libdrm-devel systemd-devel pixman-devel
```

```sh
# Arch Linux
sudo pacman -Syu --needed base-devel git systemd
```

Skip the first two commands if you are already in the repository root. Cargo fetches dependencies including [Smithay](https://github.com/Smithay/smithay), the Wayland compositor library used by Wayroom.

```sh
git clone https://github.com/kakxem/wayroom.git
cd wayroom
sh install.sh --source
~/.local/bin/wayroom doctor
```

## Specific versions and offline installs

The installer attached to each GitHub release is pinned to that release. To choose a version, replace `latest/download` in the quick install URL with `download/TAG`, using the full tag including its leading `v`.

With the repository’s own `install.sh`, use `sh install.sh --repo kakxem/wayroom` for the latest binary. Set `WAYROOM_VERSION` to an exact tag when using this local script.

For offline installation put the matching `.tar.gz.sha256` next to the archive and run:

```sh
sh install.sh --archive "wayroom-linux-$(uname -m).tar.gz"
```

SHA-256 detects corruption. Verify the source of both files yourself. The installer checks the executable before installing it.

## Updates

Use the same method you used to install Wayroom. Finish recordings and save work before restarting daemons. Stopping a session closes its applications.

| Installation | Update |
| --- | --- |
| Prebuilt binary | Repeat [Quick install](#quick-install) to get the latest release. Reuse any custom install paths. |
| Source checkout | From a clean checkout, run `git pull --ff-only` and then `sh install.sh --source`. |
| Nix profile | Check the package name with `nix profile list`, then run `nix profile upgrade wayroom` using that name. |
| Pinned flake input | Update the Wayroom input in your flake and rebuild the profile or system that uses it. |
| Local development wrapper pointing to `target/release/wayroom` | From the updated checkout, run `nix develop -c cargo build --release --locked`. |

Check `wayroom --version` and `wayroom doctor`. The shell installer and doctor report the skill status in the default directory. For a custom location, run `wayroom skill status --dir PATH`. If an update is available, review `wayroom skill show` and rerun `wayroom skill install` with the same directory. Restart any running Wayroom daemons and reconnect your MCP client when ready. Existing processes keep the old code until restarted.

## Paths and diagnostics

- Default executable: `~/.local/bin/wayroom`. The shell installer uses `WAYROOM_INSTALL_DIR` first, then `XDG_BIN_HOME`, then the default.
- Default docs and skill: `~/.local/share/doc/wayroom/`. By default this is `../share/doc/wayroom` relative to the binary directory. Override with `WAYROOM_DOC_DIR`. Use [Agent skill](#agent-skill) to enable discovery.
- Run `wayroom doctor` from the same environment as the agent. If the binary fails to load, inspect missing libraries with `ldd "$(command -v wayroom)"`.
- On a server without a desktop, a missing host display is expected. Use a login session with a private writable XDG_RUNTIME_DIR. For an isolated shell without one, run `export XDG_RUNTIME_DIR="$(mktemp -d)"` and keep that directory for the lifetime of the daemon. A render node is optional with a working surfaceless EGL driver. Try a capture to verify rendering.
- To uninstall, stop your sessions, run `wayroom skill uninstall` if you installed the skill, then remove the executable, documentation and any MCP entry.

## Development

Run `cargo test --locked` or `nix develop -c cargo test --locked`. The integration suite uses a release build, Bun, Node, a nested compositor, Ghostty, Nautilus, XWayland and X11 test clients. Run `bun tests/e2e.ts` in an environment with these on PATH.
