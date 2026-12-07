use serde_json::Value;
use std::path::Path;

const POLYFILL: &str = include_str!("polyfill.js");
const POLYFILL_FILE: &str = "nx-polyfill.js";
const WORKER_FILE: &str = "nx-background.js";
/// A page that only runs the polyfill; the engine keeps one open per extension so its background stays loaded.
pub const KEEPALIVE_FILE: &str = "nx-keepalive.html";

/// Makes a store-installed extension load the polyfill for Chrome-only APIs WebKit lacks, ahead
/// of its background and pages. Idempotent; only for copies we unpacked, never a user's folder.
pub fn patch_missing_apis(dir: &Path) -> anyhow::Result<()> {
    std::fs::write(dir.join(POLYFILL_FILE), POLYFILL)?;
    std::fs::write(dir.join(KEEPALIVE_FILE), format!("<!doctype html><script src=\"/{POLYFILL_FILE}\"></script>"))?;
    let manifest_path = dir.join("manifest.json");
    let text = std::fs::read_to_string(&manifest_path)?;
    let mut manifest: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let mut changed = false;
    // `get_mut`, not `[]`: indexing a missing key for writing adds it as null, which WebKit then reads.
    if let Some(background) = manifest.get_mut("background") {
        if let Some(worker) = background["service_worker"].as_str().filter(|worker| *worker != WORKER_FILE).map(str::to_string) {
            let worker = worker.trim_start_matches('/');
            let loader = if background["type"] == "module" {
                format!("import '/{POLYFILL_FILE}';\nimport '/{worker}';\n")
            } else {
                format!("importScripts('/{POLYFILL_FILE}', '/{worker}');\n")
            };
            std::fs::write(dir.join(WORKER_FILE), loader)?;
            background["service_worker"] = WORKER_FILE.into();
            changed = true;
        } else if let Some(scripts) = background.get_mut("scripts").and_then(Value::as_array_mut) {
            if scripts.first().and_then(Value::as_str) != Some(POLYFILL_FILE) {
                scripts.insert(0, POLYFILL_FILE.into());
                changed = true;
            }
        }
    }
    // The polyfill's `chrome.downloads`, `bookmarks`, `history`, `topSites` and `sessions` reach the app through native
    // messaging, which WebKit only opens with this permission.
    let asks = |key: &str, permission: &str| manifest[key].as_array().is_some_and(|list| list.iter().any(|entry| entry == permission));
    let bridged = ["downloads", "bookmarks", "history", "topSites", "sessions"].iter().any(|api| asks("permissions", api) || asks("optional_permissions", api));
    if bridged && !asks("permissions", "nativeMessaging") {
        match manifest.get_mut("permissions").and_then(Value::as_array_mut) {
            Some(permissions) => permissions.push("nativeMessaging".into()),
            None => manifest["permissions"] = serde_json::json!(["nativeMessaging"]),
        }
        changed = true;
    }
    if changed {
        std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;
    }
    patch_pages(dir)
}

/// Copies a folder the user picked into `dest` and patches the copy, so unpacked extensions get the
/// polyfill too without their files being rewritten. Replaces what was there, so a rebuild shows up on reload.
/// Skipped when nothing in `src` changed since the last copy by this version, so launch doesn't recopy every time.
pub fn patch_unpacked_copy(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let stamp = dest.join(".nxbrowser-copy");
    let copied = stamp.metadata().and_then(|meta| meta.modified()).ok().filter(|_| std::fs::read_to_string(&stamp).ok().as_deref() == Some(env!("CARGO_PKG_VERSION")));
    if copied.is_some_and(|copied| newest_change(src).is_some_and(|newest| newest <= copied)) {
        return Ok(());
    }
    let _ = std::fs::remove_dir_all(dest);
    copy_dir(src, dest)?;
    patch_missing_apis(dest)?;
    std::fs::write(stamp, env!("CARGO_PKG_VERSION"))?;
    Ok(())
}

/// The latest modification time of anything under `dir` (folders too, so a deleted file counts).
fn newest_change(dir: &Path) -> Option<std::time::SystemTime> {
    let mut newest = dir.metadata().and_then(|meta| meta.modified()).ok()?;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let when = if kind.is_dir() && !skipped(&entry.file_name()) { newest_change(&entry.path()) } else { entry.metadata().and_then(|meta| meta.modified()).ok() };
        newest = newest.max(when.unwrap_or(newest));
    }
    Some(newest)
}

/// Version control folders: never part of an extension, and large.
fn skipped(name: &std::ffi::OsStr) -> bool {
    name == ".git" || name == ".hg" || name == ".svn"
}

/// Symlinked folders are skipped (one pointing up would recurse forever); symlinked files are copied.
fn copy_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let (from, to) = (entry.path(), dest.join(entry.file_name()));
        if entry.file_type()?.is_dir() && skipped(&entry.file_name()) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            copy_dir(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Chrome enum constants WebKit lacks, as the values Chrome gives them. They can't be polyfilled:
/// WebKit's API objects take no new properties, and swapping the `chrome` global breaks popups.
/// Also Chrome's extension URL scheme: code that trusts `sender.url` only when it starts with
/// `chrome-extension://<id>/` (Kluff's sign-in) would reject its own pages here.
const CONSTANTS: [(&str, &str); 3] = [
    ("chrome.scripting.ExecutionWorld.ISOLATED", "\"ISOLATED\""),
    ("chrome.scripting.ExecutionWorld.MAIN", "\"MAIN\""),
    ("chrome-extension://", "webkit-extension://"),
];

/// APIs WebKit gets wrong whose objects can't be patched, with the polyfill global that wraps each.
const GUARDED: [(&str, &str); 14] = [
    ("chrome.action.", "nxAction"),
    ("browser.action.", "nxAction"),
    ("chrome.permissions.", "nxPermissions"),
    ("browser.permissions.", "nxPermissions"),
    ("chrome.scripting.", "nxScripting"),
    ("browser.scripting.", "nxScripting"),
    ("chrome.storage.", "nxStorage"),
    ("browser.storage.", "nxStorage"),
    ("chrome.runtime.", "nxRuntime"),
    ("browser.runtime.", "nxRuntime"),
    ("chrome.tabs.", "nxTabs"),
    ("browser.tabs.", "nxTabs"),
    ("chrome.declarativeNetRequest.", "nxDeclarativeNetRequest"),
    ("browser.declarativeNetRequest.", "nxDeclarativeNetRequest"),
];

/// Points calls on the `GUARDED` APIs at the polyfill's wrappers, falling back to the real object where
/// the polyfill isn't loaded (content scripts). Leaves `window.chrome.permissions.` and the like
/// alone, where wrapping would break the expression.
fn guard_apis(js: &str) -> String {
    let mut out = String::with_capacity(js.len());
    let mut rest = js;
    while let Some((at, (pattern, wrapper))) = GUARDED.into_iter().filter_map(|guarded| Some((rest.find(guarded.0)?, guarded))).min() {
        out.push_str(&rest[..at]);
        let member = out.chars().next_back().is_some_and(|c| c == '.' || c == '_' || c == '$' || c.is_alphanumeric());
        if member {
            out.push_str(pattern);
        } else {
            out.push_str(&format!("(globalThis.{wrapper}||{}).", &pattern[..pattern.len() - 1]));
        }
        rest = &rest[at + pattern.len()..];
    }
    out.push_str(rest);
    out
}

/// Adds the polyfill as the first script of every extension page (popup, options, side panel,
/// background page) and inlines the `CONSTANTS` in its scripts.
fn patch_pages(dir: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        // An untrusted package can ship symlinks; following one would rewrite or walk files outside it.
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if entry.file_name() != "_metadata" {
                patch_pages(&path)?;
            }
            continue;
        }
        // The polyfill defines the wrappers, so its own calls go to WebKit's objects.
        if entry.file_name() == POLYFILL_FILE {
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "js") {
            let Ok(js) = std::fs::read_to_string(&path) else {
                continue;
            };
            let patched = guard_apis(&CONSTANTS.iter().fold(js.clone(), |js, (from, to)| js.replace(from, to)));
            if patched != js {
                std::fs::write(&path, patched)?;
            }
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "html") {
            continue;
        }
        let Ok(html) = std::fs::read_to_string(&path) else {
            continue;
        };
        if html.contains(POLYFILL_FILE) {
            continue;
        }
        let tag = format!("<script src=\"/{POLYFILL_FILE}\"></script>");
        let at = html.to_ascii_lowercase().find("<head").and_then(|start| html[start..].find('>').map(|end| start + end + 1)).unwrap_or(0);
        std::fs::write(&path, format!("{}{tag}{}", &html[..at], &html[at..]))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_module_worker_and_pages_once() {
        let dir = std::env::temp_dir().join(format!("nx-polyfill-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("manifest.json"), r#"{"background":{"service_worker":"sw.js","type":"module"},"permissions":["downloads"]}"#).unwrap();
        std::fs::write(dir.join("src/panel.html"), "<html><head><title>x</title></head></html>").unwrap();
        std::fs::write(dir.join("src/inject.js"), "run({world:chrome.scripting.ExecutionWorld.MAIN})").unwrap();
        std::fs::write(dir.join("src/senders.js"), "u.startsWith(`chrome-extension://${id}/`)").unwrap();
        std::fs::write(dir.join("src/perms.js"), "chrome.permissions.contains(p);window.chrome.permissions.remove(p);chrome.scripting.registerContentScripts(s);chrome.storage.local.setAccessLevel(a)").unwrap();
        std::fs::write(dir.join("src/extras.js"), "chrome.runtime.onSuspend.addListener(f);browser.tabs.group(g);chrome.declarativeNetRequest.HeaderOperation.SET;chrome.action.onClicked.addListener(c)").unwrap();
        patch_missing_apis(&dir).unwrap();
        patch_missing_apis(&dir).unwrap();
        let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["background"]["service_worker"], WORKER_FILE);
        assert_eq!(manifest["permissions"], serde_json::json!(["downloads", "nativeMessaging"]));
        assert_eq!(std::fs::read_to_string(dir.join(WORKER_FILE)).unwrap(), "import '/nx-polyfill.js';\nimport '/sw.js';\n");
        let html = std::fs::read_to_string(dir.join("src/panel.html")).unwrap();
        assert_eq!(html, "<html><head><script src=\"/nx-polyfill.js\"></script><title>x</title></head></html>");
        assert_eq!(std::fs::read_to_string(dir.join("src/inject.js")).unwrap(), "run({world:\"MAIN\"})");
        assert_eq!(std::fs::read_to_string(dir.join("src/senders.js")).unwrap(), "u.startsWith(`webkit-extension://${id}/`)");
        assert_eq!(
            std::fs::read_to_string(dir.join("src/perms.js")).unwrap(),
            "(globalThis.nxPermissions||chrome.permissions).contains(p);window.chrome.permissions.remove(p);(globalThis.nxScripting||chrome.scripting).registerContentScripts(s);(globalThis.nxStorage||chrome.storage).local.setAccessLevel(a)"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("src/extras.js")).unwrap(),
            "(globalThis.nxRuntime||chrome.runtime).onSuspend.addListener(f);(globalThis.nxTabs||browser.tabs).group(g);(globalThis.nxDeclarativeNetRequest||chrome.declarativeNetRequest).HeaderOperation.SET;(globalThis.nxAction||chrome.action).onClicked.addListener(c)"
        );
        assert_eq!(std::fs::read_to_string(dir.join(POLYFILL_FILE)).unwrap(), POLYFILL, "the polyfill itself is left alone");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn downloads_get_the_app_bridge_without_inventing_a_background() {
        let dir = std::env::temp_dir().join(format!("nx-polyfill-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), r#"{"name":"x","optional_permissions":["downloads"]}"#).unwrap();
        patch_missing_apis(&dir).unwrap();
        let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["permissions"], serde_json::json!(["nativeMessaging"]));
        assert!(manifest.get("background").is_none());
        std::fs::write(dir.join("manifest.json"), r#"{"background":{"page":"bg.html"},"permissions":["downloads"]}"#).unwrap();
        patch_missing_apis(&dir).unwrap();
        let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["background"], serde_json::json!({ "page": "bg.html" }), "a background page stays as it was");
        std::fs::write(dir.join("manifest.json"), r#"{"permissions":["history","tabs"]}"#).unwrap();
        patch_missing_apis(&dir).unwrap();
        let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["permissions"], serde_json::json!(["history", "tabs", "nativeMessaging"]), "history reads cross the bridge too");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unpacked_folders_run_from_a_patched_copy() {
        let root = std::env::temp_dir().join(format!("nx-polyfill-copy-{}", std::process::id()));
        let (src, dest) = (root.join("src"), root.join("copy"));
        std::fs::create_dir_all(src.join("assets")).unwrap();
        let manifest = r#"{"background":{"service_worker":"sw.js","type":"module"}}"#;
        std::fs::write(src.join("manifest.json"), manifest).unwrap();
        std::fs::write(src.join("assets/sw.js"), "chrome.storage.local.get(k)").unwrap();
        std::os::unix::fs::symlink(&root, src.join("up")).unwrap();
        std::fs::create_dir_all(dest.join("stale")).unwrap();
        patch_unpacked_copy(&src, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(src.join("manifest.json")).unwrap(), manifest, "the picked folder is untouched");
        assert_eq!(std::fs::read_to_string(src.join("assets/sw.js")).unwrap(), "chrome.storage.local.get(k)");
        assert_eq!(std::fs::read_to_string(dest.join("assets/sw.js")).unwrap(), "(globalThis.nxStorage||chrome.storage).local.get(k)");
        assert!(dest.join(WORKER_FILE).is_file() && dest.join(POLYFILL_FILE).is_file());
        assert!(!dest.join("stale").exists() && !dest.join("up").exists());
        // Unchanged: the copy is left as it is. Changed: copied again.
        std::fs::write(dest.join("marker"), "").unwrap();
        patch_unpacked_copy(&src, &dest).unwrap();
        assert!(dest.join("marker").exists(), "an unchanged folder isn't copied again");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(src.join("assets/new.js"), "").unwrap();
        patch_unpacked_copy(&src, &dest).unwrap();
        assert!(!dest.join("marker").exists() && dest.join("assets/new.js").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn symlinked_pages_outside_the_package_are_left_alone() {
        let root = std::env::temp_dir().join(format!("nx-polyfill-link-{}", std::process::id()));
        let (dir, outside) = (root.join("ext"), root.join("outside.html"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, "<head></head>").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("page.html")).unwrap();
        std::os::unix::fs::symlink(&root, dir.join("up")).unwrap();
        patch_pages(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "<head></head>");
        let _ = std::fs::remove_dir_all(root);
    }
}
