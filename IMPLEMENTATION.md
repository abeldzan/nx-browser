# Implementation tracker

Checked items are implemented in this repository. The spec stays in `plan.md`.

## Decisions

- [x] macOS first, with the engine behind a platform module
- [x] Direct WKWebView instead of Wry, so each profile can use its own persistent `WKWebsiteDataStore`
- [x] WebKit's native web extension runtime (`WKWebExtensionController`, as in Safari), so Chrome Web Store extensions run unmodified
- [x] Many saved profiles, few live WebViews (suspension)

## Sprint 1 — foundation

- [x] Rust workspace with a native AppKit interface (first built on GPUI, since replaced)
- [x] Window with toolbar and content region
- [x] WKWebView embedded in the window
- [x] WebView bounds follow the layout
- [x] URL bar, back, forward, refresh
- [x] Page title and loading state
- [x] Keyboard focus, scrolling, text selection, and resize path
- [x] Links do not open external windows
- [x] JavaScript execution
- [x] Startup, memory, and idle CPU measurements

## Phase 2 — profiles and isolation

- [x] Profile model and SQLite persistence
- [x] Separate persistent `WKWebsiteDataStore` per profile
- [x] Create, rename, delete, and switch profiles
- [x] Two profiles keep independent website data across restart

## Phase 3 — tabs and sessions

- [x] Create, close, and switch tabs
- [x] Sessions per profile
- [x] Restore tabs after restart
- [x] Tab lifecycle: active, background, suspended, closed
- [x] Suspended tabs drop their WebView and reload when opened

## Phase 4 — extensions

- [x] WebKit runs backgrounds (MV2/MV3), content scripts, popups, options pages and the `chrome.*`/`browser.*` APIs
- [x] One extension controller per profile, so extension storage stays per profile
- [x] Tabs and the browser window exposed to extensions (`tabs`, `windows`, `activeTab`, `action` badges)
- [x] Install from the Chrome Web Store (the listing's own button, relabelled "Add to NxBrowser"; pasted link or id) and Load unpacked
- [x] Popups open as a native popover under the clicked button, sized by WebKit to the page; options pages and side panels open as floating windows
- [x] Pin extensions to the sidebar
- [x] Example extension
- [x] Suspended tabs stay listed to extensions; `tabs.captureVisibleTab`; manifest `commands` shortcuts; prompted permission grants saved across launches
- [x] Store extensions get a polyfill that defines `Symbol.dispose`/`Symbol.asyncDispose` (missing in this WebKit, needed by `using`), keeps the service worker alive while an extension page is open, and moves `WebSocket` in service workers into the hidden keep-alive page: WebKit runs workers on the main thread, where their own `new WebSocket()` deadlocks the extension's process (Bitwarden's login froze on it)
- [x] WebSockets from extension service workers, run in the hidden keep-alive page and tunnelled over a port
- [x] Runtime `action.setIcon` and `action.disable` on the title bar buttons
- [x] Native messaging (`runtime.sendNativeMessage`/`connectNative`) through Chrome's host manifests; `chrome.downloads.download` through the same bridge into the app
- [x] Stubs for the Chrome namespaces WebKit lacks (bookmarks, history, sessions, tts, browsingData, proxy…), only for extensions that ask for them
- [x] `bookmarks`, `history`, `topSites`, `sessions.getRecentlyClosed` and `downloads.search` read the browser's own data, of the extension's profile only and only with the matching permission; changes still fail
- [x] Extension new tab pages (`chrome_url_overrides.newtab`); `.crx` installs from disk (under an id from their path: the header id is unverified)
- [x] Action button right-click menu (`contexts: ["action"]`), `setTitle` tooltips, and `openPanelOnActionClick` (a side-panel button fires `action.onClicked`; the panel opens when the extension asked for it or doesn't listen)

## Phase 5 — performance

- [x] Lazy WebView creation
- [x] Configurable tab suspension
- [x] Background scripts only for enabled extensions
- [x] Navigation updates come from WebKit delegates
- [x] Metrics for startup, process RSS, and WebKit process RSS

## Phase 6 — browser features

- [x] Downloads
- [x] History
- [x] Bookmarks
- [x] Keyboard shortcuts
- [x] Find in page
- [x] Website permission decisions
- [x] Web Inspector (`WKWebView.inspectable`)
- [x] Extension management UI
- [x] Profile import/export
- [x] Crash recovery via session persistence
- [x] Reopen closed tab (⌘⇧T, last 20 per run, keeps window layout)
- [x] Per-site zoom (⌘+ / ⌘− / ⌘0), remembered per host and listed in Settings
- [x] Address bar suggestions from bookmarks and history (↑/↓/Enter/Esc)
- [x] ⌘1…9 and ⌃Tab / ⌃⇧Tab tab switching, ⌘P print, page load progress bar
- [x] Status toasts
- [x] HTML5 element fullscreen (video players)
- [x] Private profiles (palette: New private profile): in-memory WebKit store, no history, purged at launch; extensions don't run there
- [x] Mute tab (palette) and a speaker on tabs playing sound (private `_setPageMuted:` / `_isPlayingAudio`)
- [x] Built-in ad/tracker blocking: WebKit content rules from Peter Lowe's list (`scripts/update-blocklist.sh`), third-party requests only; network blocking, no cosmetic filtering
- [x] Peek: ⌥-click a link opens a floating preview; Esc closes it, the window button keeps it

## Phase 7 — customization and motion

- [x] Accent color, interface density (comfortable / compact), reduce motion
- [x] Animated find bar, library panel, window open/close, load bar and toasts; reduce motion turns them off

## Verification

Proven by `cargo test --workspace` and `cargo run -p nxbrowser -- --self-test` (`SELFTEST OK`):

- Two profiles on the same origin keep separate `localStorage` (`A` vs `B`) in the same process, via distinct `WKWebsiteDataStore` identifiers.
- JavaScript evaluation returns `2`.
- WebView frame follows the content region (`840×577`).
- Startup time and process RSS are recorded (self-test sample: 1292 ms, ~131 MB RSS).
- SQLite restores a profile and its tab URL after the database is reopened.
- The bundled example extension's content script runs on a test page through WebKit's extension runtime.
- Host match patterns and the tab suspension cap behave as coded.

Not exercised by those runs, so treat them as implemented but unproven in a live window:

- Typing in the URL bar, scrolling a real page, and selecting page text.
- Two profiles surviving a full quit and relaunch (WebKit disk store, not just SQLite).
- Downloads, find-in-page, permission prompts, and profile import/export clicks.
- Idle CPU staying near zero. The metric is printed; the 60 fps target is not a pass/fail check.
- Profile export is JSON metadata plus the data-store UUID, not a copy of WebKit’s on-disk store.
- Downloads use `ureq`, not `WKDownload`.
- DevTools is `WKWebView.setInspectable(true)` (Safari Develop menu), not an in-app inspector.
