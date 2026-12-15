# Opalbar

Opalbar = [ironbar](https://github.com/JakeStanger/ironbar) + dotfiles for [opaldots](https://github.com/OpalAayan/opaldots)

A modular status bar configuration repository fetched during `opaldots` installation, combining a customized Ironbar layout with lightweight, event-driven GTK4 (`gtk4-layer-shell`) popup widgets.

## Included Widgets & Components

- **Music / Media Widget** (`scripts/music_widget/`, installed to `~/.local/bin/music-widget`) — Built in Rust (`gtk4`, `gtk4-layer-shell`, `cairo-rs`, `zbus`). Features multi-source MPRIS player cards, album art caching, a Material 3 Expressive wavy Cairo seek bar, per-app PipeWire volume sliders, and compact inline bar controls.
- **Bluetooth Widget** (`scripts/bt_widget.py`, `scripts/bt_backend.py`) — GTK4 popup powered by BlueZ D-Bus + `bluetoothctl` with device details, MAC entry, reconnect/retry handling, and event-driven bar watchers.
- **NetworkManager Widget** (`scripts/net_widget.py`, `scripts/net_backend.py`) — GTK4 popup using `nmcli` + `/proc/net/dev` with smart Ethernet/Wi-Fi/VPN state detection, live RX/TX bit speeds, Wi-Fi scanning, password reveal toggle, saved profile management, and details view.
- **Volume Mixer Widget** (`scripts/vol_widget.py`) — GTK4 PipeWire/PulseAudio mixer with output sink switching and per-application stream volume sliders.
- **Control Center Widget** (`scripts/cc_widget.py`) — Unified quick-settings panel covering brightness (`sysfs` + `brightnessctl`), audio (`pactl`/`wpctl`), Night Light (`wl-gammarelay-rs`), UPower battery readout, NetworkManager, Bluetooth, Proton VPN toggle, and `power-profiles-daemon`.

---

## Arch Linux Dependencies

Install **`ironbar`** (via AUR, Cargo, or `~/.local/bin/ironbar`) along with the required build tools, runtime packages, helper apps, and fonts before running `make install`:

### 1. Official Repositories (`pacman`)

```bash
sudo pacman -S --needed \
  rust base-devel pkgconf gtk4 gtk4-layer-shell cairo gdk-pixbuf2 glycin glycin-gtk4 \
  python python-gobject glib2 curl jq iproute2 \
  pipewire pipewire-pulse wireplumber libpulse pavucontrol \
  bluez bluez-utils blueberry \
  networkmanager brightnessctl power-profiles-daemon upower dunst wl-clipboard \
  rofi baobab btop kitty hyprlock hyprpicker mission-center imagemagick \
  ttf-jetbrains-mono-nerd
```

<details>
<summary>Breakdown by category</summary>

- **Build dependencies (`music-widget`):** `rust` (or `rustup`), `base-devel`, `pkgconf`, `gtk4`, `gtk4-layer-shell`, `cairo`, `gdk-pixbuf2`, `glycin`, `glycin-gtk4`
- **Widget runtime (required):** `ironbar`, `python`, `python-gobject`, `glib2`, `curl`, `jq`, `iproute2` (`ip`), `pipewire`, `pipewire-pulse`, `wireplumber`, `libpulse` (`pactl`), `bluez`, `bluez-utils` (`bluetoothctl`), `networkmanager` (`nmcli`), `brightnessctl`
- **Bar launcher & optional helper apps (`config.json` / scripts):** `dunst` (`dunstify`), `pavucontrol`, `blueberry`, `nmtui` (from `networkmanager`), `power-profiles-daemon`, `upower`, `wl-clipboard` (`wl-copy`), `rofi`, `baobab`, `btop`, `kitty`, `hyprlock`, `hyprpicker`, `mission-center`, `imagemagick` (for color-picker notification swatch)
- **Fonts:** `ttf-jetbrains-mono-nerd` (`JetBrainsMono Nerd Font Propo` / `JetBrainsMono Nerd Font`)

</details>

### 2. AUR Packages (`yay` / `paru`)

```bash
yay -S --needed ironbar-git wl-gammarelay-rs wattage proton-vpn-cli
```

- `ironbar-git` (or an existing `ironbar` binary in `PATH` / `~/.local/bin`) — Status bar daemon
- `wl-gammarelay-rs` — Optional Night Light color-temperature daemon
- `wattage` — Optional Battery details popup app
- `proton-vpn-cli` — Optional Proton VPN quick-toggle CLI

### 3. System Services

Enable the core daemons if they are not already running:

```bash
sudo systemctl enable --now NetworkManager bluetooth power-profiles-daemon upower
```

---

## Installation, `Makefile` & `opalbar` CLI

Running bare `make` or any unknown target is rejected. Only the four explicit installer targets below are allowed:

```bash
# 1. Verify dependencies required/used by the dotfiles (no sudo, no build)
make check

# 2. Check deps, build music-widget, install `opalbar` CLI + binary, and deploy dotfiles
sudo make install

# 3. Remove `opalbar` CLI, music-widget binary, and build cache (keeps ~/.config/ironbar)
sudo make uninstall

# 4. Remove local build artifacts and Python caches (no sudo required)
make clean
```

### `Makefile` Flags

- `STRICT=1` — Treat missing optional helpers or `JetBrainsMono Nerd Font` as check failures
- `BACKUP=1` — Save existing `~/.config/ironbar` to `~/.config/ironbar.bak.<timestamp>` during `sudo make install`
- `RELOAD=1` — Run `opalbar reload` after `sudo make install` finishes
- `PURGE=1` — Also delete `~/.config/ironbar` during `sudo make uninstall`
- `DRY_RUN=1` — Preview actions for `install`, `uninstall`, or `clean` without making changes
- `QUIET=1` — Suppress informational output
- `NO_COLOR=1` — Disable ANSI color output
- Path overrides: `PREFIX=/usr/local`, `CONFIG_DIR=...`, `USER_BIN_DIR=...`, `CARGO_TARGET_DIR=...`

### `opalbar` CLI

`sudo make install` installs `opalbar` to `/usr/local/bin/opalbar` (or run `./opalbar` directly from the repo):

```bash
opalbar --help          # Print short description, commands, flags, and installer targets
opalbar -h
opalbar check           # Check required & optional dotfiles dependencies (read-only)
opalbar status          # Show install paths, config.json validity, and Ironbar/widget state
opalbar reload          # Stop widget daemons and reload a running Ironbar instance
opalbar start           # Start Ironbar detached if not already running
opalbar stop            # Stop Ironbar and running widget daemons
opalbar restart         # Stop and start Ironbar
opalbar --version       # Print version and resolved paths
```

CLI flags: `-h`/`--help`, `-v`/`--version`, `-q`/`--quiet`, `-s`/`--strict`, `--no-color`, `--config <dir>`.
