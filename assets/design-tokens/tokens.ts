// Generated from assets/design-tokens/tokens.json by build_tokens.py.
// Do not hand-edit. SACE Apollo Design System canonical tokens.

export const saceTokens = {
  "anchors": {
    "slate": "#171B20",
    "cream": "#F4EBD9",
    "offwhite": "#F8F7F4",
    "terracotta": "#D86036",
    "ochre": "#DCA54A",
    "ochreLight": "#C99536",
    "teal": "#477F91"
  },
  "primitives": {
    "slate": {
      "950": "#101317",
      "900": "#171B20",
      "850": "#1E232A",
      "800": "#262C35",
      "700": "#333B46",
      "600": "#495361",
      "500": "#5B6470",
      "400": "#949BA3",
      "300": "#B8C0C8"
    },
    "paper": {
      "0": "#FFFFFF",
      "50": "#F8F7F4",
      "100": "#F4EBD9",
      "200": "#EBE3D4",
      "300": "#D6CEC0",
      "400": "#B5AC9C",
      "500": "#CFC6B4"
    },
    "terracotta": {
      "300": "#F09B7A",
      "400": "#E57A52",
      "500": "#D86036",
      "600": "#AE431E",
      "700": "#8D3415"
    },
    "ochre": {
      "300": "#E9BE73",
      "400": "#DCA54A",
      "500": "#C99536",
      "600": "#9C6E19",
      "700": "#7D560F"
    },
    "teal": {
      "300": "#8EC0D0",
      "400": "#6BA7BA",
      "500": "#477F91",
      "600": "#2F6374",
      "700": "#224B59"
    },
    "sage": {
      "300": "#90CCB0",
      "400": "#6EB392",
      "500": "#4E8A6E",
      "600": "#2D6A4F",
      "700": "#21513C"
    },
    "crimson": {
      "300": "#EE9595",
      "400": "#E47373",
      "500": "#C44545",
      "600": "#A63030",
      "700": "#822222"
    }
  },
  "semantic": {
    "dark": {
      "bgCanvas": "#171B20",
      "bgSurface": "#1E232A",
      "bgElevated": "#262C35",
      "bgInset": "#101317",
      "borderSubtle": "#333B46",
      "borderStrong": "#495361",
      "fgPrimary": "#F4EBD9",
      "fgSecondary": "#CFC6B4",
      "fgMuted": "#949BA3",
      "fgOnAccent": "#171B20",
      "accentPrimary": "#D86036",
      "accentPrimaryHover": "#E57A52",
      "accentPrimaryText": "#E57A52",
      "accentPrimarySurface": "#2D211E",
      "accentSecondary": "#477F91",
      "accentSecondaryText": "#6BA7BA",
      "accentSecondarySurface": "#1B2930",
      "focusRing": "#6BA7BA",
      "statusSuccess": "#6EB392",
      "statusSuccessSurface": "#1A2B24",
      "statusWarning": "#DCA54A",
      "statusWarningSurface": "#2C261B",
      "statusDanger": "#E47373",
      "statusDangerSurface": "#2E1E21",
      "statusInfo": "#6BA7BA",
      "statusInfoSurface": "#1B2930",
      "diffAdded": "#6EB392",
      "diffAddedSurface": "#1A2B24",
      "diffRemoved": "#E47373",
      "diffRemovedSurface": "#2E1E21",
      "diffModified": "#DCA54A",
      "diffModifiedSurface": "#2C261B",
      "stripe1": "#D86036",
      "stripe2": "#DCA54A",
      "stripe3": "#477F91"
    },
    "light": {
      "bgCanvas": "#F8F7F4",
      "bgSurface": "#FFFFFF",
      "bgElevated": "#F4EBD9",
      "bgInset": "#EBE3D4",
      "borderSubtle": "#D6CEC0",
      "borderStrong": "#B5AC9C",
      "fgPrimary": "#171B20",
      "fgSecondary": "#3A424D",
      "fgMuted": "#5B6470",
      "fgOnAccent": "#FFFFFF",
      "accentPrimary": "#AE431E",
      "accentPrimaryHover": "#8D3415",
      "accentPrimaryText": "#AE431E",
      "accentPrimarySurface": "#FBECE6",
      "accentSecondary": "#2F6374",
      "accentSecondaryText": "#2F6374",
      "accentSecondarySurface": "#E4EFF2",
      "focusRing": "#2F6374",
      "statusSuccess": "#2D6A4F",
      "statusSuccessSurface": "#E3F0EA",
      "statusWarning": "#7D560F",
      "statusWarningSurface": "#F7EEDB",
      "statusDanger": "#A63030",
      "statusDangerSurface": "#F8E4E4",
      "statusInfo": "#2F6374",
      "statusInfoSurface": "#E4EFF2",
      "diffAdded": "#2D6A4F",
      "diffAddedSurface": "#E3F0EA",
      "diffRemoved": "#A63030",
      "diffRemovedSurface": "#F8E4E4",
      "diffModified": "#7D560F",
      "diffModifiedSurface": "#F7EEDB",
      "stripe1": "#D86036",
      "stripe2": "#C99536",
      "stripe3": "#477F91"
    }
  },
  "fontFamily": {
    "sans": "'Inter', -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif",
    "mono": "'JetBrains Mono', ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace"
  },
  "fontSize": {
    "xs": "0.75rem",
    "sm": "0.875rem",
    "base": "1rem",
    "lg": "1.125rem",
    "xl": "1.25rem",
    "2xl": "1.5rem",
    "3xl": "2rem"
  },
  "radius": {
    "sm": "4px",
    "md": "8px",
    "lg": "12px",
    "xl": "16px",
    "pill": "9999px"
  },
  "space": {
    "1": "4px",
    "2": "8px",
    "3": "12px",
    "4": "16px",
    "5": "20px",
    "6": "24px",
    "8": "32px",
    "10": "40px",
    "12": "48px"
  }
} as const;

export type SaceThemeMode = keyof typeof saceTokens.semantic;
export type SaceSemanticTokens = (typeof saceTokens.semantic)[SaceThemeMode];
