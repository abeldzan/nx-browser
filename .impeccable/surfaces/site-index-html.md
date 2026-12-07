---
version: 1
slug: "site-index-html"
primary_target: "site/index.html"
related_targets: []
---

# Landing page (site/index.html)

Mode: Persuade. Audience: keyboard-first developers on Apple Silicon Macs. Action: copy the Homebrew command or download the DMG. Proof: real app screenshots, a working palette demo, live GitHub star count; no invented claims. Constraints: static GitHub Pages, no build step, self-hosted assets.

## Direction contract

THESIS: The page tiles itself. The first viewport is a space of three tiled windows and the arrow keys move focus between them. It refuses the centred headline over a glowing screenshot.

OWN-WORLD: Near-black stage (#0b0b0c) cut by 10px gutters into rounded 14px graphite tiles (#18181b) with native-style title bars. One system-blue (#0a84ff) focus ring marks the active tile and is the only accent. Mona Sans, tight and heavy for display; ui-monospace only for commands and terminal text. Screenshots are the windows' content, never floating decoration.

STORY: A visitor sees a browser that tiles like their window manager, believes it is native, fast and keyboard-driven by using keys on the page itself, and copies the brew command or downloads.

FIRST VIEWPORT: Full-viewport split. Left: a tall focused tile with nav, an ~88px headline "Pages tile like your window manager.", one-line lede, the brew command with Copy, Download and GitHub (live stars). Right: a page tile (real app screenshot) over a terminal tile typing the install. A shortcut chip shows ⌃⌘ + arrows moving focus.

FORM: Split Tree, rank 1 of 7 on my list (shown as the pick, chosen by the user). seed:27a9d2ce13ce9da8. Signature interaction: a sticky stage whose split tree re-splits through one, two, three tiles, floating, then slides to the next space as you scroll; grid tracks and the focus ring glide with exponential ease-out.

FINISH: unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance
