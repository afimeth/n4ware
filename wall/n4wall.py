#!/usr/bin/python3
"""n4wall — every screen and every notification of the n4ware mesh on one page.

Screens: `n4ware call <sel> thumb|shot` per target on its own interval, kept as a JPEG in memory.
Capturing only runs while somebody is looking (a client polled /api/state in the last 12 s):
an always-on wall of full PNGs cost 16 Mbit/s of Wi-Fi and 100 ms latency spikes.
Desktops and iPhones send a small JPEG encoded on their own node (`thumb`).
Notifications: Linux nodes stream org.freedesktop.Notifications.Notify via dbus-monitor
(KDE Connect already mirrors phone notifications into those buses); Android devices are
polled with `dumpsys notification --noredact`. Served on :8749 (localhost + tailnet).
"""
import io, json, os, queue, re, subprocess, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from PIL import Image

N4 = os.path.expanduser("~/.local/bin/n4ware")
HERE = os.path.dirname(os.path.abspath(__file__))
PORT = int(os.environ.get("N4WALL_PORT", "8749"))

# Which screens and notification sources to show is local config: wall/wall.json
# (or $N4WALL_CONFIG); copy wall/wall.example.json and fill in your own nodes.
CONFIG = os.environ.get("N4WALL_CONFIG", os.path.join(HERE, "wall.json"))
with open(CONFIG) as f:
    _cfg = json.load(f)

# id, label, group, selector, action, interval seconds (while somebody is watching)
SCREENS = [tuple(s) for s in _cfg.get("screens", [])]
WATCH_S = 12        # capture while a client has polled within this many seconds
last_view = [0.0]


def watched():
    return time.time() - last_view[0] < WATCH_S


# (node, ssh host or null for this machine)
LINUX_NOTIFY = [tuple(x) for x in _cfg.get("linux_notify", [])]
DUMP = "dumpsys notification --noredact"
# (node, {"adb": "<serial or host:port>"} or {"n4ware": "<exec selector>"})
ANDROID_NOTIFY = []
for _node, _src in _cfg.get("android_notify", []):
    if "adb" in _src:
        ANDROID_NOTIFY.append((_node, ["adb", "-s", _src["adb"], "shell", DUMP]))
    else:
        ANDROID_NOTIFY.append((_node, [N4, "call", _src["n4ware"], "run", DUMP]))

shots = {}          # id -> dict(jpeg, t, ms, err, w, h)
notes = []          # newest last, capped
notes_lock = threading.Lock()
subscribers = []    # one queue per open /events client


def push_note(node, app, title, body, src):
    n = {"t": time.time(), "node": node, "app": app or "", "title": title or "", "body": body or "", "src": src}
    with notes_lock:
        notes.append(n)
        del notes[:-300]
    for q in list(subscribers):
        q.put(n)


def shot_loop(sid, sel, action, every):
    path = f"/tmp/n4wall.{os.getuid()}.{sid}.img"
    while True:
        if not watched():
            time.sleep(1)
            continue
        t0 = time.time()
        try:
            r = subprocess.run([N4, "call", sel, action, "-o", path], capture_output=True, timeout=max(30, every * 3))
            if r.returncode != 0 or not os.path.exists(path) or not os.path.getsize(path):
                tail = (r.stderr or r.stdout).decode(errors="ignore").strip().splitlines()
                raise RuntimeError(tail[-1] if tail else "no image")
            raw = open(path, "rb").read()
            im = Image.open(io.BytesIO(raw))
            if im.format == "JPEG" and max(im.size) <= 1280:
                jpeg = raw                                   # already a thumbnail from the node
            else:
                im = im.convert("RGB"); im.thumbnail((1280, 1280))
                buf = io.BytesIO(); im.save(buf, "JPEG", quality=72); jpeg = buf.getvalue()
            shots[sid] = {"jpeg": jpeg, "t": time.time(), "ms": int((time.time() - t0) * 1000), "err": None, "w": im.width, "h": im.height, "kb": len(raw) // 1024}
        except Exception as e:
            old = shots.get(sid, {})
            shots[sid] = {**old, "err": str(e)[:160], "t_err": time.time()}
        finally:
            try:
                os.remove(path)
            except OSError:
                pass
        time.sleep(max(0.5, every - (time.time() - t0)))


def dbus_loop(node, host):
    """Stream Notify calls from a node's session bus; reconnect forever."""
    mon = "dbus-monitor --session \"interface='org.freedesktop.Notifications',member='Notify'\""
    if host:
        cmd = ["ssh", "-o", "ConnectTimeout=6", "-o", "ServerAliveInterval=15", "-o", "BatchMode=yes", host,
               f"bash -c 'export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus; exec {mon}'"]
    else:
        cmd = ["bash", "-c", f"exec {mon}"]
    while True:
        try:
            p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL, text=True, errors="ignore")
            cur = None
            for line in p.stdout:
                if "method call" in line:
                    cur = [] if "member=Notify" in line else None
                    continue
                if cur is None:
                    continue
                m = re.match(r'\s+string "(.*)"$', line) or re.match(r"\s+(uint32) \d+$", line)
                if m:
                    cur.append(m.group(1))
                    if len(cur) == 5:  # app_name, replaces_id, icon, summary, body
                        push_note(node, cur[0], cur[3], cur[4], "desktop")
                        cur = None
            p.wait()
        except Exception:
            pass
        time.sleep(10)


def parse_android(out):
    items, pkg, title, text = [], None, None, None
    for line in out.splitlines():
        m = re.search(r"NotificationRecord\(0x\w+: pkg=(\S+)", line)
        if m:
            if pkg and (title or text):
                items.append((pkg, title, text))
            pkg, title, text = m.group(1), None, None
            continue
        s = line.strip()
        v = re.match(r"android\.(title|text)=\w+ \((.*)\)$", s)
        if v and pkg:
            if v.group(1) == "title":
                title = v.group(2)
            else:
                text = v.group(2)
    if pkg and (title or text):
        items.append((pkg, title, text))
    return items


def android_loop(node, cmd):
    seen, first = set(), True
    while True:
        if not watched():
            time.sleep(1)
            continue
        try:
            r = subprocess.run(cmd, capture_output=True, timeout=40, text=True, errors="ignore")
            items = parse_android(r.stdout)
            if items or r.returncode == 0:
                keys = set(items)
                for k in items:
                    if k not in seen:
                        push_note(node, k[0], k[1], k[2], "android-active" if first else "android")
                seen, first = keys, False
        except Exception:
            pass
        time.sleep(15)


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = self.path.split("?")[0]
        if path in ("/", "/index.html"):
            with open(os.path.join(HERE, "index.html"), "rb") as f:
                return self.send(200, f.read(), "text/html; charset=utf-8")
        if path == "/api/state":
            last_view[0] = time.time()
            st = []
            for sid, label, group, _sel, _action, every in SCREENS:
                s = shots.get(sid, {})
                st.append({"id": sid, "label": label, "group": group, "every": every, "has": "jpeg" in s,
                           **{k: v for k, v in s.items() if k != "jpeg"}})
            with notes_lock:
                ns = notes[-150:]
            return self.send(200, json.dumps({"screens": st, "notes": ns, "now": time.time()}).encode(), "application/json")
        if path.startswith("/shot/"):
            s = shots.get(path[6:].removesuffix(".jpg"), {})
            if "jpeg" not in s:
                return self.send(404, b"no shot yet", "text/plain")
            return self.send(200, s["jpeg"], "image/jpeg")
        if path == "/events":
            q = queue.Queue()
            subscribers.append(q)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            try:
                while True:
                    try:
                        self.wfile.write(f"data: {json.dumps(q.get(timeout=20))}\n\n".encode())
                    except queue.Empty:
                        self.wfile.write(b": ping\n\n")
                    self.wfile.flush()
            except Exception:
                pass
            finally:
                subscribers.remove(q)
            return
        self.send(404, b"not found", "text/plain")


def main():
    for sid, _label, _group, sel, action, every in SCREENS:
        threading.Thread(target=shot_loop, args=(sid, sel, action, every), daemon=True).start()
    for node, host in LINUX_NOTIFY:
        threading.Thread(target=dbus_loop, args=(node, host), daemon=True).start()
    for node, cmd in ANDROID_NOTIFY:
        threading.Thread(target=android_loop, args=(node, cmd), daemon=True).start()
    srv = ThreadingHTTPServer(("0.0.0.0", PORT), H)
    srv.daemon_threads = True
    print(f"n4wall on :{PORT}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
