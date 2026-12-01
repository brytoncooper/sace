# SACE Apollo Design System

**Mandatory brand rule:** All SACE web apps, dashboards, documentation sites, desktop/mobile UIs, slides, and CLI/TUI themes **MUST** use the Apollo brand colors and design tokens defined in [`tokens.json`](./tokens.json). Do **not** introduce ad-hoc hex colors, default framework palettes (such as generic Tailwind blue/gray or Material purple), or unapproved logo variants.

---

## 1. Canonical Brand Anchors

These seven hex values define the SACE Apollo identity and must not be altered:

| Role | Token | Hex | Usage |
| --- | --- | --- | --- |
| **Apollo Slate** | `--sace-brand-slate` | `#171B20` | Primary dark-mode canvas; light-mode primary ink and dark icon tile. |
| **Apollo Cream** | `--sace-brand-cream` | `#F4EBD9` | Primary dark-mode ink; light icon tile and warm highlight surface. |
| **Apollo Off-White** | `--sace-brand-offwhite` | `#F8F7F4` | Primary light-mode canvas. |
| **Apollo Terracotta** | `--sace-brand-terracotta` | `#D86036` | Stripe 1 — primary brand accent, active markers, hero highlights. |
| **Apollo Ochre (Dark)** | `--sace-brand-ochre` | `#DCA54A` | Stripe 2 on dark surfaces — warnings, staged/modified indicators. |
| **Apollo Ochre (Light)** | `--sace-brand-ochre-light` | `#C99536` | Stripe 2 tuned for light/cream surfaces. |
| **Apollo Slate Teal** | `--sace-brand-teal` | `#477F91` | Stripe 3 — info states, secondary accents, focus rings, links. |

Two low-chroma companion families complete UI and diff semantics without clashing with the three brand stripes:
- **Apollo Sage** (`#6EB392` dark / `#2D6A4F` light): verified proofs, passing tests, added diff lines.
- **Apollo Crimson** (`#E47373` dark / `#A63030` light): errors, destructive actions, removed diff lines (kept distinct from Terracotta CTAs).

---

## 2. Semantic Token Rules

Always reference **semantic tokens** (never raw primitives) in UI components so dark and light themes stay consistent and WCAG AA accessible (`>= 4.5:1` for all 36 foreground/background pairs):

- **Surfaces:** `--sace-bg-canvas`, `--sace-bg-surface`, `--sace-bg-elevated`, `--sace-bg-inset`
- **Borders:** `--sace-border-subtle`, `--sace-border-strong`
- **Typography:** `--sace-fg-primary`, `--sace-fg-secondary`, `--sace-fg-muted`, `--sace-fg-on-accent`
- **Brand actions:** `--sace-accent-primary`, `--sace-accent-primary-hover`, `--sace-accent-primary-text`, `--sace-accent-secondary`, `--sace-focus-ring`
- **Status & diffs:** `--sace-status-{success,warning,danger,info}` (with matching `-surface` tints) and `--sace-diff-{added,removed,modified}` (with `-surface` tints)
- **Brand stripes:** `--sace-stripe-1`, `--sace-stripe-2`, `--sace-stripe-3`
- **Fonts:** Inter / system sans (`--sace-font-sans`) and JetBrains Mono (`--sace-font-mono`)

### Accessibility Note on Terracotta & Ochre
- On **dark surfaces**, `--sace-accent-primary` (`#D86036`) pairs with dark slate ink (`--sace-fg-on-accent: #171B20`), while terracotta text uses `--sace-accent-primary-text` (`#E57A52`).
- On **light surfaces**, solid primary buttons and accent text use `--sace-terracotta-600` (`#AE431E`) with `#FFFFFF` label text, and warning text uses `--sace-ochre-700` (`#7D560F`). Reserve `#D86036` and `#C99536` on light surfaces for graphical stripes, icons, and borders.

---

## 3. Logo Usage (`assets/logo/`)

| Surface / Context | Asset |
| --- | --- |
| Dark backgrounds (`#171B20` / dark mode) | [`../logo/sace-apollo-dark.svg`](../logo/sace-apollo-dark.svg) |
| Light backgrounds (`#F8F7F4` / `#FFFFFF`) | [`../logo/sace-apollo-light.svg`](../logo/sace-apollo-light.svg) |
| Monochrome / single-color (`currentColor`) | [`../logo/sace-apollo-mono.svg`](../logo/sace-apollo-mono.svg) |
| Tight navbars (brace-free) | [`../logo/sace-apollo-wordmark-dark.svg`](../logo/sace-apollo-wordmark-dark.svg) / [`../logo/sace-apollo-wordmark-light.svg`](../logo/sace-apollo-wordmark-light.svg) |
| Browser favicon (light & dark tab bars) | [`../logo/sace-apollo-favicon-adaptive.svg`](../logo/sace-apollo-favicon-adaptive.svg) |
| App icon / avatar tile | [`../logo/sace-apollo-icon-dark.svg`](../logo/sace-apollo-icon-dark.svg) / [`../logo/sace-apollo-icon-light.svg`](../logo/sace-apollo-icon-light.svg) |
| Retro / pixel accent | [`../logo/sace-apollo-pixel.svg`](../logo/sace-apollo-pixel.svg) |
| Social / README banners (1280×640) | [`../logo/sace-apollo-banner-dark.svg`](../logo/sace-apollo-banner-dark.svg) / [`../logo/sace-apollo-banner-light.svg`](../logo/sace-apollo-banner-light.svg) |

---

## 4. Consuming & Regenerating Tokens

[`tokens.json`](./tokens.json) is the single source of truth (W3C Design Tokens format).

- **Web / CSS:** Import [`tokens.css`](./tokens.css). Defaults to light mode, follows `prefers-color-scheme: dark`, and supports explicit overrides via `<html data-theme="dark">` or `<html data-theme="light">`.
- **TypeScript / React / Tailwind:** Import `saceTokens` from [`tokens.ts`](./tokens.ts).
- **Rust / CLI / TUI / Templates:** Read [`tokens.toml`](./tokens.toml).
- **Visual specimen:** Open [`preview.html`](./preview.html) in a browser.

After editing [`tokens.json`](./tokens.json), regenerate and verify WCAG AA contrast:

```sh
python3 assets/design-tokens/build_tokens.py
python3 assets/design-tokens/build_tokens.py --check
```
