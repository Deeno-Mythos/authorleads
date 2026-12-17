"""Generate the AuthorLeads app icon (1024x1024 source).

`npx tauri icon` then derives every size Tauri needs from this file.
Run:  python tools/make_icon.py
"""
from __future__ import annotations

from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 1024
OUT = Path(__file__).resolve().parent.parent / "src-tauri" / "icons"
OUT.mkdir(parents=True, exist_ok=True)

BG = (15, 23, 42)        # slate-900
BG2 = (30, 41, 59)       # slate-800
ACCENT = (45, 212, 191)  # teal-400
ACCENT2 = (103, 232, 249)  # cyan-300
WHITE = (241, 245, 249)


def build() -> Image.Image:
    img = Image.new("RGBA", (SIZE, SIZE), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # Rounded-square background with a subtle vertical gradient.
    inset, radius = 48, 200
    box = (inset, inset, SIZE - inset, SIZE - inset)
    d.rounded_rectangle(box, radius=radius, fill=BG)

    # Gradient overlay: draw thin horizontal bands with rising brightness.
    for i in range(box[1], box[3]):
        t = (i - box[1]) / (box[3] - box[1])
        a = int(90 * t)
        d.line([(box[0], i), (box[2], i)], fill=(60, 130, 180, a))

    # --- funnel (filter leads) ------------------------------------------
    # Trapezoid: wide at the top, narrowing to a neck.
    top_l, top_r = 250, 774
    neck_l, neck_r = 470, 554
    y_top, y_neck = 300, 560
    d.polygon(
        [(top_l, y_top), (top_r, y_top), (neck_r, y_neck), (neck_l, y_neck)],
        fill=ACCENT,
    )
    # Neck stem.
    d.rectangle([(neck_l, y_neck), (neck_r, 660)], fill=ACCENT)

    # Highlight along the funnel's top edge.
    d.line([(top_l + 8, y_top + 10), (top_r - 8, y_top + 10)],
           fill=ACCENT2, width=14)

    # The "drop" leaving the funnel = a captured lead.
    drop_cx, drop_top, drop_r = 512, 700, 74
    d.ellipse(
        [drop_cx - drop_r, drop_top, drop_cx + drop_r, drop_top + drop_r * 2],
        fill=ACCENT2,
    )
    d.polygon(
        [
            (drop_cx, drop_top - 70),
            (drop_cx - drop_r, drop_top + 34),
            (drop_cx + drop_r, drop_top + 34),
        ],
        fill=ACCENT2,
    )
    # Specular highlight on the drop.
    d.ellipse(
        [drop_cx - 34, drop_top + 34, drop_cx - 2, drop_top + 74],
        fill=(255, 255, 255, 150),
    )

    # Small counterweight dots in the corners for balance.
    for cx, cy in ((250, 760), (774, 760)):
        d.ellipse([cx - 34, cy - 34, cx + 34, cy + 34], fill=(71, 85, 105, 255))

    # Transparent corners: rounded rect already gives us that, but the
    # gradient bands were drawn as plain lines, so mask everything outside.
    mask = Image.new("L", (SIZE, SIZE), 0)
    ImageDraw.Draw(mask).rounded_rectangle(box, radius=radius, fill=255)
    out = Image.new("RGBA", (SIZE, SIZE), (0, 0, 0, 0))
    out.paste(img, (0, 0), mask)
    return out


def main() -> None:
    icon = build()
    src = OUT / "icon.png"
    icon.save(src)
    print(f"wrote {src}")

    # Minimal set tauri.conf.json references; `npx tauri icon` regenerates the
    # full set (ico, macOS icns, etc.) from icon.png when bundling for Phase 4.
    icon.resize((32, 32), Image.LANCZOS).save(OUT / "32x32.png")
    icon.resize((128, 128), Image.LANCZOS).save(OUT / "128x128.png")
    icon.resize((256, 256), Image.LANCZOS).save(OUT / "128x128@2x.png")
    icon.resize((512, 512), Image.LANCZOS).save(OUT / "512x512.png")

    ico = OUT / "icon.ico"
    icon.save(ico, sizes=[(16, 16), (24, 24), (32, 32), (48, 48),
                          (64, 64), (128, 128), (256, 256)])
    print(f"wrote {ico}")
    for p in sorted(OUT.glob("*")):
        print(f"  {p.name}  {p.stat().st_size} bytes")


if __name__ == "__main__":
    main()
