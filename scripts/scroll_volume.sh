#!/usr/bin/env bash

# ═══════════════════════════════════════════════════════════════
#  🔊 Scroll Volume Control - Throttled & Optimized
#  Usage: ./scroll_volume.sh [up|down]
# ═══════════════════════════════════════════════════════════════

set -uo pipefail

action="${1:-}"
[[ -z "$action" || ! "$action" =~ ^(up|down)$ ]] && exit 1

APPNAME="volume_overlay"
NOTIF_ID=9991
STEP=3
MAX_VOL=275

# --- Simple Throttle: Skip if called too recently ---
RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
THROTTLE_FILE="$RUNTIME_DIR/ironbar-vol-throttle"
THROTTLE_MS=30  # Minimum ms between wpctl calls

now_ms=$(($(date +%s%N) / 1000000))
if [[ -r "$THROTTLE_FILE" ]]; then
    IFS= read -r last_ms < "$THROTTLE_FILE" 2>/dev/null || last_ms=""
    if [[ "$last_ms" =~ ^[0-9]+$ ]] && ((now_ms - last_ms < THROTTLE_MS)); then
        exit 0
    fi
fi
mkdir -p "$RUNTIME_DIR"
if tmp=$(mktemp "$RUNTIME_DIR/.ironbar-vol-throttle.XXXXXX" 2>/dev/null); then
    printf '%s\n' "$now_ms" >"$tmp" && mv -f "$tmp" "$THROTTLE_FILE"
fi

# --- Get volume ONCE ---
vol_out=$(wpctl get-volume @DEFAULT_AUDIO_SINK@ 2>/dev/null) || exit 1
vol=$(LC_ALL=C awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^[0-9]+(\.[0-9]+)?$/) { printf "%.0f", $i * 100; exit } }' <<< "$vol_out")
[[ "$vol" =~ ^[0-9]+$ ]] || exit 1
muted=""
[[ "$vol_out" == *"[MUTED]"* ]] && muted="[MUTED]"

# --- Handle Volume ---
case $action in
    up)
        wpctl set-volume -l 2.75 @DEFAULT_AUDIO_SINK@ "${STEP}%+" 2>/dev/null || exit 1
        vol=$((vol + STEP))
        ((vol > MAX_VOL)) && vol=$MAX_VOL
        ;;
    down)
        if ((vol > 100)); then
            wpctl set-volume @DEFAULT_AUDIO_SINK@ 1.0 2>/dev/null || exit 1
            vol=100
        else
            wpctl set-volume @DEFAULT_AUDIO_SINK@ "${STEP}%-" 2>/dev/null || exit 1
            vol=$((vol - STEP))
            ((vol < 0)) && vol=0
        fi
        ;;
esac

# --- Icons ---
if [[ "$muted" == "[MUTED]" ]]; then
    icon="󰖁"
    text="Muted"
else
    if [ "$vol" -gt 100 ]; then icon="";
    elif [ "$vol" -eq 100 ]; then icon="";
    elif [ "$vol" -ge 60 ]; then icon="󱑽";
    elif [ "$vol" -ge 42 ]; then icon="";
    elif [ "$vol" -ge 1 ]; then icon="";
    else icon=""; fi
    text="$vol%"
fi

# --- Send Notification ---
if command -v dunstify >/dev/null 2>&1; then
    dunstify -a "$APPNAME" -u low -r "$NOTIF_ID" \
             -h int:value:"$vol" \
             -h string:x-dunst-stack-tag:"volume" \
             "$icon $text" 2>/dev/null || true
elif command -v notify-send >/dev/null 2>&1; then
    notify-send -a "$APPNAME" -u low -- "$icon $text" 2>/dev/null || true
fi
