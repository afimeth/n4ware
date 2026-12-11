#!/usr/bin/python3
"""thumb.py FILE|- [WIDTH] [QUALITY] [--rm] -> JPEG on stdout, longest side at most WIDTH.
Used by the display and phone drivers so dashboards pull small JPEGs instead of full PNGs."""
import sys

from PIL import Image

src = sys.argv[1]
width = int(sys.argv[2]) if len(sys.argv) > 2 and sys.argv[2].isdigit() else 1280
quality = int(sys.argv[3]) if len(sys.argv) > 3 and sys.argv[3].isdigit() else 70
im = Image.open(sys.stdin.buffer if src == "-" else src).convert("RGB")
im.thumbnail((width, width))
im.save(sys.stdout.buffer, "JPEG", quality=quality)
if "--rm" in sys.argv and src != "-":
    import os
    os.remove(src)
