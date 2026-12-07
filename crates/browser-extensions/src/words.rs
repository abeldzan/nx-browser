/// What an extension permission lets it do, to follow "wants to".
pub fn permission_words(permission: &str) -> String {
    match permission {
        "tabs" => "see your open tabs",
        "history" => "read and change your browsing history",
        "bookmarks" => "read and change your bookmarks",
        "cookies" => "read and change cookies",
        "downloads" => "manage your downloads",
        "clipboardRead" => "read what you copy",
        "clipboardWrite" => "copy to your clipboard",
        "notifications" => "show notifications",
        "geolocation" => "know your location",
        "nativeMessaging" => "talk to apps on your Mac",
        "webNavigation" | "webRequest" => "see the pages you visit",
        "scripting" => "change the pages you visit",
        "activeTab" => "use the current tab when you click it",
        "contextMenus" | "menus" => "add items to right-click menus",
        "declarativeNetRequest" | "declarativeNetRequestWithHostAccess" | "declarativeNetRequestFeedback" => "block or change network requests",
        "storage" | "unlimitedStorage" => "store data",
        "alarms" => "run on a schedule",
        "sidePanel" => "show a side panel",
        other => return format!("use “{other}”"),
    }
    .to_string()
}

/// A match pattern as the sites it covers: "all websites", or its host.
pub fn pattern_words(pattern: &str) -> String {
    let host = pattern.split_once("://").map_or(pattern, |(_, rest)| rest.split('/').next().unwrap_or_default());
    match host {
        _ if pattern == "<all_urls>" => "all websites".into(),
        "*" | "" => "all websites".into(),
        host => host.trim_start_matches("*.").to_string(),
    }
}

/// "a", "a and b", "a, b and c"; repeats dropped.
pub fn join_words(words: impl Iterator<Item = String>) -> String {
    let mut seen = std::collections::HashSet::new();
    let words = words.filter(|word| seen.insert(word.clone())).collect::<Vec<_>>();
    match words.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// What installing an extension with these manifest `permissions` allows, and which of them won't work here.
pub fn install_summary(permissions: &[String]) -> String {
    let site = |p: &String| p == "<all_urls>" || p.contains("://");
    // Harmless on their own; listing them would bury the ones that matter.
    let quiet = ["storage", "unlimitedStorage", "alarms", "identity", "debugger", "tabGroups"];
    let apis = join_words(permissions.iter().filter(|p| !site(p) && !quiet.contains(&p.as_str())).map(|p| permission_words(p)));
    let mut sites = permissions.iter().filter(|p| site(p)).map(|p| pattern_words(p)).collect::<Vec<_>>();
    if sites.iter().any(|site| site == "all websites") {
        sites = vec!["all websites".into()];
    }
    sites.sort();
    let sites = join_words(sites.into_iter());
    let can = match (apis.is_empty(), sites.is_empty()) {
        (true, true) => "It doesn't ask for any special access.".to_string(),
        (false, true) => format!("It will be able to {apis}."),
        (true, false) => format!("It will be able to read and change data on {sites}."),
        (false, false) => format!("It will be able to {apis}, and read and change data on {sites}."),
    };
    let broken = join_words(
        [("identity", "sign-in through your browser account"), ("debugger", "debugging pages"), ("tabGroups", "tab groups")]
            .into_iter()
            .filter(|(permission, _)| permissions.iter().any(|p| p == permission))
            .map(|(_, what)| what.to_string()),
    );
    if broken.is_empty() { can } else { format!("{can} Its {broken} won't work in NxBrowser.") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_requests_read_as_sentences() {
        assert_eq!(pattern_words("<all_urls>"), "all websites");
        assert_eq!(pattern_words("*://*/*"), "all websites");
        assert_eq!(pattern_words("https://*.example.com/*"), "example.com");
        assert_eq!(join_words(["a", "b", "c"].map(String::from).into_iter()), "a, b and c");
        assert_eq!(join_words(["a", "a"].map(String::from).into_iter()), "a");
        assert_eq!(permission_words("tabs"), "see your open tabs");
        assert_eq!(permission_words("foo"), "use “foo”");
        let list = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
        assert_eq!(install_summary(&list(&["storage"])), "It doesn't ask for any special access.");
        assert_eq!(
            install_summary(&list(&["tabs", "https://*.b.com/*", "<all_urls>", "identity"])),
            "It will be able to see your open tabs, and read and change data on all websites. Its sign-in through your browser account won't work in NxBrowser."
        );
        assert_eq!(install_summary(&list(&["https://b.com/*", "https://a.com/*"])), "It will be able to read and change data on a.com and b.com.");
    }
}

