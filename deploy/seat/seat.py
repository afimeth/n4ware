#!/usr/bin/env python3
"""Tiny dependency-free Marionette client for the llm-seat Firefox.

  seat.py url                      print current URL and title
  seat.py nav <url>                navigate
  seat.py text [css]               innerText of the page (or of one element)
  seat.py js '<script>'            run JS, print the returned value (use `return`)
  seat.py click <css>              click an element
  seat.py type <css> <text|@file>  type into an element (real key events)
  seat.py key <css> <enter|tab|escape>
  seat.py shot <file.png>          screenshot of the page
  seat.py wait <css> [seconds]     wait until an element exists
"""
import base64
import json
import socket
import sys
import time

HOST, PORT = "127.0.0.1", 2828
ELEMENT_KEY = "element-6066-11e4-a52e-4f735466cecf"
KEYS = {"enter": "", "tab": "", "escape": ""}


class Marionette:
    def __init__(self):
        self.sock = socket.create_connection((HOST, PORT), timeout=120)
        self.buf = b""
        self.mid = 0
        self._recv()  # server hello
        self.cmd("WebDriver:NewSession", {"capabilities": {"alwaysMatch": {"pageLoadStrategy": "eager"}}})

    def _recv(self):
        while b":" not in self.buf:
            self.buf += self.sock.recv(65536)
        head, _, rest = self.buf.partition(b":")
        need = int(head)
        while len(rest) < need:
            rest += self.sock.recv(65536)
        self.buf = rest[need:]
        return json.loads(rest[:need])

    def cmd(self, name, params=None):
        self.mid += 1
        payload = json.dumps([0, self.mid, name, params or {}])
        self.sock.sendall(f"{len(payload.encode())}:{payload}".encode())
        _, _, err, result = self._recv()
        if err:
            raise RuntimeError(f"{name}: {err.get('error')}: {err.get('message')}")
        return result.get("value", result) if isinstance(result, dict) else result

    def js(self, script, args=None):
        return self.cmd("WebDriver:ExecuteScript", {"script": script, "args": args or []})

    def find(self, css):
        el = self.cmd("WebDriver:FindElement", {"using": "css selector", "value": css})
        return el[ELEMENT_KEY] if isinstance(el, dict) else el

    def close(self):
        self.sock.close()


def main():
    a = sys.argv[1:]
    if not a:
        print(__doc__)
        return
    m = Marionette()
    try:
        c = a[0]
        if c == "url":
            print(m.cmd("WebDriver:GetCurrentURL"), "|", m.cmd("WebDriver:GetTitle"))
        elif c == "nav":
            m.cmd("WebDriver:Navigate", {"url": a[1]})
            print(m.cmd("WebDriver:GetCurrentURL"))
        elif c == "text":
            sel = a[1] if len(a) > 1 else "body"
            print(m.js("const e=document.querySelector(arguments[0]); return e ? e.innerText : null;", [sel]))
        elif c == "js":
            r = m.js(a[1])
            print(r if isinstance(r, str) else json.dumps(r, ensure_ascii=False, indent=1))
        elif c == "click":
            m.cmd("WebDriver:ElementClick", {"id": m.find(a[1])})
        elif c == "type":
            text = open(a[2][1:]).read() if a[2].startswith("@") else a[2]
            m.cmd("WebDriver:ElementSendKeys", {"id": m.find(a[1]), "text": text})
        elif c == "key":
            m.cmd("WebDriver:ElementSendKeys", {"id": m.find(a[1]), "text": KEYS[a[2]]})
        elif c == "shot":
            data = m.cmd("WebDriver:TakeScreenshot", {"full": False})
            open(a[1], "wb").write(base64.b64decode(data))
            print(a[1])
        elif c == "wait":
            end = time.time() + float(a[2] if len(a) > 2 else 30)
            while time.time() < end:
                if m.js("return !!document.querySelector(arguments[0]);", [a[1]]):
                    print("ok")
                    return
                time.sleep(0.5)
            print("timeout")
            sys.exit(1)
        else:
            print(__doc__)
    finally:
        m.close()


if __name__ == "__main__":
    main()
