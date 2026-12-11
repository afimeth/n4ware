#!/usr/bin/env bash
# llm-seat: a headless Wayland session (labwc) with its own Firefox, driven
# over Marionette on 127.0.0.1:2828. It has no outputs on the real screen and
# never touches the owner's keyboard focus.
#   start.sh [url]     start (no-op if already running)
#   start.sh stop      stop
D="$HOME/.local/share/llm-seat"
PIDF="$D/labwc.pid"

if [ "$1" = "stop" ]; then
  [ -f "$PIDF" ] && kill "$(cat "$PIDF")" 2>/dev/null
  rm -f "$PIDF"
  exit 0
fi

if [ -f "$PIDF" ] && kill -0 "$(cat "$PIDF")" 2>/dev/null; then
  echo "already running (pid $(cat "$PIDF"))"
  exit 0
fi

URL="${1:-about:blank}"
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
export XDG_CURRENT_DESKTOP=wlroots
unset DISPLAY WAYLAND_DISPLAY

nohup labwc -s "env MOZ_ENABLE_WAYLAND=1 GNOME_ACCESSIBILITY=1 firefox --no-remote --new-instance --profile $D/profile --marionette $URL" \
  >"$D/labwc.log" 2>&1 &
echo $! >"$PIDF"
echo "started (pid $!)"
