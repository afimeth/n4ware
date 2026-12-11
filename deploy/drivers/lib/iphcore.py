#!/usr/bin/env python3
"""iphcore: drive a USB iPhone on THIS host. coords = screenshot px.
  iphcore.py UDID W H shot PATH | tap X Y | hold X1 Y1 X2 Y2 [HOLD DUR LINGER] | type TEXT | key NAME [N] | launch BUNDLE"""
import asyncio, subprocess, sys, os, shutil
U, W, H = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]); a = sys.argv[4:]
PMD = shutil.which("pymobiledevice3") or os.path.expanduser("~/.local/share/pymobiledevice3-venv/bin/pymobiledevice3")
for c in (os.path.expanduser("~/.local/bin/pymobiledevice3"), os.path.expanduser("~/.local/share/pymobiledevice3-venv/bin/pymobiledevice3")):
    if os.path.exists(c): PMD = c; break
n = lambda x, y: (int(float(x) * 65535 / W), int(float(y) * 65535 / H))
def pmd(*args):
    r = subprocess.run(["timeout", "90", PMD, *map(str, args), "--tunnel", U], capture_output=True, text=True)
    out = (r.stdout + r.stderr).strip()
    if r.returncode: print(out[-300:])
    return out
async def hold(x1, y1, x2, y2, hold=0.1, dur=0.03, linger=1):
    from pymobiledevice3.tunneld.api import get_tunneld_device_by_udid
    from pymobiledevice3.remote.core_device.hid_service import touch_session, TOUCHSCREEN_STATE_CONTACT as C, TOUCHSCREEN_STATE_RELEASE as R
    rsd = await get_tunneld_device_by_udid(U)
    async with touch_session(rsd) as hid:
        sid = await hid.active_touchscreen_service_id()
        X, Y = n(x1, y1); t = 0.0
        while t < hold:
            await hid.send_touchscreen(C, X, Y, sid); await asyncio.sleep(0.03); t += 0.03
        steps = max(1, int(dur / 0.03))
        for i in range(1, steps + 1):
            f = i / steps; X, Y = n(x1 + (x2 - x1) * f, y1 + (y2 - y1) * f)
            await hid.send_touchscreen(C, X, Y, sid); await asyncio.sleep(0.03)
        for _ in range(int(linger)):
            await hid.send_touchscreen(C, X, Y, sid); await asyncio.sleep(0.1)
        await hid.send_touchscreen(R, X, Y, sid)
TRQ = {"i": "'", ".": "/", "-": "=", "/": "&", ":": "?", "=": ")", "_": "+", "*": "-", "?": "_",
       "+": "$", "&": "^", "(": "*", ")": "(", "'": "@", " ": " ", "\n": "\n"}
cmd = a[0]
if cmd == "shot": pmd("developer", "dvt", "screenshot", a[1])
elif cmd == "tap": asyncio.run(hold(*map(float, (a[1], a[2], a[1], a[2]))))
elif cmd == "hold": asyncio.run(hold(*map(float, a[1:5]), *(float(v) for v in a[5:8])))
elif cmd == "drag": pmd("developer", "core-device", "universal-hid-service", "drag", *n(a[1], a[2]), *n(a[3], a[4]))
elif cmd == "key": pmd("developer", "core-device", "universal-hid-service", "key", a[1], "--count", a[2] if len(a) > 2 else 1)
elif cmd == "type":
    t = a[1].replace("\\n", "\n")
    bad = [c for c in t if not (c.isascii() and c.isalnum() and c != "i") and c not in TRQ]
    if bad: sys.exit(f"no TR-Q mapping for {bad}")
    pmd("developer", "core-device", "universal-hid-service", "type", "".join(TRQ.get(c, c) for c in t))
elif cmd == "launch": print(pmd("developer", "dvt", "launch", "--kill-existing", a[1])[-120:])
