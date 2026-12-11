#!/usr/bin/env python3
"""Desktop accessibility tree (AT-SPI): what a screen reader would see.
  atspi_tree.py [APP_FILTER]   -> indented lines: role "name" [x,y wxh] states"""
import subprocess, sys, time
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

# Qt and GTK only expose their trees while accessibility is switched on
subprocess.run(["busctl", "--user", "set-property", "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status", "IsEnabled", "b", "true"], capture_output=True)
time.sleep(0.3)
flt = sys.argv[1].lower() if len(sys.argv) > 1 else ""
count = 0

def walk(n, depth):
    global count
    if n is None or depth > 14 or count > 1500:
        return
    try:
        role, name = n.get_role_name(), (n.get_name() or "").replace("\n", " ")[:80]
        st = n.get_state_set()
        if depth > 1 and not st.contains(Atspi.StateType.SHOWING):
            return
        box = ""
        try:
            e = n.get_extents(Atspi.CoordType.SCREEN)
            if e.width > 0:
                box = f" [{e.x},{e.y} {e.width}x{e.height}]"
        except Exception:
            pass
        flags = "".join(f" {k}" for k, v in (("focused", Atspi.StateType.FOCUSED), ("active", Atspi.StateType.ACTIVE), ("checked", Atspi.StateType.CHECKED), ("editable", Atspi.StateType.EDITABLE)) if st.contains(v))
        if name or role not in ("filler", "panel", "section", "unknown"):
            print(f'{"  " * depth}{role} "{name}"{box}{flags}')
            count += 1
        for i in range(n.get_child_count()):
            walk(n.get_child_at_index(i), depth + 1)
    except Exception:
        return

desk = Atspi.get_desktop(0)
for i in range(desk.get_child_count()):
    app = desk.get_child_at_index(i)
    if app and flt in (app.get_name() or "").lower():
        walk(app, 0)
if count == 0:
    print("no accessible applications answered (apps started before accessibility was switched on may need a restart)")
