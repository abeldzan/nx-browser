# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users
Keyboard-first developers and power users on Apple Silicon Macs. They keep docs, dashboards and a shell open side by side all day, install tools with Homebrew, and want their browser to arrange pages the way a tiling window manager arranges apps.

## Product Purpose
NxBrowser is a fast, keyboard-first web browser for macOS, written in Rust. It draws its interface with native AppKit and renders pages with the system WebKit. The landing page (site/, GitHub Pages) exists to get those users to install it: `brew install --cask abeldzan/tap/nxbrowser` or the DMG.

## Positioning
Pages are windows that tile like a window manager: spaces hold split-tree tiles (or floating windows that snap), each window holds its own tabs, and everything moves by keyboard. Lead with tiling and spaces; the rest (⌘K palette, built-in terminal, Chrome extensions, isolated profiles) supports it.

## Capabilities and Constraints
- Native AppKit UI, WKWebView (Safari's engine). Apple Silicon, macOS 14+. Ad-hoc signed, not notarized; the cask clears quarantine. Updates itself from GitHub releases.
- Spaces (⌥⌘←/→), tiling split tree or floating with snapping, focus ⌃⌘+arrows, move ⌃⇧⌘+arrows, tear off and merge windows, ⌥-click peek.
- ⌘K palette: tabs, bookmarks, history, spaces, profiles, extensions, actions; scopes (@tabs %, @bookmarks *, @history ^, @actions >, @spaces); in-place settings; calculator; 25+ bangs.
- Terminal tabs (⌥⌘T) on alacritty_terminal: mouse reporting, bracketed paste, kitty graphics; restore in the same folder.
- Chrome Web Store extensions (MV2/MV3) on WebKit's native extension runtime; the store's own button reads "Add to NxBrowser"; per-profile; native messaging.
- Isolated profiles (own WebKit data store each), private profiles, ad/tracker blocking, HTTPS-only, per-site permissions.
- Password manager: AES-256-GCM, key in Keychain, Touch ID to reveal; generator, health checks, CSV import/export.
- Lazy web views, tab suspension (30 min / 12 live tabs default), continuous session save.
- Light/dark/system theme, any accent colour, reduced motion; every shortcut rebindable.
- MIT licensed, source at github.com/abeldzan/nx-browser.

## Brand Commitments
- Name: NxBrowser. App icon: the window-with-traffic-lights "N X >_" mark (site/icon.svg, crates/app/nxBrowser.icon).

## Evidence on Hand
- Screenshots of the running app (site/img/), captured from the app itself.
- Live GitHub star count from the public GitHub API (confirmed by the user).
- No testimonials, user counts, benchmarks or press. Never invent them.

## Product Principles
- Keyboard first: every action reachable and rebindable from the keys.
- Native over imitation: real AppKit controls and the system WebKit, not a custom engine or web UI.
- Nothing lost: sessions, tabs and terminals come back after a crash or restart.
- Isolation by default: profiles never share data.
