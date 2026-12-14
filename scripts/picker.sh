#!/usr/bin/env bash

set -uo pipefail

# Small delay so popup can close cleanly before hyprpicker grabs the screen
sleep 0.15

RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
ICON_FILE="$RUNTIME_DIR/ironbar-color-icon.png"

# 1. Pick the color
color=$(hyprpicker 2>/dev/null || true)

# 2. Validate and process picked color
if [[ "$color" =~ ^#[0-9A-Fa-f]{6}$ ]]; then
    if command -v wl-copy >/dev/null 2>&1; then
        printf '%s' "$color" | wl-copy
    fi

    mkdir -p "$RUNTIME_DIR"
    rm -f "$ICON_FILE"
    if command -v magick >/dev/null 2>&1; then
        magick -size 48x48 xc:none -fill "$color" -draw "circle 24,24 47,24" "$ICON_FILE" 2>/dev/null || true
    elif command -v convert >/dev/null 2>&1; then
        convert -size 48x48 xc:none -fill "$color" -draw "circle 24,24 47,24" "$ICON_FILE" 2>/dev/null || true
    fi

    if command -v notify-send >/dev/null 2>&1; then
        if [[ -f "$ICON_FILE" ]]; then
            notify-send -t 2000 -i "$ICON_FILE" -- "Copied" "$color"
        else
            notify-send -t 2000 -- "Copied" "$color"
        fi
    fi
fi
