#!/usr/bin/env python3
"""Generate platform design token files from tokens.json and verify WCAG AA contrast.

Usage:
    python3 assets/design-tokens/build_tokens.py
    python3 assets/design-tokens/build_tokens.py --check

Outputs (written beside tokens.json):
    - tokens.css   (CSS custom properties for light, dark, and prefers-color-scheme)
    - tokens.ts    (Typed TypeScript tokens for React/Vite/Tailwind apps)
    - tokens.toml  (Flat TOML palette for Rust CLI/TUI and backend templates)
    - preview.html (Interactive light/dark token and component specimen)
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
TOKENS_PATH = ROOT / "tokens.json"
LOGO_DIR = ROOT.parent / "logo"


def resolve_ref(root: dict, value: str) -> str:
    """Resolve DTCG alias strings like '{color.primitive.slate.900}'."""
    if not isinstance(value, str):
        return value
    m = re.fullmatch(r"\{([a-zA-Z0-9._-]+)\}", value)
    if not m:
        return value
    cur: object = root
    for part in m.group(1).split("."):
        cur = cur[part]  # type: ignore[index]
    return resolve_ref(root, cur["$value"])  # type: ignore[index]


def camel_to_kebab(name: str) -> str:
    return re.sub(r"([a-z0-9])([A-Z])", r"\1-\2", name).lower()


def rel_luminance(hex_color: str) -> float:
    h = hex_color.lstrip("#")
    r, g, b = (int(h[i : i + 2], 16) / 255.0 for i in (0, 2, 4))
    lin = lambda c: c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4
    return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)


def contrast_ratio(a: str, b: str) -> float:
    la, lb = sorted((rel_luminance(a), rel_luminance(b)), reverse=True)
    return (la + 0.05) / (lb + 0.05)


def extract(data: dict) -> dict:
    anchors = {k: resolve_ref(data, v["$value"]) for k, v in data["brand"]["anchors"].items()}
    primitives = {
        fam: {step: resolve_ref(data, tok["$value"]) for step, tok in steps.items()}
        for fam, steps in data["color"]["primitive"].items()
    }
    semantic = {
        mode: {k: resolve_ref(data, tok["$value"]) for k, tok in toks.items()}
        for mode, toks in data["color"]["semantic"].items()
    }
    font_family = {k: v["$value"] for k, v in data["typography"]["fontFamily"].items()}
    font_size = {k: v["$value"] for k, v in data["typography"]["fontSize"].items()}
    radius = {k: v["$value"] for k, v in data["radius"].items()}
    space = {k: v["$value"] for k, v in data["space"].items()}
    return {
        "anchors": anchors,
        "primitives": primitives,
        "semantic": semantic,
        "fontFamily": font_family,
        "fontSize": font_size,
        "radius": radius,
        "space": space,
    }


def verify_contrast(tokens: dict) -> list[tuple[str, str, str, float, float]]:
    """Verify WCAG AA (>= 4.5:1) for all semantic text/background pairings."""
    results: list[tuple[str, str, str, float, float]] = []
    failures: list[str] = []
    for mode in ("dark", "light"):
        s = tokens["semantic"][mode]
        pairs = [
            (f"{mode}: fgPrimary on bgCanvas", s["fgPrimary"], s["bgCanvas"], 4.5),
            (f"{mode}: fgPrimary on bgSurface", s["fgPrimary"], s["bgSurface"], 4.5),
            (f"{mode}: fgSecondary on bgCanvas", s["fgSecondary"], s["bgCanvas"], 4.5),
            (f"{mode}: fgSecondary on bgSurface", s["fgSecondary"], s["bgSurface"], 4.5),
            (f"{mode}: fgMuted on bgCanvas", s["fgMuted"], s["bgCanvas"], 4.5),
            (f"{mode}: fgMuted on bgSurface", s["fgMuted"], s["bgSurface"], 4.5),
            (f"{mode}: fgOnAccent on accentPrimary", s["fgOnAccent"], s["accentPrimary"], 4.5),
            (f"{mode}: accentPrimaryText on bgCanvas", s["accentPrimaryText"], s["bgCanvas"], 4.5),
            (f"{mode}: accentPrimaryText on accentPrimarySurface", s["accentPrimaryText"], s["accentPrimarySurface"], 4.5),
            (f"{mode}: accentSecondaryText on bgCanvas", s["accentSecondaryText"], s["bgCanvas"], 4.5),
            (f"{mode}: statusSuccess on bgCanvas", s["statusSuccess"], s["bgCanvas"], 4.5),
            (f"{mode}: statusSuccess on statusSuccessSurface", s["statusSuccess"], s["statusSuccessSurface"], 4.5),
            (f"{mode}: statusWarning on bgCanvas", s["statusWarning"], s["bgCanvas"], 4.5),
            (f"{mode}: statusWarning on statusWarningSurface", s["statusWarning"], s["statusWarningSurface"], 4.5),
            (f"{mode}: statusDanger on bgCanvas", s["statusDanger"], s["bgCanvas"], 4.5),
            (f"{mode}: statusDanger on statusDangerSurface", s["statusDanger"], s["statusDangerSurface"], 4.5),
            (f"{mode}: statusInfo on bgCanvas", s["statusInfo"], s["bgCanvas"], 4.5),
            (f"{mode}: statusInfo on statusInfoSurface", s["statusInfo"], s["statusInfoSurface"], 4.5),
        ]
        for label, fg, bg, minimum in pairs:
            ratio = contrast_ratio(fg, bg)
            results.append((label, fg, bg, ratio, minimum))
            if ratio < minimum:
                failures.append(f"FAIL {label}: {fg} on {bg} = {ratio:.2f}:1 (< {minimum}:1)")
    if failures:
        raise SystemExit("\n".join(failures))
    return results


def build_css(tokens: dict) -> str:
    lines = [
        "/* Generated from assets/design-tokens/tokens.json by build_tokens.py.",
        " * Do not hand-edit. SACE Apollo Design System canonical tokens.",
        " */",
        "",
        ":root {",
        "  /* Brand anchors */",
    ]
    for k, v in tokens["anchors"].items():
        lines.append(f"  --sace-brand-{camel_to_kebab(k)}: {v};")
    lines.append("")
    lines.append("  /* Primitive palette */")
    for fam, steps in tokens["primitives"].items():
        for step, v in steps.items():
            lines.append(f"  --sace-{fam}-{step}: {v};")
    lines.append("")
    lines.append("  /* Typography */")
    for k, v in tokens["fontFamily"].items():
        lines.append(f"  --sace-font-{k}: {v};")
    for k, v in tokens["fontSize"].items():
        lines.append(f"  --sace-text-{k}: {v};")
    lines.append("")
    lines.append("  /* Radii & Spacing */")
    for k, v in tokens["radius"].items():
        lines.append(f"  --sace-radius-{k}: {v};")
    for k, v in tokens["space"].items():
        lines.append(f"  --sace-space-{k}: {v};")
    lines.append("")
    lines.append("  /* Semantic tokens — Light theme (default) */")
    lines.append("  color-scheme: light;")
    for k, v in tokens["semantic"]["light"].items():
        lines.append(f"  --sace-{camel_to_kebab(k)}: {v};")
    lines.append("}")
    lines.append("")
    lines.append(":root[data-theme='dark'],")
    lines.append(".theme-dark {")
    lines.append("  /* Semantic tokens — Dark theme (Apollo native) */")
    lines.append("  color-scheme: dark;")
    for k, v in tokens["semantic"]["dark"].items():
        lines.append(f"  --sace-{camel_to_kebab(k)}: {v};")
    lines.append("}")
    lines.append("")
    lines.append("@media (prefers-color-scheme: dark) {")
    lines.append("  :root:not([data-theme='light']) {")
    lines.append("    color-scheme: dark;")
    for k, v in tokens["semantic"]["dark"].items():
        lines.append(f"    --sace-{camel_to_kebab(k)}: {v};")
    lines.append("  }")
    lines.append("}")
    lines.append("")
    return "\n".join(lines)


def build_ts(tokens: dict) -> str:
    payload = json.dumps(tokens, indent=2)
    return (
        "// Generated from assets/design-tokens/tokens.json by build_tokens.py.\n"
        "// Do not hand-edit. SACE Apollo Design System canonical tokens.\n\n"
        f"export const saceTokens = {payload} as const;\n\n"
        "export type SaceThemeMode = keyof typeof saceTokens.semantic;\n"
        "export type SaceSemanticTokens = (typeof saceTokens.semantic)[SaceThemeMode];\n"
    )


def build_toml(tokens: dict) -> str:
    lines = [
        "# Generated from assets/design-tokens/tokens.json by build_tokens.py.",
        "# Do not hand-edit. SACE Apollo Design System canonical tokens.",
        "",
        "[brand.anchors]",
    ]
    for k, v in tokens["anchors"].items():
        lines.append(f'{camel_to_kebab(k)} = "{v}"')
    for mode in ("dark", "light"):
        lines.append("")
        lines.append(f"[semantic.{mode}]")
        for k, v in tokens["semantic"][mode].items():
            lines.append(f'{camel_to_kebab(k)} = "{v}"')
    lines.append("")
    return "\n".join(lines)


def build_preview_html(tokens: dict) -> str:
    dark_logo = (LOGO_DIR / "sace-apollo-dark.svg").read_text() if (LOGO_DIR / "sace-apollo-dark.svg").exists() else ""
    light_logo = (LOGO_DIR / "sace-apollo-light.svg").read_text() if (LOGO_DIR / "sace-apollo-light.svg").exists() else ""

    def render_panel(mode: str, logo_svg: str) -> str:
        s = tokens["semantic"][mode]
        swatches = [
            ("bg-canvas", s["bgCanvas"]),
            ("bg-surface", s["bgSurface"]),
            ("bg-elevated", s["bgElevated"]),
            ("border-subtle", s["borderSubtle"]),
            ("fg-primary", s["fgPrimary"]),
            ("fg-muted", s["fgMuted"]),
            ("accent-primary", s["accentPrimary"]),
            ("accent-secondary", s["accentSecondary"]),
            ("status-success", s["statusSuccess"]),
            ("status-warning", s["statusWarning"]),
            ("status-danger", s["statusDanger"]),
            ("status-info", s["statusInfo"]),
        ]
        swatch_html = "".join(
            f'<div class="sw"><div class="chip" style="background:{val};border:1px solid {s["borderSubtle"]}"></div>'
            f'<div class="sw-name">{name}</div><div class="sw-hex">{val}</div></div>'
            for name, val in swatches
        )
        return f"""
        <section class="panel" style="background:{s['bgCanvas']};color:{s['fgPrimary']};border:1px solid {s['borderSubtle']};">
          <div class="panel-head">
            <div class="logo-wrap">{logo_svg}</div>
            <span class="pill" style="background:{s['bgElevated']};color:{s['fgSecondary']};border:1px solid {s['borderSubtle']};">
              Apollo {mode.upper()}
            </span>
          </div>
          <div class="stripes">
            <span style="background:{s['stripe1']}"></span>
            <span style="background:{s['stripe2']}"></span>
            <span style="background:{s['stripe3']}"></span>
          </div>
          <div class="sw-grid">{swatch_html}</div>
          <div class="card" style="background:{s['bgSurface']};border:1px solid {s['borderSubtle']};">
            <div class="card-top">
              <strong style="color:{s['fgPrimary']}">Symbol Transaction #42</strong>
              <div class="badges">
                <span class="badge" style="background:{s['statusSuccessSurface']};color:{s['statusSuccess']}">Verified</span>
                <span class="badge" style="background:{s['statusWarningSurface']};color:{s['statusWarning']}">Staged</span>
                <span class="badge" style="background:{s['statusInfoSurface']};color:{s['statusInfo']}">MVCC</span>
                <span class="badge" style="background:{s['statusDangerSurface']};color:{s['statusDanger']}">Conflict</span>
              </div>
            </div>
            <p style="color:{s['fgSecondary']};margin:6px 0 12px;font-size:13px;">
              Parallel agents edit distinct symbols in the same file without lock contention.
            </p>
            <div class="code" style="background:{s['bgInset']};border:1px solid {s['borderSubtle']};">
              <div class="line" style="background:{s['diffRemovedSurface']};color:{s['diffRemoved']}">- fn merge_tx(base: Rev) -&gt; Result&lt;Rev&gt;</div>
              <div class="line" style="background:{s['diffAddedSurface']};color:{s['diffAdded']}">+ fn rebase_tx(tx: TxId, head: Rev) -&gt; Result&lt;Rev&gt;</div>
              <div class="line" style="color:{s['fgMuted']}">  // Zero conflicts across 12 concurrent symbol edits</div>
            </div>
            <div class="actions">
              <button class="btn" style="background:{s['accentPrimary']};color:{s['fgOnAccent']};border:none;">Commit Slice</button>
              <button class="btn" style="background:{s['bgElevated']};color:{s['fgPrimary']};border:1px solid {s['borderStrong']};">Inspect Diff</button>
              <a class="link" style="color:{s['accentSecondaryText']}" href="#">View Lean Proof -&gt;</a>
            </div>
          </div>
        </section>"""

    return f"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>SACE Apollo Design System — Token Specimen</title>
<style>
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0; padding: 24px;
    background: #101317; color: #F4EBD9;
    font-family: {tokens['fontFamily']['sans']};
  }}
  h1 {{ margin: 0 0 6px; font-size: 20px; letter-spacing: -0.01em; }}
  .sub {{ margin: 0 0 20px; font-size: 13px; color: #949BA3; }}
  .grid {{ display: grid; grid-template-columns: 1fr; gap: 20px; max-width: 960px; margin: 0 auto; }}
  .panel {{ border-radius: 14px; padding: 20px; }}
  .panel-head {{ display: flex; align-items: center; justify-content: space-between; margin-bottom: 14px; }}
  .logo-wrap {{ width: 140px; }}
  .logo-wrap svg {{ width: 100%; height: auto; display: block; }}
  .pill {{ font-size: 11px; font-weight: 600; letter-spacing: 0.06em; padding: 4px 10px; border-radius: 999px; font-family: {tokens['fontFamily']['mono']}; }}
  .stripes {{ display: grid; grid-template-columns: repeat(3, 1fr); gap: 6px; margin-bottom: 16px; }}
  .stripes span {{ height: 5px; border-radius: 3px; display: block; }}
  .sw-grid {{ display: grid; grid-template-columns: repeat(6, 1fr); gap: 8px; margin-bottom: 16px; }}
  .sw {{ display: flex; flex-direction: column; gap: 3px; }}
  .chip {{ height: 28px; border-radius: 6px; }}
  .sw-name {{ font-size: 10px; font-family: {tokens['fontFamily']['mono']}; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  .sw-hex {{ font-size: 10px; opacity: 0.7; font-family: {tokens['fontFamily']['mono']}; }}
  .card {{ border-radius: 10px; padding: 14px; }}
  .card-top {{ display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; }}
  .badges {{ display: flex; gap: 6px; flex-wrap: wrap; }}
  .badge {{ font-size: 11px; font-weight: 600; padding: 2px 8px; border-radius: 999px; font-family: {tokens['fontFamily']['mono']}; }}
  .code {{ border-radius: 8px; padding: 8px 10px; font-family: {tokens['fontFamily']['mono']}; font-size: 12px; display: flex; flex-direction: column; gap: 3px; margin-bottom: 12px; }}
  .line {{ padding: 2px 6px; border-radius: 4px; }}
  .actions {{ display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }}
  .btn {{ font-family: inherit; font-size: 12px; font-weight: 600; padding: 7px 14px; border-radius: 8px; cursor: pointer; }}
  .link {{ font-size: 12px; font-weight: 600; text-decoration: none; }}
</style>
</head>
<body>
  <div class="grid">
    <div>
      <h1>SACE Apollo Design System</h1>
      <p class="sub">Canonical dark &amp; light tokens generated from assets/design-tokens/tokens.json (WCAG AA verified).</p>
    </div>
    {render_panel("dark", dark_logo)}
    {render_panel("light", light_logo)}
  </div>
</body>
</html>
"""


def main() -> int:
    check_only = "--check" in sys.argv
    data = json.loads(TOKENS_PATH.read_text(encoding="utf-8"))
    tokens = extract(data)
    results = verify_contrast(tokens)

    outputs = {
        ROOT / "tokens.css": build_css(tokens),
        ROOT / "tokens.ts": build_ts(tokens),
        ROOT / "tokens.toml": build_toml(tokens),
        ROOT / "preview.html": build_preview_html(tokens),
    }

    if check_only:
        stale = []
        for path, expected in outputs.items():
            if not path.exists() or path.read_text(encoding="utf-8") != expected:
                stale.append(str(path.relative_to(ROOT)))
        if stale:
            print(f"Stale generated token files: {', '.join(stale)}", file=sys.stderr)
            return 1
        print(f"OK: {len(results)} WCAG AA contrast checks passed; {len(outputs)} token files up to date.")
        return 0

    for path, content in outputs.items():
        path.write_text(content, encoding="utf-8")
        print(f"wrote {path.name}")
    print(f"verified {len(results)} WCAG AA contrast pairs (min {min(r[3] for r in results):.2f}:1)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
