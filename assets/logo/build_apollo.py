"""Build the SACE "Apollo" brand kit: font-free SVGs, 2x PNGs, and an overview sheet.

Usage: python3 build_apollo.py <out_dir> <work_dir> [--no-png]
All geometry comes from the Apollo source wordmark / favicon; every variant is
derived from the path strings below so any polish propagates everywhere.
"""
import os
import struct
import subprocess
import sys
import zlib
from pathlib import Path

OUT = Path(sys.argv[1])
WORK = Path(sys.argv[2])
DO_PNG = "--no-png" not in sys.argv
PNG = OUT / "pngs"
PNG_T = PNG / "transparent"
CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
SIPS = "/usr/bin/sips"

# ---------------------------------------------------------------- palette
CREAM = "#F4EBD9"      # ink on dark
SLATE = "#171B20"      # ink on light / dark surface
OFFWHITE = "#F8F7F4"   # light surface
TERRA = "#D86036"
OCHRE = "#DCA54A"
TEAL = "#477F91"
OCHRE_LIGHT = "#C99536"  # ochre tuned for white / off-white / cream surfaces

STRIPES_DARK = (TERRA, OCHRE, TEAL)
STRIPES_LIGHT = (TERRA, OCHRE_LIGHT, TEAL)

# ---------------------------------------------------------------- optical polish
# Horizontal shift (wordmark units) applied to each letter; everything to the right
# of an adjusted gap moves with it (right brace follows E). The S never changes,
# so marks/icons stay identical to the wordmark S.
KERN = {"S": 0.0, "A": -1.0, "C": 2.0, "E": 2.0}
A_CORNER_POLISH = True

# ---------------------------------------------------------------- source geometry
S_D = ("M195 51 H319 C332 51 342 60 338.5 72 L335 83 Q334 86 331 86 H305 Q301 86 302 82 "
       "L302.5 80 Q303.5 76 299.5 76 H202 C197 76 194 78.5 192.5 83 L188.5 97 "
       "C186.5 103 189 106 195 106 H298 C315 106 327 118 322 135 L314 162 "
       "C308 182.25 293 192 274 192 H155 C139 192 128 183 133 168 L137 156 Q138 154 141 154 "
       "H166 Q170 154 169 158 L168.5 160 Q167.75 163 172 163 H274 C279 163 282.5 160 284 155 "
       "L288.5 140 C290 135 288 132 282.5 132 H175 C159 132 149 120 154 104 L162 77 "
       "C167 60 180 51 195 51 Z")
A_D = ("M450 51 H485 Q488 51 489 54 L536.5 188 Q538 192 534 192 H503 Q500.5 192 499.5 189 "
       "L490 159 H388 L359 191 Q358 192 355.5 192 H325 Q321 192 324 188 Z "
       "M461 78 L411 134 H482 Z")
A_D_POLISH = ("M447.3 53.9 Q450 51 454 51 H485 Q488 51 489 54 L536.5 188 Q538 192 534 192 H503 Q500.5 192 499.5 189 "
              "L490 159 H388 L359 191 Q358 192 355.5 192 H325 Q321 192 324 188 Z "
              "M461 78 L411 134 H482 Z")
C_D = ("M615 51 H735 C750 51 760.5 61 756.5 75 L754 83 Q753 86 750 86 H725 Q721 86 722 82 "
       "L722.4 81 Q724 76 719 76 H623 C617 76 613.8 79 612 85 L591 155 C589.2 161 591 163 597 163 "
       "H691 C695 163 698 160 699 157 Q700 154 703 154 H729 Q734 154 732.5 158 L729.5 168 "
       "C725.3 182 712 192 696 192 H581 C564 192 551 181 556 164 L581 81 C586.7 62 600 51 615 51 Z")
E_D = ("M816 51 H955 Q960 51 958.5 56 L953.5 72 Q952.25 76 948 76 H823 C818 76 815 79 813.5 84 "
       "L807.5 104 Q807 106 810 106 H907 Q912 106 910.5 111 L905.5 128 Q904.3 132 900 132 H804 "
       "Q801 132 800 135 L793 158 Q791.5 163 797 163 H922 Q927 163 925.5 168 L919.5 188 "
       "Q918.3 192 914 192 H780 C764 192 752.4 181 757.5 164 L784 76 C788.5 61 800 51 816 51 Z")
LBRACE_D = ("M124 10 H119 C90 10 68 22 62 43 L52 86 C47.8 104 36 111 17 111 H15 Q13 111 12.5 114 "
            "L10 127 Q9.4 130 12.5 130 H18 C32 130 39 140 35.5 154 L24 199 C17 227 37 240 58 240 "
            "H69 Q72 240 73 237 L75 228 Q76 225 72 225 H68 C54 225 47 215 51 201 L63.5 154 "
            "C68 137 61 128 46 124 L41 123 C37 122 37.5 119 41.5 118 L49 116 C65 112 75.4 103 79 88 "
            "L89 46 C92.3 32 102 25 118 25 H121 Q124 25 124.5 22 L127 13 Q128 10 124 10 Z")
RBRACE_D = ("M984 10 H996 C1019 10 1034.8 25 1030 51 L1023.5 86 C1020.7 101 1027 111 1041 111 H1047 "
            "Q1051 111 1050 115 L1047 127 Q1046.2 130 1043 130 H1040 C1025 130 1014 140 1011.5 153 "
            "L1002 199 C996.4 226 978 240 951 240 H941 Q937 240 938 236 L940 228 Q940.75 225 944 225 "
            "H949 C963 225 971.5 216 975 201 L985.5 153 C988.95 137 998 129 1014 124 L1020 122 "
            "C1024 120.67 1024 119 1020 118 L1015 117 C1001 113 993.4 103 996.5 88 L1004.5 49 "
            "C1007.6 34 1000 25 985 25 H982 Q978 25 979 22 L981 13 Q982 10 984 10 Z")
STRIPE_DS = [
    "M147 214 H389 Q393 214 392 218 L387 232 Q386 235 382 235 H140 Q137 235 138 231 L143 218 Q144 214 147 214 Z",
    "M416 214 H658 Q662 214 661 218 L656 232 Q655 235 651 235 H409 Q406 235 407 231 L412 218 Q413 214 416 214 Z",
    "M685 214 H927 Q931 214 930 218 L925 232 Q924 235 920 235 H678 Q675 235 676 231 L681 218 Q682 214 685 214 Z",
]
# Favicon-scale stripe (64-unit grid), repeated at +15 / +30.
FAV_STRIPE_D = "M11.5 48 H24 Q24.7 48 24.5 48.7 L23.3 52.5 Q23.1 53 22.6 53 H10.1 Q9.4 53 9.6 52.3 L10.8 48.5 Q11 48 11.5 48 Z"
FAV_S_TRANSFORM = "matrix(.22 0 0 .22 -19.8 1)"

# Measured (Chrome getBBox) bounds, wordmark units.
WM_BOUNDS = (25.9, 15.0, 1038.2, 245.0)          # full {SACE} lockup
BF_BOUNDS = (107.75, 38.5, 950.85, 222.5)        # brace-free SACE + stripes
# Favicon-grid bounds of S + stripes: S 9.19..54.83 x 12.22..43.24, stripes 9.42..54.7 x 48..53
MARK_BOUNDS = (9.19, 12.22, 54.83, 53.0)


def num(v):
    s = f"{v:.2f}".rstrip("0").rstrip(".")
    return "0" if s in ("-0", "") else s


# ---------------------------------------------------------------- contrast
def lum(hexc):
    r, g, b = (int(hexc[i:i + 2], 16) / 255 for i in (1, 3, 5))
    f = lambda c: c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)


def contrast(a, b):
    la, lb = sorted((lum(a), lum(b)), reverse=True)
    return (la + 0.05) / (lb + 0.05)


# ---------------------------------------------------------------- building blocks
def letters(ink):
    """The four letters in final wordmark coordinates (fill=ink, or inherit if None)."""
    fill = f' fill="{ink}"' if ink else ""
    a_d = A_D_POLISH if A_CORNER_POLISH else A_D
    out = [f'<g{fill} transform="translate(-10 -12.5)">']
    for key, d, extra in (("S", S_D, ""), ("A", a_d, ' fill-rule="evenodd"'),
                          ("C", C_D, ""), ("E", E_D, "")):
        dx = KERN[key]
        tr = f' transform="translate({num(dx)} 0)"' if dx else ""
        out.append(f'  <path{extra}{tr} d="{d}"/>')
    out.append("</g>")
    return out


def braces(ink):
    fill = f' fill="{ink}"' if ink else ""
    rdx = KERN["E"]
    return [f'<g{fill}>',
            f'  <path transform="translate(16 5)" d="{LBRACE_D}"/>',
            f'  <path transform="translate({num(-14 + rdx)} 5)" d="{RBRACE_D}"/>',
            "</g>"]


def stripes(colors):
    out = ['<g transform="translate(-30 -12.5)">']
    for d, c in zip(STRIPE_DS, colors):
        fill = f' fill="{c}"' if c else ""
        out.append(f'  <path{fill} d="{d}"/>')
    out.append("</g>")
    return out


def mark_parts(ink, colors):
    """S + 3 stripes on the 64-unit favicon grid."""
    fill = f' fill="{ink}"' if ink else ""
    out = [f'<path{fill} transform="{FAV_S_TRANSFORM}" d="{S_D}"/>']
    for i, c in enumerate(colors):
        cf = f' fill="{c}"' if c else ""
        tr = f' transform="translate({15 * i} 0)"' if i else ""
        out.append(f'<path{cf}{tr} d="{FAV_STRIPE_D}"/>')
    return out


def centered_mark(ink, colors, scale=1.0, cx=32, cy=32):
    """Mark group translated/scaled so its measured bounds centre on (cx, cy)."""
    x0, y0, x1, y1 = MARK_BOUNDS
    mx, my = (x0 + x1) / 2, (y0 + y1) / 2
    tr = (f"translate({num(cx)} {num(cy)}) scale({num(scale)}) translate({num(-mx)} {num(-my)})"
          if scale != 1 else f"translate({num(cx - mx)} {num(cy - my)})")
    return [f'<g transform="{tr}">'] + ["  " + p for p in mark_parts(ink, colors)] + ["</g>"]


def svg_doc(viewbox, body, title, label="SACE", width=None, height=None, extra=""):
    vb = " ".join(num(v) for v in viewbox)
    wh = f' width="{num(width)}" height="{num(height)}"' if width else ""
    inner = "\n  ".join(body)
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{vb}"{wh} role="img" '
            f'aria-label="{label}"{extra}>\n  <title>{title}</title>\n  {inner}\n</svg>\n')


def padded(bounds, pad):
    x0, y0, x1, y1 = bounds
    return (x0 - pad, y0 - pad, x1 - x0 + 2 * pad, y1 - y0 + 2 * pad)


# ---------------------------------------------------------------- variants
V = {}  # name -> dict(svg=..., kind=..., size=(w,h) display size, ...)


def add(name, svg, kind, w, h, **kw):
    V[name] = dict(svg=svg, kind=kind, w=w, h=h, **kw)


WM_VB = (2.05, 0, 1060, 260)  # recentred after kerning
add("sace-apollo-dark", svg_doc(WM_VB, letters(CREAM) + braces(CREAM) + stripes(STRIPES_DARK),
                                "SACE Apollo wordmark (for dark backgrounds)", width=1060, height=260),
    "dark", 1060, 260)
add("sace-apollo-light", svg_doc(WM_VB, letters(SLATE) + braces(SLATE) + stripes(STRIPES_LIGHT),
                                 "SACE Apollo wordmark (for light backgrounds)", width=1060, height=260),
    "light", 1060, 260)
add("sace-apollo-mono", svg_doc(WM_VB, ['<g fill="currentColor">'] + letters(None) + braces(None)
                                + stripes((None,) * 3) + ["</g>"],
                                "SACE Apollo wordmark (one color)", width=1060, height=260),
    "mono", 1060, 260)

BF_VB = padded(BF_BOUNDS, 24)
add("sace-apollo-wordmark-dark", svg_doc(BF_VB, letters(CREAM) + stripes(STRIPES_DARK),
                                         "SACE Apollo brace-free wordmark (for dark backgrounds)",
                                         width=BF_VB[2], height=BF_VB[3]), "dark", BF_VB[2], BF_VB[3])
add("sace-apollo-wordmark-light", svg_doc(BF_VB, letters(SLATE) + stripes(STRIPES_LIGHT),
                                          "SACE Apollo brace-free wordmark (for light backgrounds)",
                                          width=BF_VB[2], height=BF_VB[3]), "light", BF_VB[2], BF_VB[3])

MK_VB = padded(MARK_BOUNDS, 2)
MK_W, MK_H = MK_VB[2] * 8, MK_VB[3] * 8
add("sace-apollo-mark-dark", svg_doc(MK_VB, mark_parts(CREAM, STRIPES_DARK),
                                     "SACE Apollo monogram (for dark backgrounds)", width=MK_W, height=MK_H),
    "dark", MK_W, MK_H)
add("sace-apollo-mark-light", svg_doc(MK_VB, mark_parts(SLATE, STRIPES_LIGHT),
                                      "SACE Apollo monogram (for light backgrounds)", width=MK_W, height=MK_H),
    "light", MK_W, MK_H)
add("sace-apollo-mark-mono", svg_doc(MK_VB, ['<g fill="currentColor">'] + mark_parts(None, (None,) * 3) + ["</g>"],
                                     "SACE Apollo monogram (one color)", width=MK_W, height=MK_H),
    "mono", MK_W, MK_H)

IC_VB = (0, 0, 64, 64)
add("sace-apollo-icon-dark", svg_doc(IC_VB, [f'<rect width="64" height="64" rx="13" fill="{SLATE}"/>']
                                     + centered_mark(CREAM, STRIPES_DARK),
                                     "SACE Apollo app icon (dark)", label="SACE Apollo", width=256, height=256),
    "tile", 256, 256)
add("sace-apollo-icon-light", svg_doc(IC_VB, [f'<rect width="64" height="64" rx="13" fill="{CREAM}"/>',
                                              f'<rect x=".5" y=".5" width="63" height="63" rx="12.5" fill="none" '
                                              f'stroke="{SLATE}" stroke-opacity=".12"/>']
                                      + centered_mark(SLATE, STRIPES_LIGHT),
                                      "SACE Apollo app icon (light)", label="SACE Apollo", width=256, height=256),
    "tile", 256, 256)
add("sace-apollo-icon-mono", svg_doc(IC_VB, ['<defs><mask id="sace-apollo-icon-mono-cut" maskUnits="userSpaceOnUse" '
                                             'x="0" y="0" width="64" height="64">',
                                             '  <rect width="64" height="64" fill="#fff"/>']
                                     + ["  " + p for p in centered_mark("#000", ("#000",) * 3)]
                                     + ["</mask></defs>",
                                        '<rect width="64" height="64" rx="13" fill="currentColor" '
                                        'mask="url(#sace-apollo-icon-mono-cut)"/>'],
                                     "SACE Apollo app icon (one color)", label="SACE Apollo", width=256, height=256),
    "tile-mono", 256, 256)
add("sace-apollo-favicon", svg_doc(IC_VB, [f'<rect width="64" height="64" rx="13" fill="{SLATE}"/>']
                                   + centered_mark(CREAM, STRIPES_DARK),
                                   "SACE Apollo favicon", label="SACE Apollo", width=32, height=32),
    "tile", 256, 256)

ADAPT_SCALE = 1.3
ADAPT_STYLE = (f"<style>.sa-ink{{fill:{SLATE}}}.sa-o{{fill:{OCHRE_LIGHT}}}"
               f"@media (prefers-color-scheme:dark){{.sa-ink{{fill:{CREAM}}}.sa-o{{fill:{OCHRE}}}}}</style>")


def adaptive_body(scheme=None):
    """scheme None -> media-query driven; 'light'/'dark' -> forced fills (for PNG/sheet)."""
    if scheme is None:
        ink, cols, head = None, (TERRA, None, TEAL), [ADAPT_STYLE]
    else:
        ink = SLATE if scheme == "light" else CREAM
        cols = (TERRA, OCHRE_LIGHT if scheme == "light" else OCHRE, TEAL)
        head = []
    body = centered_mark(ink, cols, scale=ADAPT_SCALE)
    if scheme is None:
        body = [l.replace('<path transform="matrix', '<path class="sa-ink" transform="matrix') for l in body]
        body = [l.replace('<path transform="translate(15 0)"', '<path class="sa-o" transform="translate(15 0)"')
                for l in body]
    return head + body


def adaptive_svg(scheme=None):
    return svg_doc(IC_VB, adaptive_body(scheme), "SACE Apollo adaptive favicon", label="SACE Apollo",
                   width=32, height=32)


add("sace-apollo-favicon-adaptive", adaptive_svg(), "adaptive", 256, 256)

BN_W, BN_H = 1280, 640


def banner(ink, cols, bg, title):
    s = 840 / 1060
    x0, y0, x1, y1 = WM_BOUNDS
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    tr = f"translate({num(BN_W / 2 - cx * s)} {num(BN_H / 2 - cy * s)}) scale({s:.5f})"
    body = [f'<rect width="{BN_W}" height="{BN_H}" fill="{bg}"/>', f'<g transform="{tr}">'] \
        + ["  " + l for l in letters(ink) + braces(ink) + stripes(cols)] + ["</g>"]
    return svg_doc((0, 0, BN_W, BN_H), body, title, width=BN_W, height=BN_H)


add("sace-apollo-banner-dark", banner(CREAM, STRIPES_DARK, SLATE, "SACE Apollo social banner (dark)"),
    "banner", BN_W, BN_H)
add("sace-apollo-banner-light", banner(SLATE, STRIPES_LIGHT, OFFWHITE, "SACE Apollo social banner (light)"),
    "banner", BN_W, BN_H)


# ---------------------------------------------------------------- write SVGs
def write_svgs():
    OUT.mkdir(parents=True, exist_ok=True)
    for name, v in V.items():
        (OUT / f"{name}.svg").write_text(v["svg"])
    print(f"wrote {len(V)} SVGs")


# ---------------------------------------------------------------- PNG rendering
def strip_xml_size(svg, w, h):
    """Inline copy sized for a wrapper page."""
    import re
    head, rest = svg.split(">", 1)
    head = re.sub(r' width="[^"]*" height="[^"]*"', "", head)
    return f'{head} width="{num(w)}" height="{num(h)}">{rest}'


def page(inner, w, h, bg):
    bgcss = bg if bg else "transparent"
    return (f'<!doctype html><html><head><meta charset="utf-8"><style>html,body{{margin:0;padding:0;'
            f'background:{bgcss};width:{w}px;height:{h}px;overflow:hidden}}'
            f'.c{{width:{w}px;height:{h}px;display:flex;align-items:center;justify-content:center;color:{SLATE}}}'
            f'svg{{display:block}}</style></head><body><div class="c">{inner}</div></body></html>')


def chrome_shot(html_path, png_path, w, h, transparent, extra=()):
    png_path.parent.mkdir(parents=True, exist_ok=True)
    if png_path.exists():
        png_path.unlink()
    args = [CHROME, "--headless=new", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=2",
            f"--user-data-dir={WORK / 'chrome'}", f"--window-size={w},{h}", f"--screenshot={png_path}",
            *extra]
    if transparent:
        args.append("--default-background-color=00000000")
    args.append(f"file://{html_path}")
    subprocess.run(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=120)
    assert png_path.exists(), f"chrome wrote nothing for {png_path}"
    pw, ph = png_size(png_path)
    assert (pw, ph) == (2 * w, 2 * h), f"{png_path.name}: got {pw}x{ph}, want {2 * w}x{2 * h}"


def png_size(p):
    data = p.read_bytes()[:24]
    return struct.unpack(">II", data[16:24])


def corner_alpha(p):
    """Alpha of pixel (0,0) of an RGBA PNG (valid for any filter type on the first pixel)."""
    data = p.read_bytes()
    pos, idat, ctype = 8, b"", None
    while pos < len(data):
        ln, typ = struct.unpack(">I4s", data[pos:pos + 8])
        chunk = data[pos + 8:pos + 8 + ln]
        if typ == b"IHDR":
            ctype = chunk[9]
        elif typ == b"IDAT":
            idat += chunk
        pos += 12 + ln
    if ctype != 6:
        return 255
    raw = zlib.decompressobj().decompress(idat, 8)
    return raw[4]


def render(name, v, transparent):
    kind, w, h = v["kind"], v["w"], v["h"]
    svg = v["svg"]
    if kind == "adaptive":
        svg = adaptive_svg("light")
    if kind == "banner":
        pw, ph, dw, dh = w, h, w, h
    elif kind in ("tile", "tile-mono", "adaptive"):
        pw, ph, dw, dh = 256, 256, 256, 256
    elif name.startswith("sace-apollo-mark"):
        dw = 400
        dh = dw * h / w
        pw = ph = 560
    else:
        dw, dh = w, h
        pw, ph = int(round(w + 160)), int(round(h + 160))
    bg = None
    if not transparent:
        bg = {"dark": SLATE, "light": OFFWHITE, "mono": OFFWHITE, "adaptive": OFFWHITE}.get(kind)
    html = WORK / "pages" / f"{name}{'-t' if transparent else ''}.html"
    html.parent.mkdir(parents=True, exist_ok=True)
    html.write_text(page(strip_xml_size(svg, dw, dh), pw, ph, bg))
    out = (PNG_T if transparent else PNG) / f"{name}.png"
    tile_like = kind in ("tile", "tile-mono") or (transparent and kind != "banner")
    chrome_shot(html, out, pw, ph, transparent or kind in ("tile", "tile-mono"))
    if tile_like:
        a = corner_alpha(out)
        assert a == 0, f"{out.name}: corner alpha {a}, expected transparent"
    return out


def render_extra_adaptive():
    """Explicit light/dark tab states of the adaptive favicon."""
    outs = []
    for scheme, bg in (("light", OFFWHITE), ("dark", SLATE)):
        html = WORK / "pages" / f"adaptive-{scheme}.html"
        html.write_text(page(strip_xml_size(adaptive_svg(scheme), 256, 256), 256, 256, bg))
        out = PNG / f"sace-apollo-favicon-adaptive-{scheme}-tab.png"
        chrome_shot(html, out, 256, 256, False)
        outs.append(out)
    return outs


# ---------------------------------------------------------------- overview sheet
def inline(name, w, h=None):
    v = V[name]
    svg = adaptive_svg("light") if v["kind"] == "adaptive" else v["svg"]
    if h is None:
        h = w * v["h"] / v["w"]
    return strip_xml_size(svg, w, h)


def sheet_html():
    css = f"""
    *{{box-sizing:border-box}} html,body{{margin:0;background:#E9E6E0;font:500 14px/1.4 -apple-system,Helvetica,Arial,sans-serif;color:{SLATE}}}
    .wrap{{width:1600px;padding:48px 56px 56px}}
    h1{{font-size:28px;margin:0 0 4px;letter-spacing:-.01em}} .sub{{color:#5b6068;margin:0 0 32px}}
    h2{{font-size:13px;text-transform:uppercase;letter-spacing:.12em;color:#5b6068;margin:36px 0 12px}}
    .row{{display:flex;gap:20px;align-items:stretch}}
    .card{{flex:1;border-radius:14px;display:flex;flex-direction:column;align-items:center;justify-content:center;padding:36px 24px 16px;gap:18px;min-height:150px}}
    .d{{background:{SLATE};color:{CREAM}}} .l{{background:{OFFWHITE};color:{SLATE};box-shadow:inset 0 0 0 1px rgba(23,27,32,.08)}}
    .w{{background:#FFFFFF;color:{SLATE};box-shadow:inset 0 0 0 1px rgba(23,27,32,.08)}}
    .cap{{font-size:12px;opacity:.6;font-family:ui-monospace,Menlo,monospace}}
    .nav{{height:56px;border-radius:12px;display:flex;align-items:center;padding:0 24px;gap:28px;font-size:14px}}
    .nav .sp{{flex:1}} .nav span{{opacity:.7}}
    .fav{{display:flex;align-items:flex-end;gap:22px}}
    .fav div{{display:flex;flex-direction:column;align-items:center;gap:6px}}
    canvas.px{{image-rendering:pixelated;width:96px;height:96px}}
    .tab{{display:flex;align-items:center;gap:8px;height:34px;padding:0 14px;border-radius:9px 9px 0 0;font-size:12px}}
    """
    def card(cls, inner, cap):
        return f'<div class="card {cls}">{inner}<div class="cap">{cap}</div></div>'

    parts = [f'<div class="wrap"><h1>SACE Apollo — brand kit</h1>'
             f'<p class="sub">Wordmarks, monograms, app icons, favicons and social banners. '
             f'Ochre on light surfaces tuned {OCHRE} → {OCHRE_LIGHT}.</p>']
    parts.append("<h2>Primary wordmark {SACE}</h2><div class='row'>")
    parts.append(card("d", inline("sace-apollo-dark", 620), "sace-apollo-dark.svg"))
    parts.append(card("l", inline("sace-apollo-light", 620), "sace-apollo-light.svg"))
    parts.append("</div><div class='row' style='margin-top:20px'>")
    parts.append(card("d", inline("sace-apollo-mono", 420), "sace-apollo-mono.svg · currentColor"))
    parts.append(card("w", inline("sace-apollo-mono", 420), "sace-apollo-mono.svg · currentColor"))
    parts.append("</div><h2>Brace-free wordmark</h2><div class='row'>")
    parts.append(card("d", inline("sace-apollo-wordmark-dark", 460), "sace-apollo-wordmark-dark.svg"))
    parts.append(card("l", inline("sace-apollo-wordmark-light", 460), "sace-apollo-wordmark-light.svg"))
    parts.append("</div><h2>Monogram marks</h2><div class='row'>")
    parts.append(card("d", inline("sace-apollo-mark-dark", 150), "mark-dark"))
    parts.append(card("l", inline("sace-apollo-mark-light", 150), "mark-light"))
    parts.append(card("w", inline("sace-apollo-mark-mono", 150), "mark-mono"))
    parts.append(card("d", inline("sace-apollo-mark-mono", 150), "mark-mono"))
    parts.append("</div><h2>App icons</h2><div class='row'>")
    for cls in ("l", "d"):
        icons = "".join(f'<div>{inline(n, 128)}</div>' for n in
                        ("sace-apollo-icon-dark", "sace-apollo-icon-light", "sace-apollo-icon-mono"))
        parts.append(card(cls, f'<div style="display:flex;gap:28px;color:inherit">{icons}</div>',
                          "icon-dark · icon-light · icon-mono (256 display / 128 shown)"))
    parts.append("</div><h2>Navbar scale</h2>")
    for cls, wm, bf in (("d", "sace-apollo-dark", "sace-apollo-wordmark-dark"),
                        ("l", "sace-apollo-light", "sace-apollo-wordmark-light")):
        parts.append(f'<div class="nav {cls}" style="margin-bottom:12px">{inline(wm, 28 * 1060 / 260, 28)}'
                     f'<span>Docs</span><span>Protocol</span><span>Blog</span><div class="sp"></div>'
                     f'{inline(bf, 20 * BF_VB[2] / BF_VB[3], 20)}<span style="opacity:.5">28px / 20px tall</span></div>')
    parts.append("<h2>Favicons — 64 / 32 / 16 px, plus true 16px raster ×6</h2><div class='row'>")
    fav_light = V["sace-apollo-favicon"]["svg"]
    for cls, scheme in (("l", "light"), ("d", "dark")):
        cells = []
        for sz in (64, 32, 16):
            cells.append(f'<div>{strip_xml_size(fav_light, sz, sz)}<span class="cap">{sz}</span></div>')
        cells.append(f'<div><canvas class="px" width="16" height="16" data-src="favicon"></canvas>'
                     f'<span class="cap">16 raster</span></div>')
        for sz in (64, 32, 16):
            cells.append(f'<div>{strip_xml_size(adaptive_svg(scheme), sz, sz)}<span class="cap">{sz}</span></div>')
        cells.append(f'<div><canvas class="px" width="16" height="16" data-src="adaptive-{scheme}"></canvas>'
                     f'<span class="cap">16 raster</span></div>')
        parts.append(card(cls, f'<div class="fav">{"".join(cells)}</div>',
                          f"favicon (tile) · favicon-adaptive ({scheme} tab)"))
    parts.append("</div><div class='row' style='margin-top:20px'>")
    for cls, tabbg, scheme in (("l", "#DEE1E6", "light"), ("d", "#202124", "dark")):
        tabs = (f'<div style="display:flex;gap:6px;background:{tabbg};padding:8px 8px 0;border-radius:10px;width:100%">'
                f'<div class="tab" style="background:{"#fff" if scheme == "light" else "#35363A"};color:{"#202124" if scheme == "light" else "#E8EAED"}">'
                f'{strip_xml_size(fav_light, 16, 16)} SACE — Apollo</div>'
                f'<div class="tab" style="background:{"#fff" if scheme == "light" else "#35363A"};color:{"#202124" if scheme == "light" else "#E8EAED"}">'
                f'{strip_xml_size(adaptive_svg(scheme), 16, 16)} SACE docs</div></div>')
        parts.append(card(cls, tabs, f"browser tabs ({scheme})"))
    parts.append("</div><h2>Social banners 1280×640</h2><div class='row'>")
    parts.append(f'<div style="flex:1">{inline("sace-apollo-banner-dark", 724)}</div>')
    parts.append(f'<div style="flex:1;box-shadow:0 0 0 1px rgba(23,27,32,.08)">{inline("sace-apollo-banner-light", 724)}</div>')
    parts.append("</div></div>")

    import base64
    srcs = {"favicon": fav_light, "adaptive-light": adaptive_svg("light"), "adaptive-dark": adaptive_svg("dark")}
    js_srcs = ",".join(f'"{k}":"data:image/svg+xml;base64,{base64.b64encode(v.encode()).decode()}"'
                       for k, v in srcs.items())
    script = ("<script>const S={" + js_srcs + "};"
              "document.querySelectorAll('canvas.px').forEach(c=>{const i=new Image();"
              "i.onload=()=>{const x=c.getContext('2d');x.drawImage(i,0,0,16,16);};i.src=S[c.dataset.src];});"
              "</script>")
    return f'<!doctype html><html><head><meta charset="utf-8"><style>{css}</style></head><body>{"".join(parts)}{script}</body></html>'


def render_sheet():
    html = WORK / "pages" / "sheet.html"
    html.write_text(sheet_html())
    # measure height
    probe = WORK / "pages" / "sheet-probe.html"
    probe.write_text(html.read_text().replace(
        "</body>", "<script>document.title='H'+document.documentElement.scrollHeight</script></body>"))
    dom = subprocess.run([CHROME, "--headless=new", "--disable-gpu", f"--user-data-dir={WORK / 'chrome'}",
                          "--window-size=1600,1000", "--dump-dom", f"file://{probe}"],
                         capture_output=True, text=True, timeout=120).stdout
    import re
    m = re.search(r"<title>H(\d+)</title>", dom)
    h = int(m.group(1)) if m else 3200
    out = PNG / "apollo-variants-sheet.png"
    chrome_shot(html, out, 1600, h, False, extra=("--virtual-time-budget=3000",))
    return out, h


def render_zooms():
    """Large crops for inspecting kerning and small-size rendering."""
    outs = []
    for name, vb, cls in (("zoom-dark-SAC", "102 20 700 200", SLATE), ("zoom-light-SAC", "102 20 700 200", OFFWHITE)):
        src = V["sace-apollo-dark" if "dark" in name else "sace-apollo-light"]["svg"]
        import re
        svg = re.sub(r'viewBox="[^"]*"', f'viewBox="{vb}"', src, count=1)
        html = WORK / "pages" / f"{name}.html"
        html.write_text(page(strip_xml_size(svg, 1400, 400), 1400, 400, cls))
        out = WORK / "zoom" / f"{name}.png"
        chrome_shot(html, out, 1400, 400, False)
        outs.append(out)
    return outs


if __name__ == "__main__":
    print(f"ochre {OCHRE} vs {OFFWHITE}: {contrast(OCHRE, OFFWHITE):.2f}:1, vs #FFFFFF {contrast(OCHRE, '#FFFFFF'):.2f}:1, "
          f"vs {CREAM}: {contrast(OCHRE, CREAM):.2f}:1")
    print(f"ochre-light {OCHRE_LIGHT} vs {OFFWHITE}: {contrast(OCHRE_LIGHT, OFFWHITE):.2f}:1, "
          f"vs #FFFFFF {contrast(OCHRE_LIGHT, '#FFFFFF'):.2f}:1, vs {CREAM}: {contrast(OCHRE_LIGHT, CREAM):.2f}:1")
    for c in (TERRA, TEAL):
        print(f"{c} vs {OFFWHITE}: {contrast(c, OFFWHITE):.2f}:1; vs {SLATE}: {contrast(c, SLATE):.2f}:1")
    print(f"ochre {OCHRE} vs {SLATE}: {contrast(OCHRE, SLATE):.2f}:1")
    write_svgs()
    if DO_PNG:
        solid = [render(n, v, False) for n, v in V.items()]
        trans = [render(n, v, True) for n, v in V.items()]
        extra = render_extra_adaptive()
        sheet, h = render_sheet()
        zooms = render_zooms()
        assert len(solid) == 15 and len(trans) == 15, (len(solid), len(trans))
        print(f"solid PNGs: {len(solid)} (+{len(extra)} adaptive tab states), transparent PNGs: {len(trans)}")
        print(f"sheet: {sheet} {png_size(sheet)} (css height {h})")
        for z in zooms:
            print("zoom:", z)
    svgs = sorted(OUT.glob("*.svg"))
    assert len(svgs) == 15, len(svgs)
    print("SVGs:", len(svgs))
