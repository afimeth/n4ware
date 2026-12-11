#!/usr/bin/env python3
"""iOS accessibility: what VoiceOver would read on the current screen.
  iosax.py UDID tree          -> numbered captions
  iosax.py UDID press REGEX   -> press the first element whose caption matches"""
import asyncio, re, sys
from pymobiledevice3.tunneld.api import get_tunneld_device_by_udid
from pymobiledevice3.services.accessibilityaudit import AccessibilityAudit

async def main():
    udid, cmd = sys.argv[1], sys.argv[2]
    pat = re.compile(sys.argv[3], re.I) if len(sys.argv) > 3 else None
    rsd = await get_tunneld_device_by_udid(udid)
    async with AccessibilityAudit(rsd) as ax:
        n = 0
        async for item in ax.iter_elements():
            cap = (item.caption or "").replace("\n", " ")
            n += 1
            if cmd == "tree":
                print(f"{n:3d} {cap}")
            elif pat and pat.search(cap):
                await ax.perform_press(item.element.identifier)
                print("pressed:", cap)
                return
            if n > 200:
                break
        if cmd == "press":
            print("not found", file=sys.stderr); sys.exit(1)
asyncio.run(main())
