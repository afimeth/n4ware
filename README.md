# n4ware — proof of concept

**Status: proof of concept.** A demo of a hub-less hardware capability mesh: every machine in a small
private network (tailnet) advertises its hardware as typed capabilities, and any node can list or use
the hardware of any other node through one command line.

## What it demonstrates

- One static Rust binary per node (under 1 MB, ~3 MB RSS), no central server.
- Each node probes its own hardware into typed capabilities (`cpu mem gpu audio display camera input storage battery phone.ios phone.android tailnet kdeconnect`).
- Nodes heartbeat each other over UDP every 500 ms (port 8747) and fetch a peer's inventory over TCP only when its digest changes. alive < 2 s, suspect < 10 s, then dead.
- Every node holds the whole mesh view; a call is forwarded one hop to the node that owns the hardware. A lone node keeps serving its own hardware.
- Discovery: seeds from the config plus every online peer `tailscale status` reports.
- Only tailnet (100.64.0.0/10) and loopback sources are accepted. `info` and `stat` are open to them; any other action needs the caller's IP in `trusted` (default: the seeds). Every call and denial goes to `~/.local/state/n4ware/ledger.jsonl`.
- Actions run a driver script from `~/.config/n4ware/drivers/<kind>`, never an arbitrary shell (except the explicit `exec` capability).
- Human and model input stay apart: the model gets its own virtual keyboard/pointer (uinput), and on a node with `owner_idle_s` set, those actions are refused while the owner has touched a physical input device within that window.

| kind | actions |
|---|---|
| any | `info`; `stat` for cpu, mem, gpu, battery, tailnet |
| vhid | the model's own input devices ("ai.ai vhid keyboard", "ai.ai vhid pointer", made through uinput): `move X Y [W H]`, `rel DX DY`, `click [left\|right\|middle] [N]`, `down`/`up`, `drag X1 Y1 X2 Y2`, `scroll DY [DX]`, `key COMBO [N]`, `type TEXT` (tr-q layout) |
| seat | `stat` — how long the owner's physical keyboard/mouse have been idle |
| exec | `run COMMAND` — `sh -c` on the node |
| dom | the node's headless browser (labwc + Firefox, installed by the deploy on every Linux node): `url`, `nav URL`, `text [CSS]`, `html`, `js`, `click CSS`, `type CSS TEXT`, `key`, `wait`, `shot`, `snapshot` (interactive elements with selectors and boxes) |
| phone.ios | `shot`, `tap X Y`, `hold`, `drag`, `type TEXT`, `key NAME [N]`, `launch BUNDLE`, `tree` (what VoiceOver reads; the screen must be on), `press REGEX` |
| phone.android | `shot`, `tap X Y`, `swipe`, `text`, `key CODE`, `launch PKG`, `model`, `tree` (UI hierarchy), `record [SEC]` (scrcpy, else screenrecord), `battery` |
| display | `shot`, `record SEC` (30 fps through gpu-screen-recorder where the node exposes a KMS output, otherwise a frame or two per second from screenshots), `windows`, `tree [APP]` (AT-SPI accessibility tree; boxes are window-relative on Wayland; apps started before the first call may need a restart), `activate ID`, `close ID` |
| camera | `shot`, `record [SEC]` |
| audio | `volume [PERCENT]`, `mute on\|off`, `play FILE`, `record [SEC]` |
| kdeconnect | `ping [MSG]`, `ring`, `share X`, `clip` |


## Usage

```
n4ware nodes                      mesh view from this node
n4ware ls [SEL] [--all]           SEL = kind[:name][@node], e.g. gpu, phone:iphone-a, display@mini-node
n4ware call SEL ACTION [ARGS] [-o FILE]
n4ware watch                      node.alive / node.suspect / cap.up / cap.down / call
```

## Running the demo

1. Build: `cargo build --release` (cross targets: x86_64, aarch64, armv7 musl, linked with rust-lld; see `.cargo/config.toml`). Tests: `cargo test`.
2. Per node config `~/.config/n4ware/config.json`:
   ```json
   {"node": "workstation", "ip": "100.64.0.17", "seeds": ["100.64.0.16", "100.64.0.11"],
    "aliases": {"00000000-000000000000000A": "iphone-a"}, "owner_idle_s": 0}
   ```
   Optional `trusted`: list of caller IPs allowed to run non-read-only actions.
3. Copy `deploy/drivers/` to `~/.config/n4ware/drivers/` and run `n4ware daemon` (or install `deploy/n4ware.service` as a systemd user unit).
4. Roll out to many nodes: copy `deploy/nodes.example.conf` to `deploy/nodes.conf` and `deploy/aliases.example.json` to `deploy/aliases.json`, fill in your own hosts, then `deploy/deploy.sh [node...]` (systemd user unit on Linux, `~/.termux/boot` on Termux, a Magisk `service.d` script on rooted Android boxes).
5. Optional wall: `wall/n4wall.py` shows every screen and notification of the mesh on `:8749`. Copy `wall/wall.example.json` to `wall/wall.json` (or point `N4WALL_CONFIG` at it). Needs Python 3 with Pillow.

`deploy/70-n4ware-seat.rules` gives the logged-in user read access to input events, so the daemon can tell physical input from its own virtual devices.

Driver contract: `drivers/<kind> ACTION NAME [ARGS]`; stdout is the result (binary allowed), non-zero exit = failure.

Notes: the virtual keyboard uses a Turkish Q (tr-q) layout. KWin drops the first absolute events of a newly
created pointer, so the first move after a daemon start is sent five times.
