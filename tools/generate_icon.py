"""
Genera el ícono de brújula de alta resolución para la app y el acceso directo de Windows:
  - visor_roles/assets/icon.png (256x256 RGBA)
  - visor_roles/assets/visor_roles.ico (256, 128, 64, 48, 32, 16 px)
"""

from __future__ import annotations

import math
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

PROJECT_ROOT = Path(__file__).resolve().parent.parent
ASSETS_DIR = PROJECT_ROOT / "visor_roles" / "assets"
PNG_OUT = ASSETS_DIR / "icon.png"
ICO_OUT = ASSETS_DIR / "visor_roles.ico"


def render_compass(size: int = 1024) -> Image.Image:
    """Dibuja una brújula estilizada moderna en RGBA (usar 4x supersampling)."""
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    cx = cy = size / 2.0
    s = size / 1024.0

    # Fondo squircle con gradiente radial suave (marino profundo -> azul pizarra)
    margin = int(38 * s)
    radius = int(210 * s)
    bg_mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(bg_mask).rounded_rectangle(
        [margin, margin, size - margin, size - margin], radius=radius, fill=255
    )

    grad = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    gdraw = ImageDraw.Draw(grad)
    max_r = size * 0.62
    steps = 48
    for i in range(steps, 0, -1):
        t = i / steps
        r = int(12 + (30 - 12) * (1 - t))
        g = int(25 + (58 - 25) * (1 - t))
        b = int(44 + (92 - 44) * (1 - t))
        rr = max_r * t
        gdraw.ellipse([cx - rr, cy - rr, cx + rr, cy + rr], fill=(r, g, b, 255))
    img.paste(grad, (0, 0), bg_mask)

    # Borde exterior sutil celeste/dorado
    draw.rounded_rectangle(
        [margin, margin, size - margin, size - margin],
        radius=radius,
        outline=(56, 189, 248, 175),
        width=max(2, int(14 * s)),
    )

    # Anillo de brújula principal
    ring_outer = 378 * s
    ring_inner = 344 * s
    draw.ellipse(
        [cx - ring_outer, cy - ring_outer, cx + ring_outer, cy + ring_outer],
        fill=(15, 29, 48, 220),
        outline=(212, 175, 55, 235),
        width=max(2, int(10 * s)),
    )
    draw.ellipse(
        [cx - ring_inner, cy - ring_inner, cx + ring_inner, cy + ring_inner],
        outline=(148, 163, 184, 110),
        width=max(1, int(4 * s)),
    )

    # Marcas de grados alrededor del bisel
    for deg in range(0, 360, 15):
        rad = math.radians(deg - 90)
        is_cardinal = deg % 90 == 0
        is_major = deg % 45 == 0
        r_out = 338 * s
        r_in = (296 if is_cardinal else (308 if is_major else 320)) * s
        w = max(2, int((10 if is_cardinal else (6 if is_major else 4)) * s))
        col = (250, 204, 21, 240) if is_cardinal else (203, 213, 225, 165)
        x0, y0 = cx + r_in * math.cos(rad), cy + r_in * math.sin(rad)
        x1, y1 = cx + r_out * math.cos(rad), cy + r_out * math.sin(rad)
        draw.line([(x0, y0), (x1, y1)], fill=col, width=w)

    # 4 puntas menores (NE, SE, SO, NO) con dos mitades (luz/sombra)
    minor_len = 228 * s
    minor_w = 52 * s
    for deg in (45, 135, 225, 315):
        ang = math.radians(deg - 90)
        tip = (cx + minor_len * math.cos(ang), cy + minor_len * math.sin(ang))
        left = (
            cx + minor_w * math.cos(ang - math.pi / 2),
            cy + minor_w * math.sin(ang - math.pi / 2),
        )
        right = (
            cx + minor_w * math.cos(ang + math.pi / 2),
            cy + minor_w * math.sin(ang + math.pi / 2),
        )
        draw.polygon([(cx, cy), left, tip], fill=(203, 213, 225, 255))
        draw.polygon([(cx, cy), tip, right], fill=(100, 116, 139, 255))

    # 4 puntas cardinales (N, E, S, O) con sombra y relieve
    card_len = 310 * s
    card_w = 72 * s
    cardinals = [
        (0, (239, 68, 68, 255), (153, 27, 27, 255)),      # Norte: rojo carmesí
        (90, (248, 250, 252, 255), (148, 163, 184, 255)),  # Este
        (180, (248, 250, 252, 255), (148, 163, 184, 255)), # Sur
        (270, (248, 250, 252, 255), (148, 163, 184, 255)), # Oeste
    ]
    for deg, light_col, dark_col in cardinals:
        ang = math.radians(deg - 90)
        tip = (cx + card_len * math.cos(ang), cy + card_len * math.sin(ang))
        left = (
            cx + card_w * math.cos(ang - math.pi / 2),
            cy + card_w * math.sin(ang - math.pi / 2),
        )
        right = (
            cx + card_w * math.cos(ang + math.pi / 2),
            cy + card_w * math.sin(ang + math.pi / 2),
        )
        draw.polygon([(cx, cy), left, tip], fill=light_col)
        draw.polygon([(cx, cy), tip, right], fill=dark_col)
        # Borde fino para nitidez
        draw.line([left, tip, right], fill=(15, 23, 42, 180), width=max(1, int(4 * s)))

    # Remache central dorado
    r_c1 = 44 * s
    r_c2 = 24 * s
    draw.ellipse([cx - r_c1, cy - r_c1, cx + r_c1, cy + r_c1], fill=(250, 204, 21, 255), outline=(120, 53, 15, 230), width=max(2, int(6 * s)))
    draw.ellipse([cx - r_c2, cy - r_c2, cx + r_c2, cy + r_c2], fill=(254, 249, 195, 255))

    # Letra "N" en la parte superior del bisel
    font = None
    for fpath in (
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
    ):
        if Path(fpath).exists():
            font = ImageFont.truetype(fpath, int(104 * s))
            break
    if font is None:
        font = ImageFont.load_default()
    ny = cy - 420 * s
    # Pastilla oscura sutil detrás de la N para máxima legibilidad incluso en 32px
    nr = 64 * s
    draw.ellipse([cx - nr, ny - nr, cx + nr, ny + nr], fill=(15, 23, 42, 240), outline=(239, 68, 68, 255), width=max(2, int(8 * s)))
    draw.text((cx, ny - 2 * s), "N", fill=(248, 250, 252, 255), font=font, anchor="mm")

    return img


def main() -> None:
    ASSETS_DIR.mkdir(parents=True, exist_ok=True)
    big = render_compass(1024)
    img_256 = big.resize((256, 256), Image.Resampling.LANCZOS)
    img_256.save(PNG_OUT, format="PNG")
    img_256.save(
        ICO_OUT,
        format="ICO",
        sizes=[(256, 256), (128, 128), (64, 64), (48, 48), (32, 32), (16, 16)],
    )
    print(f"PNG generado: {PNG_OUT} ({PNG_OUT.stat().st_size / 1024:.1f} KB)")
    print(f"ICO generado: {ICO_OUT} ({ICO_OUT.stat().st_size / 1024:.1f} KB)")


if __name__ == "__main__":
    main()
