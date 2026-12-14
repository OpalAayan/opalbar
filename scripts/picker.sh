#!/usr/bin/env bash

# Small delay so popup can close cleanly before hyprpicker grabs the screen
sleep 0.15

ICON_FILE="${XDG_RUNTIME_DIR:-/tmp}/ironbar-color-icon.png"

# 1. Pick the color
color=$(hyprpicker 2>/dev/null)

# 2. Check if a color was picked (user didn't press ESC)
if [[ -n "$color" ]]; then
    # Copy to clipboard
    if command -v wl-copy >/dev/null 2>&1; then
        printf '%s' "$color" | wl-copy
    fi

    # Generate a CIRCULAR icon (supports ImageMagick v7 magick or v6 convert)
    rm -f "$ICON_FILE"
    if command -v magick >/dev/null 2>&1; then
        magick -size 48x48 xc:none -fill "$color" -draw "circle 24,24 47,24" "$ICON_FILE" 2>/dev/null
    elif command -v convert >/dev/null 2>&1; then
        convert -size 48x48 xc:none -fill "$color" -draw "circle 24,24 47,24" "$ICON_FILE" 2>/dev/null
    fi

    # Send the notification with the new icon if generated
    if command -v notify-send >/dev/null 2>&1; then
        if [[ -f "$ICON_FILE" ]]; then
            notify-send -t 2000 -i "$ICON_FILE" "Copied" "$color"
        else
            notify-send -t 2000 "Copied" "$color"
        fi
    fi
fi
