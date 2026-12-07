// NxBrowser: the Chrome Web Store listing's "Add to Chrome" button installs the extension here instead. Runs in an
// isolated world, main frame only; the app takes the extension id from the tab's address, never from this script.
(() => {
  if (location.hostname !== "chromewebstore.google.com") return;
  const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.nxStore;
  if (!handler) return;
  const LABELS = { available: "Add to NxBrowser", installing: "Adding…", installed: "Added to NxBrowser" };
  let button = null;
  let page = "";
  // "" until the app answers: the button stays off meanwhile.
  let state = "";

  // The listing's header is the section holding its name; its last button is the store's install button, whatever
  // language it's labelled in.
  // shortcut: found by the store's layout, not a stable hook; look again if a store redesign leaves the button alone.
  const find = () => {
    if (!location.pathname.startsWith("/detail/")) return null;
    const header = document.querySelector("main h1")?.closest("section");
    const buttons = header ? header.querySelectorAll("button") : [];
    return buttons[buttons.length - 1] || null;
  };

  // Idempotent, so the observer that calls it settles after one pass.
  const paint = () => {
    if (!button) return;
    const text = LABELS[state] || LABELS.available;
    const span = [...button.querySelectorAll("span")].find((candidate) => !candidate.childElementCount && candidate.textContent.trim());
    if (span && span.textContent !== text) span.textContent = text;
    const disabled = state !== "available";
    if (button.disabled !== disabled) button.disabled = disabled;
  };

  // "state" or "install"; the app answers "available", "installing" or "installed" (null when it isn't a listing).
  const ask = async (what) => {
    const asked = page;
    let answer = "";
    try {
      answer = JSON.parse(await handler.postMessage(what)) || "";
    } catch (_) {}
    if (asked !== page) return;
    state = answer;
    paint();
    if (state === "installing") setTimeout(() => asked === page && ask("state"), 1000);
  };

  const sync = () => {
    const found = find();
    if (found !== button || location.href !== page) {
      [button, page, state] = [found, location.href, ""];
      if (button) ask("state");
    }
    paint();
  };

  // Ahead of the store's own handlers, which would try Chrome's install API. Only a real click installs.
  window.addEventListener(
    "click",
    (event) => {
      if (!button || !button.contains(event.target)) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      if (!event.isTrusted || state !== "available") return;
      state = "installing";
      paint();
      ask("install");
    },
    true,
  );
  new MutationObserver(sync).observe(document.documentElement, { childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ["disabled"] });
  sync();
})();
