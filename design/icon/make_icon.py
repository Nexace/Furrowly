#!/usr/bin/env python3
"""Generate the Furrowly app icon set, sidebar mark and a contact sheet.

Run from the repo root:  python3 design/icon/make_icon.py
Output is deterministic. Each PNG is drawn at >=4x its output size, then
downsampled with LANCZOS. Contents.json files are read, never written.
"""
import json
import math
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

ROOT = Path(__file__).resolve().parents[2]
ICONSET = ROOT / "apps/macos/Furrowly/Assets.xcassets/AppIcon.appiconset"
MARK_SET = ROOT / "apps/macos/Furrowly/Assets.xcassets/FurrowlyMark.imageset"
SHEET = ROOT / "design/icon/contact-sheet.png"

TOP = (0xE3, 0x5F, 0x33)
BOTTOM = (0xC5, 0x52, 0x2C)
CREAM_A = (0xF8, 0xF4, 0xEA, 255)
CREAM_B = (0xF1, 0xE6, 0xD4, 255)
WHITE = (255, 255, 255, 255)

# (margin, size) as fractions of the canvas. App: 824px squircle on 1024 canvas.
APP_BOX = (100 / 1024, 824 / 1024)
MARK_BOX = (0.0, 1.0)
# Lens centre and radius, in squircle-normalised units (0..1 across the squircle).
LENS_CX, LENS_CY, LENS_R = 0.42, 0.40, 0.27
SQ_N = 5.0  # superellipse exponent, close to the macOS continuous corner


def squircle(cx, cy, half, n=SQ_N, steps=720):
    pts = []
    for i in range(steps):
        t = 2 * math.pi * i / steps
        c, s = math.cos(t), math.sin(t)
        pts.append((cx + half * math.copysign(abs(c) ** (2 / n), c),
                    cy + half * math.copysign(abs(s) ** (2 / n), s)))
    return pts


def variant(px):
    """(detail, ring_scale) for an output size. Tiny sizes drop furrows, thicken strokes."""
    if px <= 16:
        return "simple", 1.45
    if px <= 32:
        return "simple", 1.3
    if px <= 64:
        return "full", 1.15
    return "full", 1.0


def render(px, mode="app", detail=None, ring=None):
    d_default, r_default = variant(px)
    detail = detail or d_default
    ring = ring or r_default
    D = max(px * 4, 512)  # supersample canvas
    margin, size = APP_BOX if mode == "app" else MARK_BOX
    o, S = margin * D, size * D

    def P(x, y):
        return o + S * x, o + S * y

    # Squircle body: vertical gradient clipped to the squircle.
    mask = Image.new("L", (D, D), 0)
    ImageDraw.Draw(mask).polygon(squircle(o + S / 2, o + S / 2, S / 2), fill=255)
    body = Image.new("RGBA", (D, D))
    gd = ImageDraw.Draw(body)
    for y in range(D):
        t = min(max((y - o) / S, 0.0), 1.0)
        gd.line([(0, y), (D, y)],
                fill=tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)) + (255,))
    body.putalpha(mask)
    img = body

    # Fine light rim, stroke sits just inside the edge.
    rimw = max(1, round(D * 0.0035))
    rim = Image.new("RGBA", (D, D), (0, 0, 0, 0))
    pts = squircle(o + S / 2, o + S / 2, S / 2 - rimw / 2)
    ImageDraw.Draw(rim).line(pts + pts[:1], fill=(255, 255, 255, 90), width=rimw, joint="curve")
    rim.putalpha(ImageChops.multiply(rim.split()[3], mask))
    img.alpha_composite(rim)

    # Magnifier: white ring, white handle down-right at 45 degrees, glass tint.
    cx, cy = P(LENS_CX, LENS_CY)
    R = LENS_R * S
    T = 0.075 * ring * S
    ri = R - T
    lens = Image.new("RGBA", (D, D), (0, 0, 0, 0))
    ld = ImageDraw.Draw(lens)
    ld.ellipse([cx - ri, cy - ri, cx + ri, cy + ri], fill=(255, 255, 255, 30))
    ld.ellipse([cx - R, cy - R, cx + R, cy + R], outline=WHITE, width=round(T))
    dx = dy = math.sqrt(0.5)
    hw = T * 0.85
    p0 = (cx + dx * (R - T * 0.5), cy + dy * (R - T * 0.5))
    p1 = (cx + dx * (R + 0.2 * S), cy + dy * (R + 0.2 * S))
    ld.line([p0, p1], fill=WHITE, width=round(hw))
    for x, y in (p0, p1):  # round caps
        ld.ellipse([x - hw / 2, y - hw / 2, x + hw / 2, y + hw / 2], fill=WHITE)

    # Furrows: two cream sine waves, clipped to the lens interior. Omitted at small sizes.
    if detail == "full":
        fur = Image.new("RGBA", (D, D), (0, 0, 0, 0))
        fd = ImageDraw.Draw(fur)
        w = max(1, round(0.11 * ri))
        for yk, col in ((-0.22, CREAM_A), (0.26, CREAM_B)):
            wave = []
            for k in range(49):
                t = -1 + 2 * k / 48
                wave.append((cx + ri * 0.72 * t,
                             cy + ri * yk + ri * 0.12 * math.sin(math.pi * (t + 1))))
            fd.line(wave, fill=col, width=w, joint="curve")
            for x, y in (wave[0], wave[-1]):
                fd.ellipse([x - w / 2, y - w / 2, x + w / 2, y + w / 2], fill=col)
        inner = Image.new("L", (D, D), 0)
        ImageDraw.Draw(inner).ellipse([cx - ri, cy - ri, cx + ri, cy + ri], fill=255)
        fur.putalpha(ImageChops.multiply(fur.split()[3], inner))
        lens.alpha_composite(fur)

    img.alpha_composite(lens)
    return img.resize((px, px), Image.LANCZOS)


def checker(w, h, cell=8):
    base = Image.new("RGBA", (w, h), WHITE)
    d = ImageDraw.Draw(base)
    for y in range(0, h, cell):
        for x in range(0, w, cell):
            if (x // cell + y // cell) % 2:
                d.rectangle([x, y, x + cell - 1, y + cell - 1], fill=(222, 222, 222, 255))
    return base


def main():
    cache = {}

    def get(px, mode="app"):
        if (mode, px) not in cache:
            cache[(mode, px)] = render(px, mode)
        return cache[(mode, px)]

    def save(img, path):
        img.save(path, optimize=True)
        print(f"{path.relative_to(ROOT)}  {img.size[0]}x{img.size[1]}")

    # App icon: pixel sizes come from Contents.json (size x scale), filenames preserved.
    contents = json.loads((ICONSET / "Contents.json").read_text())
    for entry in contents["images"]:
        base_px = int(entry["size"].split("x")[0])
        scale = int(entry["scale"].rstrip("x"))
        save(get(base_px * scale), ICONSET / entry["filename"])

    # Sidebar mark: tight squircle, furrows included.
    save(get(93, "mark"), MARK_SET / "mark@1x.png")
    save(get(186, "mark"), MARK_SET / "mark.png")

    # Contact sheet: actual sizes on checker.
    sizes = [16, 32, 64, 128, 256, 512, 1024]
    gap, pad = 40, 30
    w = sum(sizes) + gap * (len(sizes) - 1) + pad * 2
    h = pad + 1024 + gap + 186 + pad
    sheet = Image.new("RGBA", (w, h), WHITE)
    x = pad
    for px in sizes:
        sheet.alpha_composite(checker(px, px), (x, pad))
        sheet.alpha_composite(get(px), (x, pad))
        x += px + gap
    y = pad + 1024 + gap
    x = pad
    for px in (93, 186):
        sheet.alpha_composite(checker(px, px), (x, y))
        sheet.alpha_composite(get(px, "mark"), (x, y))
        x += px + gap
    save(sheet, SHEET)


if __name__ == "__main__":
    main()
