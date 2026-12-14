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

## Installation & `Makefile` Targets

Run all `make` targets as your **regular user** (do **not** run with `sudo`):

```bash
# 1. Verify ironbar, build tools, pkg-config libs, Python GTK4 GI, and helper tools
make check-deps

# 2. Run repository validation, lints, and Rust unit tests
make check

# 3. Check deps, build music-widget out-of-tree, install binary to ~/.local/bin,
#    and stage clean runtime dotfiles into ~/.config/ironbar (does not launch Ironbar)
make install
```

Available targets:

- `make check-deps` — Verify `ironbar`, required CLI tools, `pkg-config` libraries (`gtk4`, `gtk4-layer-shell-0`, `cairo`, `libpulse`), Python GTK4 GI bindings (`libgtk4-layer-shell.so`), and optional helpers
- `make check` — Validate `config.json`, check bash/Python syntax, check `cargo fmt`, run `cargo clippy --all-targets -- -D warnings`, and run `cargo test`
- `make build` — Compile `music-widget` release binary out-of-tree under `${XDG_CACHE_HOME:-~/.cache}/opalbar/target`
- `make install` — Run `check-deps` + `build`, install `~/.local/bin/music-widget`, and cleanly deploy only runtime dotfiles into `~/.config/ironbar` (without starting or reloading Ironbar)
- `make reload` — Reload an already-running Ironbar instance (never auto-starts Ironbar)
- `make clean` — Remove build artifacts and Python caches (`target/`, build cache, `__pycache__/`, `*.pyc`)
- `make uninstall` — Stop running widget daemons/watchers and remove `~/.local/bin/music-widget` and build cache
