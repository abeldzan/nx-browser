---
name: NxBrowser site
description: The marketing site for NxBrowser, a page cut into tiled windows on a dark stage.
colors:
  stage: "#0b0b0c"
  tile: "#161618"
  tile-raised: "#1d1d20"
  title-bar: "#222226"
  control: "#2c2c30"
  control-hover: "#38383d"
  hairline: "rgb(255 255 255 / .08)"
  ink: "#f4f4f1"
  muted: "#a1a1a6"
  focus-blue: "#0a84ff"
  focus-blue-ink: "#4aa3ff"
  action-blue: "#0071e3"
  action-blue-hover: "#0062c4"
  prompt-green: "#30d158"
  terminal: "#0e0e10"
typography:
  display:
    fontFamily: "Mona Sans, -apple-system, BlinkMacSystemFont, system-ui, sans-serif"
    fontSize: "clamp(44px, 6.1vw, 92px)"
    fontWeight: 700
    lineHeight: 0.98
    letterSpacing: "-0.04em"
    fontVariation: "'wdth' 92"
  headline:
    fontFamily: "Mona Sans, -apple-system, BlinkMacSystemFont, system-ui, sans-serif"
    fontSize: "clamp(32px, 3.6vw, 52px)"
    fontWeight: 700
    lineHeight: 1.04
    letterSpacing: "-0.03em"
    fontVariation: "'wdth' 95"
  title:
    fontFamily: "Mona Sans, -apple-system, BlinkMacSystemFont, system-ui, sans-serif"
    fontSize: "21px"
    fontWeight: 700
    lineHeight: 1.2
    letterSpacing: "-0.015em"
  body:
    fontFamily: "Mona Sans, -apple-system, BlinkMacSystemFont, system-ui, sans-serif"
    fontSize: "17px"
    fontWeight: 400
    lineHeight: 1.55
  label:
    fontFamily: "Mona Sans, -apple-system, BlinkMacSystemFont, system-ui, sans-serif"
    fontSize: "13px"
    fontWeight: 400
    lineHeight: 1.3
  mono:
    fontFamily: "ui-monospace, SF Mono, Menlo, monospace"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.65
rounded:
  key: "6px"
  inset: "9px"
  control: "11px"
  tile: "14px"
  palette: "16px"
  pill: "999px"
spacing:
  gutter: "10px"
  bar-x: "14px"
  tile-text: "28px"
  pad: "clamp(24px, 3.2vw, 48px)"
components:
  button-primary:
    backgroundColor: "{colors.action-blue}"
    textColor: "#ffffff"
    rounded: "{rounded.control}"
    padding: "0 20px"
    height: "48px"
    typography: "{typography.body}"
  button-primary-hover:
    backgroundColor: "{colors.action-blue-hover}"
  button-secondary:
    backgroundColor: "{colors.control}"
    textColor: "{colors.ink}"
    rounded: "{rounded.control}"
    padding: "0 20px"
    height: "48px"
  button-secondary-hover:
    backgroundColor: "{colors.control-hover}"
  tile:
    backgroundColor: "{colors.tile}"
    textColor: "{colors.ink}"
    rounded: "{rounded.tile}"
  title-bar:
    backgroundColor: "{colors.title-bar}"
    textColor: "{colors.muted}"
    typography: "{typography.label}"
    padding: "0 14px"
    height: "38px"
  command:
    backgroundColor: "{colors.stage}"
    textColor: "#e6e6e1"
    typography: "{typography.mono}"
    rounded: "{rounded.control}"
    padding: "0 8px 0 18px"
    height: "54px"
  kbd:
    backgroundColor: "#2a2a2e"
    textColor: "{colors.ink}"
    rounded: "{rounded.key}"
    padding: ".12em .45em"
  palette-row-active:
    backgroundColor: "{colors.action-blue}"
    textColor: "#ffffff"
    rounded: "{rounded.inset}"
    height: "46px"
---

# Design System: NxBrowser site

> **Scope.** This system covers the marketing site in `site/` (GitHub Pages) only. It is not the design system of the native macOS app, whose UI is AppKit and follows the system's own controls, accent colour and theme. Do not carry these tokens into `crates/`.

## Overview

**Creative North Star: "The Page Tiles Itself"**

The site is a desktop, not a document. A near-black stage is cut by thin, even gutters into rounded graphite windows, each with a native-style title bar, and the page reads as a sequence of spaces that a window manager has arranged. Screenshots of the running app are the content of those windows, never floating decoration. Copy sits inside a tile like any other window's content.

Density is calm and macOS-native: large tight display type, generous tile padding, muted secondary text, and one cold blue that means "this has focus". Motion is the window manager's motion: grid tracks re-split, windows glide to new rectangles, the focus ring moves, and spaces slide sideways, all on one exponential ease-out.

**Key Characteristics:**
- One stage colour, one tile colour, one title-bar colour; depth comes from tone, not shadow.
- A 10px gutter everywhere tiles meet, on the outside edge too.
- System blue is the only accent and marks focus or the primary action.
- Mona Sans heavy and condensed for display; monospace only for commands and terminal text.
- Layouts are uneven split trees, never rows of equal cards.

## Colors

A dark, near-neutral graphite palette with a single system blue, plus terminal green confined to prompts.

### Primary
- **Focus Blue** (focus-blue): the focus ring on the active tile, keyboard focus outlines, the text caret, the tour progress marker. It means "this is where the keys go".
- **Focus Blue Ink** (focus-blue-ink): the lighter tint used when blue is text on dark, such as the accent word in the hero headline and a shortcut row lit by a real keypress.
- **Action Blue** (action-blue, hover action-blue-hover): the fill of the primary button (Download) and the selected palette row, where white text sits on blue.

### Secondary
- **Prompt Green** (prompt-green): the `$` prompt in commands and terminals and the "Copied" confirmation. Terminal semantics only, never decoration.

### Neutral
- **Stage** (stage): the page background, the gutters between tiles, and the recessed well of the install command.
- **Graphite Tile** (tile): every window surface.
- **Raised Graphite** (tile-raised): insets inside a tile, such as screenshot frames and profile chips.
- **Title Bar** (title-bar): the 38px bar across the top of a window.
- **Control Graphite** (control, hover control-hover): secondary buttons, Copy, palette icon wells, unlit progress segments.
- **Terminal Black** (terminal): terminal tile backgrounds, a step darker than the stage.
- **Hairline** (hairline): the 1px inset edge on every tile and the row dividers in spec lists, shortcut lists and the palette.
- **Ink** (ink) and **Muted Grey** (muted): primary and secondary text. Muted carries ledes, nav links, labels and spec keys.

### Named Rules
**The One Accent Rule.** Blue is the only accent. It marks focus, the primary action, or a selection, and nothing else. A second hue appears only where the depicted product shows it (terminal green, a profile's own colour).

**The Focus Means Blue Rule.** Exactly one tile in a space carries the 2px blue ring at a time; every other tile keeps the 1px hairline.

## Typography

**Display Font:** Mona Sans (self-hosted variable woff2, weight 200 to 900, width 75 to 125%), falling back to -apple-system and system-ui
**Body Font:** Mona Sans
**Label/Mono Font:** ui-monospace (SF Mono, Menlo)

**Character:** A heavy, slightly condensed grotesk set tight for display, relaxed for body; the monospace stays inside commands and terminals so it reads as real shell text.

### Hierarchy
- **Display** (700, clamp 44 to 92px, 0.98, width 92%, -0.04em): the hero headline, capped near 11ch. The closing section uses the same treatment at clamp 40 to 76px.
- **Headline** (700, clamp 32 to 52px, 1.04, width 95%, -0.03em): section and tour-step heads.
- **Title** (700, 21px, 1.2, -0.015em): feature tile heads in the mosaic.
- **Body** (400, 17px, 1.55): running text. Ledes and captions go to 18 to 21px in muted grey, held to 34 to 52ch.
- **Label** (400 to 600, 13 to 15px): title bars, nav, spec rows, footers, palette footers. Sentence case, no tracking.
- **Mono** (14px, 1.65): the install command (15px) and terminal panes (13 to 14px).

### Named Rules
**The Shell-Only Mono Rule.** Monospace is used only for text a user would type or a shell would print. Key caps use the sans.

**The Tight Display Rule.** Headings are always 700 with negative tracking and balanced wrapping; body uses pretty wrapping. No uppercase labels.

## Layout

Every section is a **space**: a CSS grid padded by the 10px gutter on all sides with 10px between tiles, so the stage shows through as a uniform lattice. Spaces are split asymmetrically (hero 1.05fr / 1fr with the right column split 1.75 / 1; tour 1fr / 2.2fr; palette 1fr / 1.6fr; shortcuts 1fr / 2fr; close 1.5fr / 1fr). The feature mosaic is a 12-column named-area grid with uneven spans, collapsing to 6 columns at 1100px and one column at 860px.

Inside tiles, content padding is clamp(24px, 3.2vw, 48px) for copy tiles and 26 to 28px for mosaic text. The hero fills the viewport (between 640px and 1100px tall). The tour is a sticky 100svh space whose windows are absolutely positioned by percentage rectangles minus half a gutter on each side, so the gutter holds as they re-split.

At 860px and below every split becomes a single column, the hero drops its opening animation, title-bar hints hide, and the install command wraps. A floating mini nav appears at the bottom centre once the hero scrolls away.

### Named Rules
**The Lattice Rule.** Tiles meet only across the 10px gutter. Nothing straddles a gutter, and no tile touches the viewport edge.

**The Uneven Tree Rule.** Splits are unequal fractions. A row of equal cards is off-system.

## Elevation & Depth

Flat by default: tiles have no drop shadow, only a 1px inset hairline, and depth comes from three tonal steps (stage, tile, title bar). Real shadows appear only on things that float above the tiling, the way a floating window does on a desktop.

### Shadow Vocabulary
- **Tile edge** (`box-shadow: inset 0 0 0 1px rgb(255 255 255 / .08)`): every tile at rest.
- **Focus ring** (`box-shadow: inset 0 0 0 2px #0a84ff`): the focused tile, transitioned with the ease-out.
- **Floating window** (`0 18px 50px rgb(0 0 0 / .6)` added to the edge): windows in a floating space.
- **Overlay** (`0 30px 80px rgb(0 0 0 / .6)` with a 10% white inset edge and 28px backdrop blur): the command palette.
- **Mini nav** (`0 12px 40px rgb(0 0 0 / .45)` with 18px backdrop blur): the bottom floating nav.
- **Key cap** (`inset 0 -1px 0 rgb(0 0 0 / .5), inset 0 1px 0 rgb(255 255 255 / .06)`): kbd elements.

### Named Rules
**The Only Floaters Cast Shadows Rule.** A tiled surface never casts a shadow. If it has a drop shadow, it must be floating over the tiling.

## Shapes

Continuous rounded rectangles on a nested scale: 14px tiles, 16px for the palette overlay, 11px for buttons and the command well, 9px for insets inside a tile (screenshot frames, palette rows, mini-nav button), 6 to 7px for key caps and icon wells. The only full pill is the depicted Chrome Web Store button. Tiles clip their content, so screenshots are cropped by the window, not framed.

## Components

### Buttons
- **Shape:** soft rectangle (11px), 48px tall, 20px horizontal padding, 600 weight 16px label, 9px icon gap.
- **Primary:** Action Blue with white text; one per view (Download).
- **Secondary:** Control Graphite with ink text (GitHub, which carries a live star count after a hairline divider in tabular figures).
- **Hover / Active:** background steps one tone (0.2s); press scales to 0.97 on the ease-out. Focus uses the global 2px blue outline offset 3px.
- **Compact:** 36px tall, 14px padding, 9px radius in the mini nav.

### Tile with title bar (signature)
- **Corner Style:** 14px, content clipped.
- **Background:** Graphite Tile; terminals use Terminal Black.
- **Border:** 1px inset hairline; 2px inset blue when focused.
- **Title bar:** 38px Title Bar strip, 14px side padding, 13px muted label with ellipsised URL and 70% opacity icons.
- **Content:** screenshots fill below the bar, anchored top-left.

### Install command
A recessed Stage-coloured well (11px, 54px tall, hairline inset, max 560px) holding the brew command in mono with a green, unselectable `$`, and a compact Copy button (38px, 8px radius) that turns translucent green with green text when done.

### Key caps
Sans 500 at 0.86em on #2a2a2e with a 6px radius and a bevel of inset light and dark lines. Used inline in prose, in hint chips, palette footers and shortcut rows.

### Command palette
A 620px frosted overlay (16px radius, 82% graphite with 28px blur and saturation) over a blurred screenshot. 60px input row with a blue caret, 46px result rows with 26px icon wells and muted shortcut hints; the active row fills Action Blue with white text. Footer and input are separated by hairlines.

### Spec rows and shortcut lists
Key/value rows divided by hairlines: muted key on the left, ink value right-aligned in 600 with tabular figures, 44px minimum (54px in the shortcut list, which lights a row in Focus Blue Ink when its keys are actually pressed).

### Navigation
In the hero tile: brand (28px icon, 700 18px) left, muted links right that turn ink on hover. Below the hero, a frosted mini nav floats at the bottom centre and slides in on the ease-out.

### Motion
One easing, `cubic-bezier(.16, 1, .3, 1)`, for every structural change: grid tracks splitting (1.1s), window rectangles (0.8s), space slides (0.9s), focus ring (0.35 to 0.4s), reveals (opacity and 24px rise, 0.7 to 0.9s). Colour-only hovers use 0.2s. Reduced motion removes all of it.

## Do's and Don'ts

### Do:
- **Do** cut every section into tiles on the stage with the 10px gutter, outside edges included.
- **Do** give windows a 38px title bar when they show a page or a terminal.
- **Do** put real app screenshots inside tiles, clipped and anchored top-left.
- **Do** reserve blue for focus, the primary action and selection; move the focus ring rather than adding a second highlight.
- **Do** animate layout changes on `cubic-bezier(.16, 1, .3, 1)` and honour reduced motion.
- **Do** show shortcuts as key caps in the sans.

### Don't:
- **Don't** add drop shadows to tiled surfaces; only floating windows, the palette and the mini nav cast them.
- **Don't** lay features out as a row of equal cards.
- **Don't** float screenshots as decoration outside a window or behind a glow.
- **Don't** introduce a second accent hue; green stays in shell prompts and copy confirmation.
- **Don't** use monospace for headings, labels or key caps.
- **Don't** apply these tokens to the native app's AppKit UI.
