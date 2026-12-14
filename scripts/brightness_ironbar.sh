#!/usr/bin/env bash

set -uo pipefail

# --- Configuration ---
STEP="3%"
NOTIF_ID=5555
APPNAME="brightness_overlay"
action="${1:-get}"

# --- Action Handling ---
if [[ "$action" == "up" ]]; then
  brightnessctl -c backlight set "+$STEP" -q 2>/dev/null || true
elif [[ "$action" == "down" ]]; then
  brightnessctl -c backlight set "$STEP-" -q 2>/dev/null || true
elif [[ "$action" == "set" && -n "${2:-}" ]]; then
  val="${2%.*}"
  if [[ "$val" =~ ^[0-9]+$ ]]; then
    (( val < 1 )) && val=1
    (( val > 100 )) && val=100
    brightnessctl -c backlight set "${val}%" -q 2>/dev/null || true
  fi
fi

# --- Get Current State ---
bright=$(brightnessctl -c backlight -m 2>/dev/null | awk -F, 'NR==1 {print substr($4, 1, length($4)-1)}' || true)
if [[ ! "$bright" =~ ^[0-9]+$ ]]; then
  bright=100
fi

# --- Icon Logic ---
if [ "$bright" -gt 66 ]; then
  icon="󰃠"
  class="high"
elif [ "$bright" -gt 33 ]; then
  icon="󰃟"
  class="medium"
else
  icon="󰃞"
  class="low"
fi

# --- Notification ---
if [[ "$action" == "up" || "$action" == "down" || "$action" == "notify" ]]; then
  if command -v dunstify >/dev/null 2>&1; then
    dunstify -a "$APPNAME" -u low -r "$NOTIF_ID" \
      -h int:value:"$bright" \
      -h string:x-dunst-stack-tag:"brightness" \
      "$icon ${bright}%" 2>/dev/null || true
  elif command -v notify-send >/dev/null 2>&1; then
    notify-send -a "$APPNAME" -u low -- "$icon ${bright}%" 2>/dev/null || true
  fi
fi

# --- Output Mode ---
case "$action" in
  percent)
    echo "$bright"
    ;;
  icon)
    echo "$icon"
    ;;
  get|status)
    echo "$icon ${bright}%"
    ;;
  up|down|set|notify)
    ;;
  json)
    tooltip="Brightness: ${bright}%"
    echo "{\"text\": \"$icon ${bright}%\", \"tooltip\": \"$tooltip\", \"class\": \"$class\", \"percentage\": $bright}"
    ;;
  *)
    echo "$icon ${bright}%"
    ;;
esac
