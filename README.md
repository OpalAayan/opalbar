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

Assuming you already have **`ironbar`** installed, install the required build tools, runtime packages, helper apps, and fonts before running `make install`:

### 1. Official Repositories (`pacman`)

```bash
sudo pacman -S --needed \
  rust base-devel pkgconf gtk4 gtk4-layer-shell cairo gdk-pixbuf2 glycin glycin-gtk4 \
  python python-gobject glib2 curl \
  pipewire pipewire-pulse wireplumber libpulse pavucontrol \
  bluez bluez-utils blueberry \
  networkmanager brightnessctl power-profiles-daemon upower dunst wl-clipboard \
  rofi baobab btop hyprlock hyprpicker kitty mission-center \
  ttf-jetbrains-mono-nerd
```

<details>
<summary>Breakdown by category</summary>

- **Build dependencies (`music-widget`):** `rust` (or `rustup`), `base-devel`, `pkgconf`, `gtk4`, `gtk4-layer-shell`, `cairo`, `gdk-pixbuf2`, `glycin`, `glycin-gtk4`
- **Widget runtime:** `python`, `python-gobject`, `glib2`, `curl`, `pipewire`, `pipewire-pulse`, `wireplumber`, `libpulse` (`pactl`), `pavucontrol`, `bluez`, `bluez-utils` (`bluetoothctl`), `blueberry`, `networkmanager` (`nmcli`, `nmtui`), `brightnessctl`, `power-profiles-daemon`, `upower`, `dunst` (`dunstify`), `wl-clipboard` (`wl-copy`)
- **Bar launcher & helper apps (`config.json` / scripts):** `rofi`, `baobab`, `btop`, `hyprlock`, `hyprpicker`, `kitty`, `mission-center`
- **Fonts:** `ttf-jetbrains-mono-nerd` (`JetBrainsMono Nerd Font Propo` / `JetBrainsMono Nerd Font`)

</details>

### 2. AUR Packages (`yay` / `paru`)

```bash
yay -S --needed wl-gammarelay-rs wattage proton-vpn-cli
```

- `wl-gammarelay-rs` — Night Light color-temperature daemon
- `wattage` — Battery details popup app
- `proton-vpn-cli` — Optional, for the Proton VPN quick-toggle tile

### 3. System Services

Enable the core daemons if they are not already running:

```bash
sudo systemctl enable --now NetworkManager bluetooth power-profiles-daemon upower
```

---

## Installation & `Makefile` Targets

All targets work both with and without `sudo` (when invoked via `sudo make ...`, files are installed to the invoking user's `~/.config/ironbar` and `~/.local/bin` with proper ownership):

```bash
# 1. Verify build & runtime dependencies
make check-deps

# 2. Build music-widget (out-of-tree), install binary to ~/.local/bin,
#    copy dotfiles to ~/.config/ironbar, validate config.json, and reload Ironbar
make install
```

Available targets:

- `make check-deps` — Verify required CLI tools and `pkg-config` libraries (`gtk4`, `gtk4-layer-shell-0`, `cairo`)
- `make build` — Compile `music-widget` release binary out-of-tree under `/tmp`
- `make install` — Build & install `~/.local/bin/music-widget`, install dotfiles to `~/.config/ironbar`, validate `config.json`, and reload/start Ironbar
- `make reload` — Reload running Ironbar (or start it if not running)
- `make clean` — Remove any local build artifacts and Python caches (`target/`, `__pycache__/`, `*.pyc`)
- `make uninstall` — Stop running widget daemons/watchers and remove `~/.local/bin/music-widget`

