#!/bin/sh
exec kitty --class btop-floating \
  -o remember_window_size=no \
  -o initial_window_width=80c \
  -o initial_window_height=24c \
  -o window_padding_width=0 \
  -e btop
