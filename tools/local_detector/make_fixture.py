#!/usr/bin/env python3
"""Procedural synthetic icon scene for local detector smoke tests and evidence.

The scene is drawn from shapes only: an orange basketball, an upright smartphone
with a cyan screen, and a red apple on a light wall above a warm tabletop.  It is
a pipeline/schema fixture, NOT a UI screenshot or an accuracy benchmark.  There is
no user capture, font, text, photo or external image.  Rendering uses Pillow only
and leaves the pixels in caller-owned memory; nothing here writes to the repo.

    python tools/local_detector/make_fixture.py --out <external-scratch-dir>

The optional --out writes PNG/RGBA files only to the supplied directory so the
operator can inspect the fixture; those files must not be committed.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import os

from PIL import Image, ImageDraw

WIDTH, HEIGHT = 640, 480
DESCRIPTION = (
    "Procedural Pillow-drawn 640x480 icon scene: orange basketball, upright cyan-screen "
    "smartphone and red apple on a light wall/warm table; no photo, font, text or user capture."
)


def render_synthetic_scene() -> Image.Image:
    """Return the deterministic RGB icon scene. No filesystem or network access."""
    image = Image.new("RGB", (WIDTH, HEIGHT))
    draw = ImageDraw.Draw(image)
    # Plain gradient wall (y < 320) and warm tabletop (y >= 320).  Row fills reproduce
    # the feasibility probe's per-row RGB values without needing numpy.
    for y in range(HEIGHT):
        if y < 320:
            t = y / 319.0
            fill = (232 - int(10 * t), 233 - int(8 * t), 226 - int(6 * t))
        else:
            t = (y - 320) / 159.0
            fill = (205 - int(18 * t), 178 - int(18 * t), 146 - int(16 * t))
        draw.line((0, y, WIDTH - 1, y), fill=fill)
    # soft contact shadows
    draw.ellipse((74, 268, 260, 304), fill=(165, 144, 122))
    draw.ellipse((258, 344, 402, 368), fill=(157, 136, 112))
    draw.ellipse((438, 282, 584, 312), fill=(160, 139, 114))
    # orange basketball icon: sphere, seams, outline
    draw.ellipse((86, 122, 246, 282), fill=(211, 103, 32), outline=(42, 34, 30), width=5)
    draw.ellipse((102, 136, 160, 170), fill=(238, 143, 65))
    draw.line((166, 124, 166, 280), fill=(42, 34, 30), width=4)
    draw.line((88, 202, 244, 202), fill=(42, 34, 30), width=4)
    draw.arc((104, 124, 228, 280), 100, 260, fill=(42, 34, 30), width=4)
    draw.arc((104, 124, 228, 280), 280, 440, fill=(42, 34, 30), width=4)
    # upright smartphone: dark body, cyan screen, camera pill, home button
    draw.rounded_rectangle((278, 118, 382, 338), radius=20, fill=(26, 30, 38), outline=(12, 14, 18), width=3)
    draw.rounded_rectangle((289, 137, 371, 312), radius=6, fill=(110, 190, 224))
    draw.rectangle((289, 137, 371, 185), fill=(71, 154, 201))
    draw.rounded_rectangle((316, 122, 344, 129), radius=3, fill=(58, 64, 76))
    draw.ellipse((308, 185, 352, 229), fill=(241, 246, 250))
    draw.ellipse((322, 199, 338, 215), fill=(61, 115, 157))
    # red apple icon with leaf and stem
    draw.ellipse((452, 172, 578, 298), fill=(190, 42, 44), outline=(72, 28, 26), width=3)
    draw.ellipse((464, 183, 496, 210), fill=(222, 79, 64))
    draw.line((514, 172, 520, 140), fill=(80, 52, 30), width=7)
    draw.ellipse((520, 134, 566, 162), fill=(55, 126, 60), outline=(30, 77, 36), width=2)
    return image


def rgba8_bytes(image: Image.Image) -> bytes:
    """Tightly packed row-major RGBA8 bytes, alpha forced to opaque 255."""
    rgba = image.convert("RGBA")
    return rgba.tobytes()


def png_bytes(image: Image.Image) -> bytes:
    buffer = io.BytesIO()
    image.save(buffer, format="PNG")
    return buffer.getvalue()


def png_sha256(image: Image.Image) -> str:
    return hashlib.sha256(png_bytes(image)).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, help="external scratch directory for the rendered fixture")
    args = parser.parse_args()
    out_dir = os.path.abspath(os.path.expanduser(args.out))
    os.makedirs(out_dir, exist_ok=True)
    image = render_synthetic_scene()
    raw = rgba8_bytes(image)
    png = png_bytes(image)
    if len(raw) != WIDTH * HEIGHT * 4:
        raise SystemExit("internal error: unexpected RGBA length")
    png_path = os.path.join(out_dir, "synthetic_detector_scene.png")
    raw_path = os.path.join(out_dir, "synthetic_detector_scene.rgba8")
    with open(png_path, "wb") as handle:
        handle.write(png)
    with open(raw_path, "wb") as handle:
        handle.write(raw)
    print(json.dumps({
        "width": WIDTH, "height": HEIGHT, "rgba8_sha256": hashlib.sha256(raw).hexdigest(),
        "png_sha256": hashlib.sha256(png).hexdigest(), "note": "procedural fixture; do not commit rendered files",
    }, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
