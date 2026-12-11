#!/bin/bash
# deploy.sh [node...] — build, then install/upgrade n4ware on every node and restart it.
# Linux nodes run a systemd user unit; Termux nodes run from ~/.termux/boot;
# rooted Android boxes (adbroot) run as root from a Magisk service.d script, installed over adb.
cd "$(dirname "$0")/.."
# Node list and aliases are local config, not part of the repo:
#   deploy/nodes.conf    one node per line: SSH_HOST|ADB_ADDR  NAME  TAILNET_IP  RUST_TARGET  systemd|termux|adbroot  [OWNER_IDLE_S]
#   deploy/aliases.json  {"<iPhone UDID | adb serial>": "<alias>", ...}
# Copy the *.example files next to them and fill in your own values.
CONF=${N4WARE_NODES:-deploy/nodes.conf}
[ -f "$CONF" ] || { echo "missing $CONF (copy deploy/nodes.example.conf)"; exit 1; }
NODES=$(grep -vE '^\s*(#|$)' "$CONF")
SEEDS=$(echo "$NODES" | awk '{printf "%s\"%s\"", (NR>1?",":""), $3}')
AL=$(cat "${N4WARE_ALIASES:-deploy/aliases.json}" 2>/dev/null || echo '{}')
for t in $(echo "$NODES" | awk '{print $4}' | sort -u); do cargo build -q --release --target $t || exit 1; done
T=$(mktemp -d)
while read -r h n ip tgt kind own; do
  [ $# -gt 0 ] && ! echo " $* " | grep -q " $n " && continue
  BIN=target/$tgt/release/n4ware
  # on the owner's own seat (OWNER_IDLE_S > 0) the model's input waits until the owner has been idle that long
  OWN=${own:-0}
  echo "{\"node\":\"$n\",\"ip\":\"$ip\",\"seeds\":[$SEEDS],\"aliases\":$AL,\"owner_idle_s\":$OWN}" > $T/config.json
  if [ "$h" = localhost ]; then
    mkdir -p ~/.config/n4ware/drivers ~/.config/systemd/user
    cp -r deploy/drivers/. ~/.config/n4ware/drivers/; cp $T/config.json ~/.config/n4ware/config.json
    systemctl --user stop n4ware 2>/dev/null; install -m755 $BIN ~/.local/bin/n4ware
    cp deploy/n4ware.service ~/.config/systemd/user/; systemctl --user daemon-reload
    systemctl --user enable --now n4ware >/dev/null 2>&1; sleep 1; echo "$n: $(systemctl --user is-active n4ware)"; continue
  fi
  if [ "$kind" = adbroot ]; then
    adb connect $h >/dev/null 2>&1
    if ! adb -s $h shell true 2>/dev/null; then echo "$n: adb unreachable, skipped"; continue; fi
    R=/data/adb/n4ware
    printf '#!/system/bin/sh\n# n4ware node (installed by deploy.sh)\nwhile [ -z "$(ip -4 addr | grep 100\\.)" ]; do sleep 5; done\n[ -f %s/loop.pid ] && kill $(cat %s/loop.pid) 2>/dev/null; kill $(pidof n4ware) 2>/dev/null\n(while true; do HOME=%s %s/n4ware daemon </dev/null >/dev/null 2>&1; sleep 3; done) </dev/null >/dev/null 2>&1 &\necho $! > %s/loop.pid\n' $R $R $R $R $R > $T/svc.sh
    adb -s $h push -q $BIN /data/local/tmp/n4ware >/dev/null; adb -s $h push -q $T/config.json /data/local/tmp/n4w-config.json >/dev/null
    adb -s $h push -q deploy/drivers/android /data/local/tmp/n4w-android >/dev/null; adb -s $h push -q $T/svc.sh /data/local/tmp/n4w-svc.sh >/dev/null
    echo "$n: $(adb -s $h shell "su -c 'kill \$(pidof n4ware) 2>/dev/null; mkdir -p $R/.config/n4ware/drivers /data/adb/service.d; mv /data/local/tmp/n4ware $R/n4ware; mv /data/local/tmp/n4w-config.json $R/.config/n4ware/config.json; mv /data/local/tmp/n4w-android $R/.config/n4ware/drivers/android; mv /data/local/tmp/n4w-svc.sh /data/adb/service.d/50-n4ware.sh; chmod 755 $R/n4ware $R/.config/n4ware/drivers/android /data/adb/service.d/50-n4ware.sh; sh /data/adb/service.d/50-n4ware.sh; sleep 1; pidof n4ware >/dev/null && echo running || echo NOT running'" 2>&1 | tail -1)"
    continue
  fi
  if ! ssh -n -o ConnectTimeout=6 $h true 2>/dev/null; then echo "$n: unreachable, skipped"; continue; fi
  if [ "$kind" = systemd ]; then
    ssh -n $h 'bash -c "mkdir -p ~/.config/n4ware/drivers ~/.config/systemd/user ~/.local/bin; systemctl --user stop n4ware 2>/dev/null; true"'
    scp -qr deploy/drivers/. $h:.config/n4ware/drivers/; scp -q $T/config.json $h:.config/n4ware/config.json
    scp -q $BIN $h:.local/bin/n4ware; scp -q deploy/n4ware.service $h:.config/systemd/user/
    # headless browser for the dom capability (kept if the node already has one)
    ssh -n $h 'bash -c "mkdir -p ~/.local/share/llm-seat/profile"'; scp -q deploy/seat/seat.py deploy/seat/start.sh $h:.local/share/llm-seat/
    echo "$n: $(ssh -n $h 'bash -c "systemctl --user daemon-reload; systemctl --user enable --now n4ware >/dev/null 2>&1; sleep 1; systemctl --user is-active n4ware"' 2>&1 | tail -1)"
  else
    ssh -n $h 'mkdir -p ~/.config/n4ware/drivers ~/.local/bin ~/.termux/boot; pkill n4ware; true'
    scp -q $T/config.json $h:.config/n4ware/config.json; scp -q $BIN $h:.local/bin/n4ware
    printf '#!/data/data/com.termux/files/usr/bin/sh\nnohup $HOME/.local/bin/n4ware daemon </dev/null >/dev/null 2>&1 &\n' > $T/boot.sh
    scp -q $T/boot.sh $h:.termux/boot/20-n4ware.sh
    echo "$n: $(timeout 20 ssh -n $h 'chmod +x ~/.termux/boot/20-n4ware.sh ~/.local/bin/n4ware; sh ~/.termux/boot/20-n4ware.sh; sleep 1; ps -A 2>/dev/null | grep -q n4ware && echo running || echo NOT running' 2>&1 | tail -1)"
  fi
done <<< "$NODES"
rm -rf $T
