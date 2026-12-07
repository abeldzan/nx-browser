use crate::lifecycle::{suspend_candidates, LiveTab, TabState};
use crate::passwords::{self, CsvLogin, Login, VaultKey};
use crate::{now_secs, Settings};
use anyhow::Context;
use browser_storage::Storage;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub storage_path: PathBuf,
    pub data_store_id: String,
    pub created_at: i64,
    /// Emoji or `.svg` asset path shown in place of the initial letter; empty means the letter.
    pub icon: String,
    /// `#rrggbb`; empty means the theme accent.
    pub color: String,
}

/// Data store ids with this prefix are in-memory WebKit stores: nothing reaches disk and the profile is purged at launch.
pub const PRIVATE_STORE_PREFIX: &str = "private-";

impl Profile {
    pub fn is_private(&self) -> bool {
        self.data_store_id.starts_with(PRIVATE_STORE_PREFIX)
    }
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub profile_id: String,
    pub name: String,
    pub active: bool,
    /// Windows float where they are put instead of tiling the stage.
    pub free: bool,
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: String,
    pub session_id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
    pub position: i32,
    pub state: TabState,
    /// Window frame/snap/z-order saved by the UI as JSON; empty means default placement.
    pub layout: String,
    /// Profile a window moved in from another profile keeps (its site data and history); empty means the space's.
    pub profile_id: String,
}

#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub id: i64,
    pub profile_id: String,
    pub url: String,
    pub title: String,
    pub visited_at: i64,
}

#[derive(Clone, Debug)]
pub struct Bookmark {
    pub id: String,
    pub profile_id: String,
    pub url: String,
    pub title: String,
    pub created_at: i64,
    /// Shown as a tile on the new-tab page.
    pub pinned: bool,
}

struct ClosedTab {
    session: String,
    url: String,
    title: String,
    layout: String,
    /// When it closed, in seconds.
    at: i64,
}

#[derive(Clone, Debug)]
pub struct DownloadRecord {
    pub id: String,
    pub profile_id: String,
    pub url: String,
    pub path: String,
    pub status: String,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct ExtensionRecord {
    /// Chrome-style 32-letter id; also WebKit's unique identifier and `webkit-extension://` host.
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// `store` (unpacked into app support), `unpacked` (a folder the user picked) or `bundled`.
    pub source: String,
    pub enabled: bool,
    pub pinned: bool,
}

#[derive(Clone, Debug)]
pub enum Effect {
    EnsureTab {
        tab_id: String,
        data_store_id: String,
        url: String,
    },
    CloseTab {
        tab_id: String,
    },
    SuspendTab {
        tab_id: String,
    },
    ShowTab {
        tab_id: Option<String>,
    },
    Navigate {
        tab_id: String,
        url: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProfileBundle {
    pub profile: BundleProfile,
    pub tabs: Vec<BundleTab>,
    pub bookmarks: Vec<BundleBookmark>,
    pub history: Vec<BundleHistory>,
    pub permissions: Vec<BundlePermission>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundleProfile {
    pub name: String,
    pub data_store_id: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub color: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundleTab {
    pub url: String,
    pub title: String,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundleBookmark {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundleHistory {
    pub url: String,
    pub title: String,
    pub visited_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundlePermission {
    pub origin: String,
    pub permission: String,
    pub decision: String,
}

pub struct Model {
    storage: Storage,
    pub profiles: Vec<Profile>,
    pub sessions: Vec<Session>,
    pub tabs: Vec<Tab>,
    pub extensions: Vec<ExtensionRecord>,
    pub active_profile_id: String,
    pub active_session_id: String,
    pub settings: Settings,
    background_since: Vec<(String, i64)>,
    effects: Vec<Effect>,
    /// Recently closed tabs, newest last.
    // shortcut: in-memory only, lost on quit; persist to SQLite if users want it across restarts.
    closed: Vec<ClosedTab>,
    /// Extension lists of inactive profiles, so flipping profiles (a detached window's every lock) skips SQLite.
    ext_cache: HashMap<String, Vec<ExtensionRecord>>,
    /// Last history and suggestion answers; render asks the same LIKE scan every frame while a list is open.
    history_memo: Memo<Vec<HistoryEntry>>,
    suggest_memo: Memo<Vec<(String, String)>>,
    bookmarks_memo: Memo<Vec<Bookmark>>,
    logins_memo: Memo<Vec<Login>>,
    /// Decrypts the `passwords` table; loaded from the platform keychain on first use.
    vault_key: Option<VaultKey>,
}

/// (storage generation, profile, query, limit): any write or a different question misses.
/// Visits older than this are dropped at startup.
const HISTORY_DAYS: i64 = 90;

type MemoKey = (u64, String, String, usize);
type Memo<T> = RefCell<Option<(MemoKey, T)>>;

fn memo<T: Clone>(slot: &Memo<T>, key: MemoKey, load: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    memo_with(slot, key, load, T::clone)
}

/// `memo` that answers from the cached value by reference, for per-frame questions that need no copy of it.
fn memo_with<T, R>(slot: &Memo<T>, key: MemoKey, load: impl FnOnce() -> anyhow::Result<T>, read: impl FnOnce(&T) -> R) -> anyhow::Result<R> {
    if let Some((cached, value)) = &*slot.borrow() {
        if *cached == key {
            return Ok(read(value));
        }
    }
    let value = load()?;
    let answer = read(&value);
    *slot.borrow_mut() = Some((key, value));
    Ok(answer)
}

impl Model {
    pub fn open(storage: Storage) -> anyhow::Result<Self> {
        let mut model = Self {
            storage,
            profiles: Vec::new(),
            sessions: Vec::new(),
            tabs: Vec::new(),
            extensions: Vec::new(),
            active_profile_id: String::new(),
            active_session_id: String::new(),
            settings: Settings::default(),
            background_since: Vec::new(),
            effects: Vec::new(),
            closed: Vec::new(),
            ext_cache: HashMap::new(),
            history_memo: RefCell::new(None),
            suggest_memo: RefCell::new(None),
            bookmarks_memo: RefCell::new(None),
            logins_memo: RefCell::new(None),
            vault_key: None,
        };
        model.reload()?;
        // Downloads still running when the last run ended were cut off; they'd otherwise sit at "Interrupted" forever.
        model.storage.execute("UPDATE downloads SET status = 'error: Stopped when NxBrowser quit' WHERE status = 'running'", params![])?;
        // A private profile left by the last run (quit or crash) has nothing worth keeping.
        let leftover: Vec<String> = model.profiles.iter().filter(|p| p.is_private()).map(|p| p.id.clone()).collect();
        for id in &leftover {
            model.purge_profile_rows(id)?;
        }
        if !leftover.is_empty() {
            model.active_profile_id.clear();
            model.active_session_id.clear();
            model.reload()?;
        }
        if model.profiles.is_empty() {
            model.create_profile("Personal")?;
        }
        if let Some(value) = model.storage.setting("prefs")? {
            model.settings = serde_json::from_str(&value).unwrap_or_else(|error| {
                // Defaults get written back over these on the next save; keep the user's copy to recover from.
                eprintln!("settings unreadable ({error}); defaults in use, original kept as prefs.bak");
                let _ = model.storage.set_setting("prefs.bak", &value);
                Settings::default()
            });
        }
        // Bounds the LIKE scans behind suggestions and history search.
        model.storage.execute(
            "DELETE FROM history WHERE visited_at < ?1",
            params![now_secs() - HISTORY_DAYS * 24 * 60 * 60],
        )?;
        Ok(model)
    }

    pub fn update_settings(&mut self, f: impl FnOnce(&mut Settings)) -> anyhow::Result<()> {
        f(&mut self.settings);
        self.storage.set_setting("prefs", &serde_json::to_string(&self.settings)?)
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    pub fn request_show_active(&mut self) {
        self.queue_show_active();
    }

    pub fn active_profile(&self) -> Option<&Profile> {
        self.profiles.iter().find(|profile| profile.id == self.active_profile_id)
    }

    /// The profile whose site data a tab uses: its own if it was moved in from another profile, else its space's.
    pub fn tab_profile(&self, tab_id: &str) -> Option<&Profile> {
        let tab = self.tabs.iter().find(|tab| tab.id == tab_id)?;
        let id = match tab.profile_id.as_str() {
            "" => &self.sessions.iter().find(|session| session.id == tab.session_id)?.profile_id,
            id => id,
        };
        self.profiles.iter().find(|profile| profile.id == *id)
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.active && tab.session_id == self.active_session_id)
    }

    pub fn session_tabs(&self) -> Vec<&Tab> {
        let mut tabs: Vec<&Tab> = self
            .tabs
            .iter()
            .filter(|tab| tab.session_id == self.active_session_id)
            .collect();
        tabs.sort_by_key(|tab| tab.position);
        tabs
    }

    pub fn profile_sessions(&self) -> Vec<&Session> {
        self.sessions
            .iter()
            .filter(|session| session.profile_id == self.active_profile_id)
            .collect()
    }

    pub fn create_profile(&mut self, name: &str) -> anyhow::Result<String> {
        self.insert_new_profile(name, Uuid::new_v4().to_string(), "")
    }

    /// A profile whose cookies and site data live only in memory and that keeps no history.
    pub fn create_private_profile(&mut self) -> anyhow::Result<String> {
        self.insert_new_profile("Private", format!("{PRIVATE_STORE_PREFIX}{}", Uuid::new_v4()), "🕶️")
    }

    fn insert_new_profile(&mut self, name: &str, data_store_id: String, icon: &str) -> anyhow::Result<String> {
        let id = Uuid::new_v4().to_string();
        let storage_path = crate::app_support_dir().join("profiles").join(&id);
        std::fs::create_dir_all(&storage_path)?;
        let profile = Profile {
            id: id.clone(),
            name: name.to_string(),
            storage_path,
            data_store_id,
            created_at: now_secs(),
            icon: icon.to_string(),
            color: String::new(),
        };
        // All or nothing: a profile row without its session can never be switched to.
        let tx = self.storage.conn().unchecked_transaction()?;
        self.insert_profile(&profile)?;
        let session_id = self.insert_session(&profile.id, "Session 1")?;
        self.insert_tab(&session_id, "nxbrowser://home", "New Tab", true, 0, TabState::Suspended)?;
        tx.commit()?;
        self.active_profile_id = profile.id;
        self.active_session_id = session_id;
        self.save_active()?;
        self.reload()?;
        self.queue_show_active();
        Ok(id)
    }

    pub fn rename_profile(&mut self, id: &str, name: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE profiles SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        self.reload()?;
        Ok(())
    }

    pub fn set_profile_appearance(&mut self, id: &str, icon: &str, color: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE profiles SET icon = ?1, color = ?2 WHERE id = ?3",
            params![icon, color, id],
        )?;
        self.reload()?;
        Ok(())
    }

    /// Moves a profile to `index` in the rail order.
    pub fn move_profile(&mut self, id: &str, index: usize) -> anyhow::Result<()> {
        let mut ids: Vec<String> = self.profiles.iter().map(|profile| profile.id.clone()).collect();
        let Some(from) = ids.iter().position(|existing| existing == id) else {
            return Ok(());
        };
        let moved = ids.remove(from);
        ids.insert(index.min(ids.len()), moved);
        let tx = self.storage.conn().unchecked_transaction()?;
        for (position, id) in ids.iter().enumerate() {
            self.storage.execute("UPDATE profiles SET position = ?1 WHERE id = ?2", params![position as i64, id])?;
        }
        tx.commit()?;
        self.reload()?;
        Ok(())
    }

    /// Moves a space to `index` among the active profile's spaces.
    pub fn move_session(&mut self, id: &str, index: usize) -> anyhow::Result<()> {
        let mut ids: Vec<String> = self.profile_sessions().iter().map(|session| session.id.clone()).collect();
        let Some(from) = ids.iter().position(|existing| existing == id) else {
            return Ok(());
        };
        let moved = ids.remove(from);
        ids.insert(index.min(ids.len()), moved);
        let tx = self.storage.conn().unchecked_transaction()?;
        for (position, id) in ids.iter().enumerate() {
            self.storage.execute("UPDATE sessions SET position = ?1 WHERE id = ?2", params![position as i64, id])?;
        }
        tx.commit()?;
        self.reload()?;
        Ok(())
    }

    /// Moves a tab to `index` in its space's tab order.
    pub fn move_tab(&mut self, id: &str, index: usize) -> anyhow::Result<()> {
        let mut ids: Vec<String> = self.session_tabs().iter().map(|tab| tab.id.clone()).collect();
        let Some(from) = ids.iter().position(|existing| existing == id) else {
            return Ok(());
        };
        let moved = ids.remove(from);
        ids.insert(index.min(ids.len()), moved);
        let tx = self.storage.conn().unchecked_transaction()?;
        for (position, id) in ids.iter().enumerate() {
            self.storage.execute("UPDATE tabs SET position = ?1 WHERE id = ?2", params![position as i32, id])?;
        }
        tx.commit()?;
        self.reload()?;
        Ok(())
    }

    /// Clears the active profile's history and/or download list.
    /// Removes every visit to `url` from the active profile's history.
    pub fn delete_history_url(&self, url: &str) -> anyhow::Result<()> {
        self.storage.execute("DELETE FROM history WHERE profile_id = ?1 AND url = ?2", params![self.active_profile_id, url])?;
        Ok(())
    }

    /// Removes every visit to a page on `host` (with or without `www.`) from the active profile's history.
    pub fn delete_history_site(&self, host: &str) -> anyhow::Result<()> {
        let host = host.trim_start_matches("www.");
        // `substr` rather than LIKE: a host's `_` would match any character.
        self.storage.execute(
            "DELETE FROM history WHERE profile_id = ?1 AND EXISTS (
                SELECT 1 FROM (SELECT substr(url, instr(url, '://') + 3) AS rest) WHERE
                rest = ?2 OR rest = 'www.' || ?2 OR substr(rest, 1, length(?2) + 1) IN (?2 || '/', ?2 || '?', ?2 || '#')
                OR substr(rest, 1, length(?2) + 5) IN ('www.' || ?2 || '/', 'www.' || ?2 || '?', 'www.' || ?2 || '#'))",
            params![self.active_profile_id, host],
        )?;
        Ok(())
    }

    pub fn clear_data(&self, history: bool, downloads: bool) -> anyhow::Result<()> {
        if history {
            self.storage.execute("DELETE FROM history WHERE profile_id = ?1", params![self.active_profile_id])?;
        }
        if downloads {
            self.storage.execute("DELETE FROM downloads WHERE profile_id = ?1", params![self.active_profile_id])?;
        }
        Ok(())
    }

    pub fn delete_profile(&mut self, id: &str) -> anyhow::Result<Option<String>> {
        if self.profiles.len() <= 1 {
            return Ok(None);
        }
        let data_store_id = self
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| profile.data_store_id.clone());
        let tab_ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| self.tab_profile(&tab.id).is_some_and(|profile| profile.id == id))
            .map(|tab| tab.id.clone())
            .collect();
        for tab_id in tab_ids {
            self.effects.push(Effect::CloseTab { tab_id });
        }
        self.purge_profile_rows(id)?;
        self.reload()?;
        // Older imports could share a store between profiles; the survivor still needs its site data.
        let data_store_id = data_store_id.filter(|store| !self.profiles.iter().any(|profile| &profile.data_store_id == store));
        if self.active_profile_id == id {
            self.active_profile_id = self.profiles[0].id.clone();
            self.extensions = query_extensions(&self.storage, &self.active_profile_id)?;
            self.active_session_id = self
                .sessions
                .iter()
                .find(|session| session.profile_id == self.active_profile_id)
                .map(|session| session.id.clone())
                .unwrap_or_default();
            self.save_active()?;
            self.queue_show_active();
        }
        Ok(data_store_id)
    }

    pub fn set_tab_layout(&mut self, id: &str, layout: &str) -> anyhow::Result<()> {
        self.storage.execute("UPDATE tabs SET layout = ?1 WHERE id = ?2", params![layout, id])?;
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.layout = layout.to_string();
        }
        Ok(())
    }

    /// Rewrites a tab's URL without a navigation or history entry (a terminal tab saving its folder).
    pub fn set_tab_url(&mut self, id: &str, url: &str) -> anyhow::Result<()> {
        self.storage.execute("UPDATE tabs SET url = ?1 WHERE id = ?2", params![url, id])?;
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.url = url.to_string();
        }
        Ok(())
    }

    pub fn switch_profile(&mut self, id: &str) -> anyhow::Result<()> {
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return Ok(());
        };
        let profile_id = profile.id.clone();
        self.mark_active_background();
        self.active_profile_id = profile_id;
        self.active_session_id = self
            .sessions
            .iter()
            .find(|session| session.profile_id == id && session.active)
            .or_else(|| self.sessions.iter().find(|session| session.profile_id == id))
            .map(|session| session.id.clone())
            .context("profile has no session")?;
        self.storage.execute(
            "UPDATE sessions SET active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE profile_id = ?2",
            params![self.active_session_id, id],
        )?;
        self.focus_session_tab()?;
        self.save_active()?;
        self.reload()?;
        self.queue_show_active();
        Ok(())
    }

    fn purge_profile_rows(&self, id: &str) -> anyhow::Result<()> {
        let tx = self.storage.conn().unchecked_transaction()?;
        self.storage.execute("DELETE FROM tabs WHERE session_id IN (SELECT id FROM sessions WHERE profile_id = ?1)", params![id])?;
        self.storage.execute("DELETE FROM tabs WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM sessions WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM profiles WHERE id = ?1", params![id])?;
        self.storage.execute("DELETE FROM bookmarks WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM history WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM permissions WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM passwords WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM password_never WHERE profile_id = ?1", params![id])?;
        self.storage.execute("DELETE FROM profile_extensions WHERE profile_id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn create_session(&mut self) -> anyhow::Result<()> {
        let taken = self.profile_sessions().into_iter().map(|session| session.name.clone()).collect::<Vec<_>>();
        let name = (1..).map(|n| format!("Space {n}")).find(|name| !taken.contains(name)).unwrap_or_default();
        let session_id = self.insert_session(&self.active_profile_id.clone(), &name)?;
        self.insert_tab(&session_id, "nxbrowser://home", "New Tab", true, 0, TabState::Suspended)?;
        // switch_session only knows sessions already loaded.
        self.reload()?;
        self.switch_session(&session_id)?;
        Ok(())
    }

    pub fn rename_session(&mut self, session_id: &str, name: &str) -> anyhow::Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(());
        }
        self.storage.execute("UPDATE sessions SET name = ?1 WHERE id = ?2", params![name, session_id])?;
        self.reload()?;
        Ok(())
    }

    pub fn set_session_free(&mut self, session_id: &str, free: bool) -> anyhow::Result<()> {
        self.storage.execute("UPDATE sessions SET free = ?1 WHERE id = ?2", params![free as i32, session_id])?;
        self.reload()?;
        Ok(())
    }

    pub fn switch_session(&mut self, session_id: &str) -> anyhow::Result<()> {
        if !self.sessions.iter().any(|session| session.id == session_id) {
            return Ok(());
        }
        self.mark_active_background();
        self.active_session_id = session_id.to_string();
        self.storage.execute(
            "UPDATE sessions SET active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE profile_id = ?2",
            params![session_id, self.active_profile_id],
        )?;
        self.focus_session_tab()?;
        self.save_active()?;
        self.reload()?;
        self.queue_show_active();
        Ok(())
    }

    /// Closes a space and its tabs; the profile always keeps at least one.
    pub fn delete_session(&mut self, session_id: &str) -> anyhow::Result<()> {
        let siblings = self.profile_sessions().into_iter().map(|session| session.id.clone()).collect::<Vec<_>>();
        if siblings.len() <= 1 || !siblings.iter().any(|id| id == session_id) {
            return Ok(());
        }
        let tx = self.storage.conn().unchecked_transaction()?;
        self.storage.execute("DELETE FROM tabs WHERE session_id = ?1", params![session_id])?;
        self.storage.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
        tx.commit()?;
        // Only once the rows are gone: closed on screen but kept in the database, the tabs would come back at launch.
        for tab in self.tabs.iter().filter(|tab| tab.session_id == session_id) {
            self.effects.push(Effect::CloseTab { tab_id: tab.id.clone() });
        }
        if self.active_session_id == session_id {
            let index = siblings.iter().position(|id| id == session_id).unwrap_or(0);
            let next = siblings.iter().filter(|id| *id != session_id).nth(index.saturating_sub(1)).cloned().unwrap_or_default();
            self.reload()?;
            return self.switch_session(&next);
        }
        self.reload()
    }

    /// Points the model at another window's space without saving it as the launch context.
    pub fn set_active(&mut self, session_id: &str) -> anyhow::Result<()> {
        let Some(profile_id) = self.sessions.iter().find(|session| session.id == session_id).map(|session| session.profile_id.clone()) else {
            return Ok(());
        };
        self.active_session_id = session_id.to_string();
        if profile_id != self.active_profile_id {
            let extensions = match self.ext_cache.remove(&profile_id) {
                Some(extensions) => extensions,
                None => query_extensions(&self.storage, &profile_id)?,
            };
            let old = std::mem::replace(&mut self.active_profile_id, profile_id);
            self.ext_cache.insert(old, std::mem::replace(&mut self.extensions, extensions));
        }
        Ok(())
    }

    /// A new space in the active profile holding no tabs, for tabs about to be moved in; stays in the background.
    pub fn create_empty_session(&mut self) -> anyhow::Result<String> {
        let taken = self.profile_sessions().into_iter().map(|session| session.name.clone()).collect::<Vec<_>>();
        let name = (1..).map(|n| format!("Space {n}")).find(|name| !taken.contains(name)).unwrap_or_default();
        let id = Uuid::new_v4().to_string();
        self.storage.execute(
            "INSERT INTO sessions (id, profile_id, name, active) VALUES (?1, ?2, ?3, 0)",
            params![id, self.active_profile_id, name],
        )?;
        self.reload()?;
        Ok(id)
    }

    /// Moves tabs of the active space into another space, of this or another profile; an emptied space keeps a home tab.
    /// Tabs taken to another profile keep their own, and lose that mark when they come back home.
    pub fn move_tabs_to_session(&mut self, ids: &[String], session_id: &str) -> anyhow::Result<()> {
        let from = self.active_session_id.clone();
        let Some(to_profile) = self.sessions.iter().find(|session| session.id == session_id).map(|session| session.profile_id.clone()) else {
            return Ok(());
        };
        if session_id == from {
            return Ok(());
        }
        let base = self.tabs.iter().filter(|tab| tab.session_id == session_id).map(|tab| tab.position + 1).max().unwrap_or(0);
        let tx = self.storage.conn().unchecked_transaction()?;
        for (index, id) in ids.iter().enumerate() {
            self.storage.execute(
                "UPDATE tabs SET session_id = ?1, active = 0, position = ?2,
                 profile_id = CASE WHEN COALESCE(NULLIF(profile_id, ''), ?5) = ?6 THEN '' ELSE COALESCE(NULLIF(profile_id, ''), ?5) END
                 WHERE id = ?3 AND session_id = ?4",
                params![session_id, base + index as i32, id, from, self.active_profile_id, to_profile],
            )?;
        }
        tx.commit()?;
        self.reload()?;
        if !self.tabs.iter().any(|tab| tab.session_id == from) {
            self.insert_tab(&from, "nxbrowser://home", "New Tab", true, 0, TabState::Suspended)?;
            self.reload()?;
        }
        Ok(())
    }

    pub fn create_tab(&mut self, url: &str) -> anyhow::Result<String> {
        self.create_tab_beside(url, "")
    }

    /// A new tab that shares the profile of tab `beside`, for one opened in that tab's window.
    pub fn create_tab_beside(&mut self, url: &str, beside: &str) -> anyhow::Result<String> {
        let guest = self.tabs.iter().find(|tab| tab.id == beside).map(|tab| tab.profile_id.clone()).unwrap_or_default();
        let session_id = self.active_session_id.clone();
        // Closed and moved tabs leave gaps in positions, so the count could land mid-list.
        let position = self.session_tabs().last().map_or(0, |tab| tab.position + 1);
        self.mark_active_background();
        let id = self.insert_tab(&session_id, url, "New Tab", true, position, TabState::Active)?;
        if !guest.is_empty() {
            self.storage.execute("UPDATE tabs SET profile_id = ?1 WHERE id = ?2", params![guest, id])?;
        }
        self.reload()?;
        self.queue_show_active();
        Ok(id)
    }

    pub fn close_tab(&mut self, tab_id: &str) -> anyhow::Result<()> {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id).cloned() else {
            return Ok(());
        };
        if tab.session_id != self.active_session_id {
            return Ok(());
        }
        let remaining = self.session_tabs().len();
        if tab.url != "nxbrowser://home" && !tab.url.is_empty() {
            self.closed.push(ClosedTab { session: tab.session_id.clone(), url: tab.url.clone(), title: tab.title.clone(), layout: tab.layout.clone(), at: now_secs() });
            if self.closed.len() > 20 {
                self.closed.remove(0);
            }
        }
        self.storage.execute("DELETE FROM tabs WHERE id = ?1", params![tab_id])?;
        self.effects.push(Effect::CloseTab {
            tab_id: tab_id.to_string(),
        });
        if remaining <= 1 {
            self.insert_tab(&self.active_session_id.clone(), "nxbrowser://home", "New Tab", true, 0, TabState::Active)?;
        } else if tab.active {
            self.reload()?;
            if let Some(next) = self.session_tabs().first().map(|tab| tab.id.clone()) {
                self.activate_tab(&next)?;
                return Ok(());
            }
        }
        self.reload()?;
        self.queue_show_active();
        Ok(())
    }

    /// Reopens this session's most recently closed tab, returning its new id.
    pub fn reopen_closed(&mut self) -> anyhow::Result<Option<String>> {
        self.reopen_closed_url(None)
    }

    /// This session's recently closed tab URLs, newest first.
    pub fn closed_urls(&self) -> Vec<String> {
        self.closed.iter().rev().filter(|closed| closed.session == self.active_session_id).map(|closed| closed.url.clone()).collect()
    }

    /// Like `reopen_closed`, limited to the newest closed tab with `url` when given.
    pub fn reopen_closed_url(&mut self, url: Option<&str>) -> anyhow::Result<Option<String>> {
        let Some(index) = self.closed.iter().rposition(|closed| closed.session == self.active_session_id && url.is_none_or(|url| url == closed.url)) else {
            return Ok(None);
        };
        let ClosedTab { url, layout, .. } = self.closed.remove(index);
        let id = self.create_tab(&url)?;
        self.set_tab_layout(&id, &layout)?;
        Ok(Some(id))
    }

    pub fn activate_tab(&mut self, tab_id: &str) -> anyhow::Result<()> {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) else {
            return Ok(());
        };
        if tab.session_id != self.active_session_id {
            return Ok(());
        }
        self.mark_active_background();
        self.storage.execute(
            "UPDATE tabs SET active = CASE WHEN id = ?1 THEN 1 ELSE 0 END, state = CASE WHEN id = ?1 THEN 'active' ELSE state END WHERE session_id = ?2",
            params![tab_id, self.active_session_id],
        )?;
        self.storage.execute(
            "UPDATE tabs SET state = 'active' WHERE id = ?1",
            params![tab_id],
        )?;
        self.background_since.retain(|(id, _)| id != tab_id);
        self.reload()?;
        self.queue_show_active();
        Ok(())
    }

    pub fn navigate_active(&mut self, url: &str) -> anyhow::Result<()> {
        let Some(tab_id) = self.active_tab().map(|tab| tab.id.clone()) else {
            return Ok(());
        };
        self.storage.execute(
            "UPDATE tabs SET url = ?1, state = 'active' WHERE id = ?2",
            params![url, tab_id],
        )?;
        self.reload()?;
        self.effects.push(Effect::Navigate {
            tab_id,
            url: url.to_string(),
        });
        Ok(())
    }

    pub fn note_navigation(&mut self, tab_id: &str, url: &str, title: &str) -> anyhow::Result<()> {
        // WebKit reports a nil URL while a page is torn down (e.g. at quit) or after some failed loads;
        // saving that would restore the tab blank.
        if url.is_empty() {
            return Ok(());
        }
        // Title updates and in-page URL events re-report the current URL; they refresh the entry instead of adding one.
        let same_url = self.tabs.iter().any(|tab| tab.id == tab_id && tab.url == url);
        // Pages re-report an unchanged title too (timers, unread counts); skip the writes, which also drop every memo.
        if same_url && self.tabs.iter().any(|tab| tab.id == tab_id && tab.title == title) {
            return Ok(());
        }
        self.storage.execute(
            "UPDATE tabs SET url = ?1, title = ?2 WHERE id = ?3",
            params![url, title, tab_id],
        )?;
        if let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) {
            if let Some(profile_id) = self.tab_profile(&tab.id).map(|profile| profile.id.clone()) {
                if same_url {
                    self.storage.execute(
                        "UPDATE history SET title = ?1 WHERE id = (SELECT MAX(id) FROM history WHERE profile_id = ?2 AND url = ?3)",
                        params![title, profile_id, url],
                    )?;
                } else if self.settings.save_history
                    && !self.profiles.iter().any(|p| p.id == profile_id && p.is_private())
                    && (url.starts_with("http://") || url.starts_with("https://")) {
                    self.storage.execute(
                        "INSERT INTO history (profile_id, url, title, visited_at) VALUES (?1, ?2, ?3, ?4)",
                        params![profile_id, url, title, now_secs()],
                    )?;
                }
            }
        }
        self.set_tab_text(tab_id, Some(url), title);
        Ok(())
    }

    /// Mirrors a tabs-row url/title write into memory; a full `reload` per title tick is wasted work.
    fn set_tab_text(&mut self, tab_id: &str, url: Option<&str>, title: &str) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            if let Some(url) = url {
                tab.url = url.to_string();
            }
            tab.title = title.to_string();
        }
    }

    pub fn set_loading_title(&mut self, tab_id: &str, title: &str) -> anyhow::Result<()> {
        if !title.is_empty() {
            self.storage.execute("UPDATE tabs SET title = ?1 WHERE id = ?2", params![title, tab_id])?;
            self.set_tab_text(tab_id, None, title);
        }
        Ok(())
    }

    pub fn tabs_due_for_suspension(&mut self) -> Vec<String> {
        let now = now_secs();
        let live = self
            .tabs
            .iter()
            .filter(|tab| tab.session_id == self.active_session_id)
            .map(|tab| LiveTab {
                id: tab.id.clone(),
                state: tab.state,
                background_since: self
                    .background_since
                    .iter()
                    .find(|(id, _)| id == &tab.id)
                    .map(|(_, since)| *since),
            })
            .collect::<Vec<_>>();
        suspend_candidates(&live, now, self.settings.suspend_after_secs, self.settings.max_live_tabs)
    }

    /// Restarts a background tab's suspension timer, for tabs still showing on screen.
    pub fn keep_alive(&mut self, tab_id: &str) {
        let now = now_secs();
        for (id, since) in &mut self.background_since {
            if id == tab_id {
                *since = now;
            }
        }
    }

    /// A suspended tab whose page was loaded again (it came on screen): back under the live-tab cap.
    pub fn mark_live(&mut self, tab_id: &str) -> anyhow::Result<()> {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id && tab.state == TabState::Suspended) else {
            return Ok(());
        };
        self.storage.execute("UPDATE tabs SET state = 'background' WHERE id = ?1", params![tab_id])?;
        tab.state = TabState::Background;
        self.background_since.push((tab_id.to_string(), now_secs()));
        Ok(())
    }

    pub fn mark_suspended(&mut self, tab_id: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE tabs SET state = 'suspended' WHERE id = ?1 AND active = 0",
            params![tab_id],
        )?;
        self.background_since.retain(|(id, _)| id != tab_id);
        self.effects.push(Effect::SuspendTab {
            tab_id: tab_id.to_string(),
        });
        self.reload()?;
        Ok(())
    }

    pub fn toggle_bookmark(&mut self) -> anyhow::Result<bool> {
        let Some(tab) = self.active_tab().cloned() else {
            return Ok(false);
        };
        let profile_id = self.active_profile_id.clone();
        let existing: Option<String> = self
            .storage
            .conn()
            .query_row(
                "SELECT id FROM bookmarks WHERE profile_id = ?1 AND url = ?2",
                params![profile_id, tab.url],
                |row| row.get(0),
            )
            .ok();
        if let Some(id) = existing {
            self.storage.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
            return Ok(false);
        }
        self.storage.execute(
            "INSERT INTO bookmarks (id, profile_id, url, title, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![Uuid::new_v4().to_string(), profile_id, tab.url, tab.title, now_secs()],
        )?;
        Ok(true)
    }

    /// Newest first. Memoized: the new-tab page asks every frame.
    pub fn bookmarks(&self) -> anyhow::Result<Vec<Bookmark>> {
        memo(&self.bookmarks_memo, self.memo_key("", 0), || self.load_bookmarks())
    }

    /// Whether `url` is bookmarked; the star button asks every frame, so this reads the memo without copying it.
    pub fn is_bookmarked(&self, url: &str) -> anyhow::Result<bool> {
        memo_with(&self.bookmarks_memo, self.memo_key("", 0), || self.load_bookmarks(), |bookmarks| bookmarks.iter().any(|b| b.url == url))
    }

    fn load_bookmarks(&self) -> anyhow::Result<Vec<Bookmark>> {
        let mut stmt = self.storage.conn().prepare_cached(
            "SELECT id, profile_id, url, title, created_at, pinned FROM bookmarks WHERE profile_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![self.active_profile_id], |row| {
            Ok(Bookmark {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                url: row.get(2)?,
                title: row.get(3)?,
                created_at: row.get(4)?,
                pinned: row.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Edits bookmark `id`, or the one already saved for `url`, or adds a new one.
    pub fn save_bookmark(&mut self, id: Option<&str>, url: &str, title: &str, pinned: bool) -> anyhow::Result<()> {
        let existing = id.map(str::to_string).or_else(|| self.bookmarks().ok()?.into_iter().find(|b| b.url == url).map(|b| b.id));
        match existing {
            Some(id) => self.storage.execute(
                "UPDATE bookmarks SET url = ?2, title = ?3, pinned = ?4 WHERE id = ?1",
                params![id, url, title, pinned],
            )?,
            None => self.storage.execute(
                "INSERT INTO bookmarks (id, profile_id, url, title, created_at, pinned) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![Uuid::new_v4().to_string(), self.active_profile_id, url, title, now_secs(), pinned],
            )?,
        };
        Ok(())
    }

    pub fn delete_bookmark(&mut self, id: &str) -> anyhow::Result<()> {
        self.storage.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn set_vault_key(&mut self, key: VaultKey) {
        self.vault_key = Some(key);
    }

    pub fn has_vault_key(&self) -> bool {
        self.vault_key.is_some()
    }

    fn vault_key(&self) -> anyhow::Result<&VaultKey> {
        self.vault_key.as_ref().context("password key not loaded")
    }

    /// Saved sign-ins of `profile_id`, all or only those for `origin`. Memoized: the manager asks every frame.
    pub fn logins(&self, profile_id: &str, origin: Option<&str>) -> anyhow::Result<Vec<Login>> {
        let origin = origin.unwrap_or("");
        let key = (self.storage.generation(), profile_id.to_string(), origin.to_string(), 0);
        memo(&self.logins_memo, key, || {
            let mut stmt = self.storage.conn().prepare_cached(
                "SELECT id, origin, username, note, created_at, updated_at, last_used_at FROM passwords
                 WHERE profile_id = ?1 AND (?2 = '' OR origin = ?2) ORDER BY origin, username",
            )?;
            let rows = stmt.query_map(params![profile_id, origin], |row| {
                Ok(Login {
                    id: row.get(0)?,
                    origin: row.get(1)?,
                    username: row.get(2)?,
                    note: row.get(3)?,
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                    last_used_at: row.get(6)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    /// The password of login `id`, only when it belongs to `profile_id` and (when given) was saved for `origin`,
    /// so a page never gets another profile's or another site's.
    pub fn login_password(&self, profile_id: &str, id: &str, origin: Option<&str>) -> anyhow::Result<Option<String>> {
        let secret: Option<Vec<u8>> = self
            .storage
            .conn()
            .query_row(
                "SELECT secret FROM passwords WHERE id = ?1 AND profile_id = ?2 AND (?3 IS NULL OR origin = ?3)",
                params![id, profile_id, origin],
                |row| row.get(0),
            )
            .optional()?;
        secret.map(|secret| passwords::decrypt(self.vault_key()?, &secret)).transpose()
    }

    pub fn note_login_used(&self, profile_id: &str, id: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE passwords SET last_used_at = ?3 WHERE id = ?1 AND profile_id = ?2",
            params![id, profile_id, now_secs()],
        )?;
        Ok(())
    }

    /// Every login of `profile_id` with its password, for export and health checks.
    pub fn logins_with_passwords(&self, profile_id: &str) -> anyhow::Result<Vec<(Login, String)>> {
        self.logins(profile_id, None)?
            .into_iter()
            .map(|login| {
                let password = self.login_password(profile_id, &login.id, None)?.unwrap_or_default();
                Ok((login, password))
            })
            .collect()
    }

    /// Edits login `id`, or the one already saved for (`origin`, `username`), or adds a new one, all within `profile_id`.
    pub fn save_login(&self, profile_id: &str, id: Option<&str>, origin: &str, username: &str, password: &str, note: &str) -> anyhow::Result<()> {
        let secret = passwords::encrypt(self.vault_key()?, password)?;
        let existing = match id {
            Some(id) => Some(id.to_string()),
            None => self
                .storage
                .conn()
                .query_row(
                    "SELECT id FROM passwords WHERE profile_id = ?1 AND origin = ?2 AND username = ?3",
                    params![profile_id, origin, username],
                    |row| row.get(0),
                )
                .optional()?,
        };
        match existing {
            Some(id) => {
                let changed = self.storage.execute(
                    "UPDATE passwords SET origin = ?3, username = ?4, secret = ?5, note = ?6, updated_at = ?7
                     WHERE id = ?1 AND profile_id = ?2",
                    params![id, profile_id, origin, username, secret, note, now_secs()],
                )?;
                anyhow::ensure!(changed == 1, "no such login in this profile");
            }
            None => {
                self.storage.execute(
                    "INSERT INTO passwords (id, profile_id, origin, username, secret, note, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                    params![Uuid::new_v4().to_string(), profile_id, origin, username, secret, note, now_secs()],
                )?;
            }
        }
        Ok(())
    }

    pub fn delete_login(&mut self, profile_id: &str, id: &str) -> anyhow::Result<()> {
        self.storage.execute("DELETE FROM passwords WHERE id = ?1 AND profile_id = ?2", params![id, profile_id])?;
        Ok(())
    }

    /// Stops the save prompt for `origin` in `profile_id`.
    pub fn never_save(&mut self, profile_id: &str, origin: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "INSERT OR IGNORE INTO password_never (profile_id, origin) VALUES (?1, ?2)",
            params![profile_id, origin],
        )?;
        Ok(())
    }

    /// Sites the user chose "Never" for, A to Z.
    pub fn never_save_sites(&self, profile_id: &str) -> anyhow::Result<Vec<String>> {
        let mut stmt = self.storage.conn().prepare_cached("SELECT origin FROM password_never WHERE profile_id = ?1 ORDER BY origin")?;
        let rows = stmt.query_map(params![profile_id], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Undoes `never_save`: the site may offer to save passwords again.
    pub fn allow_save(&self, profile_id: &str, origin: &str) -> anyhow::Result<()> {
        self.storage.execute("DELETE FROM password_never WHERE profile_id = ?1 AND origin = ?2", params![profile_id, origin])?;
        Ok(())
    }

    pub fn is_never_save(&self, profile_id: &str, origin: &str) -> anyhow::Result<bool> {
        Ok(self
            .storage
            .conn()
            .prepare_cached("SELECT 1 FROM password_never WHERE profile_id = ?1 AND origin = ?2")?
            .exists(params![profile_id, origin])?)
    }

    /// Adds or updates (by origin and username) every importable row in `profile_id`; returns how many were taken.
    pub fn import_logins(&mut self, profile_id: &str, rows: Vec<CsvLogin>) -> anyhow::Result<usize> {
        let tx = self.storage.conn().unchecked_transaction()?;
        let mut taken = 0;
        for row in rows {
            let Some(origin) = passwords::origin_of(&row.url) else {
                continue;
            };
            if row.password.is_empty() {
                continue;
            }
            self.save_login(profile_id, None, &origin, &row.username, &row.password, &row.note)?;
            taken += 1;
        }
        tx.commit()?;
        Ok(taken)
    }

    pub fn history(&self) -> anyhow::Result<Vec<HistoryEntry>> {
        self.search_history("", 40)
    }

    /// Recent visits, or those whose title or URL contains `query`. Blank query skips the filter.
    pub fn search_history(&self, query: &str, limit: usize) -> anyhow::Result<Vec<HistoryEntry>> {
        let query = query.trim();
        let key = self.memo_key(query, limit);
        memo(&self.history_memo, key, || {
            let limit = limit as i64;
            let rows = if query.is_empty() {
                let mut stmt = self.storage.conn().prepare_cached(
                    "SELECT id, profile_id, url, title, visited_at FROM history WHERE profile_id = ?1 ORDER BY visited_at DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![self.active_profile_id, limit], read_history)?.collect::<Result<Vec<_>, _>>()?;
                rows
            } else {
                let pattern = like_pattern(query);
                let mut stmt = self.storage.conn().prepare_cached(
                    "SELECT id, profile_id, url, title, visited_at FROM history WHERE profile_id = ?1 AND (url LIKE ?2 ESCAPE '\\' OR title LIKE ?2 ESCAPE '\\') ORDER BY visited_at DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![self.active_profile_id, pattern, limit], read_history)?.collect::<Result<Vec<_>, _>>()?;
                rows
            };
            Ok(rows)
        })
    }

    /// Address bar matches as (url, title), Chrome-style: ranked by `suggest_score`, and a site's root page
    /// first when the query names its host (`chat` → `chatgpt.com/`, not the last chat opened there).
    pub fn suggest(&self, query: &str, limit: usize) -> anyhow::Result<Vec<(String, String)>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let key = self.memo_key(query, limit);
        memo(&self.suggest_memo, key, || {
            // MAX(at) is the only min/max aggregate, so SQLite takes `title` from the latest row.
            let mut stmt = self.storage.conn().prepare_cached(
                "SELECT url, title, MAX(at), SUM(rank), SUM(rank = 0) > 0 FROM (
                    SELECT url, title, 0 AS rank, created_at AS at FROM bookmarks WHERE profile_id = ?1
                    UNION ALL
                    SELECT url, title, 1 AS rank, visited_at AS at FROM history WHERE profile_id = ?1
                 ) WHERE url LIKE ?2 ESCAPE '\\' OR title LIKE ?2 ESCAPE '\\'
                 GROUP BY url ORDER BY MAX(at) DESC LIMIT 200",
            )?;
            let bare = query.to_lowercase();
            let bare = bare.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
            let now = now_secs();
            let mut rows = stmt
                .query_map(params![self.active_profile_id, like_pattern(bare)], |row| {
                    let (url, title): (String, String) = (row.get(0)?, row.get(1)?);
                    let score = suggest_score(&url, &title, row.get(3)?, now - row.get::<_, i64>(2)?, row.get(4)?, bare);
                    Ok((score, url, title))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.sort_by(|a, b| b.0.total_cmp(&a.0));
            let top = rows.first().map(|(_, url, _)| split_url(url)).filter(|(_, host, path)| host_matches(host, bare) && !is_root(path));
            if let Some(root_url) = top.map(|(scheme, host, _)| format!("{scheme}://{host}/")) {
                let host = split_url(&root_url).1.to_string();
                if let Some(at) = rows.iter().position(|(_, url, _)| url.trim_end_matches('/') == root_url.trim_end_matches('/')) {
                    let root = rows.remove(at);
                    rows.insert(0, root);
                } else if rows.iter().filter(|(_, url, _)| split_url(url).1 == host).count() >= 2 {
                    rows.insert(0, (0.0, root_url, host));
                }
            }
            Ok(rows.into_iter().take(limit).map(|(_, url, title)| (url, title)).collect())
        })
    }

    fn memo_key(&self, query: &str, limit: usize) -> MemoKey {
        (self.storage.generation(), self.active_profile_id.clone(), query.to_string(), limit)
    }

    pub fn downloads(&self) -> anyhow::Result<Vec<DownloadRecord>> {
        let mut stmt = self.storage.conn().prepare_cached(
            "SELECT id, profile_id, url, path, status, created_at FROM downloads WHERE profile_id = ?1 ORDER BY created_at DESC LIMIT 30",
        )?;
        let rows = stmt.query_map(params![self.active_profile_id], |row| {
            Ok(DownloadRecord {
                id: row.get(0)?,
                profile_id: row.get(1)?,
                url: row.get(2)?,
                path: row.get(3)?,
                status: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Rows of the browser's data for an extension running in `profile_id`, for the API polyfill to shape into
    /// Chrome's objects; `request.kind` is `bookmarks`, `history` (`text`, `start`, `end`, `max`), `topSites`, `visits`
    /// (`url`), `closed` or `downloads`. Only that profile's rows, whichever profile the UI shows. Times in seconds.
    pub fn extension_data(&self, profile_id: &str, request: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        use serde_json::json;
        let conn = self.storage.conn();
        let kind = request["kind"].as_str().unwrap_or_default();
        let rows = match kind {
            "bookmarks" => {
                let mut stmt = conn.prepare_cached("SELECT id, url, title, created_at, pinned FROM bookmarks WHERE profile_id = ?1 ORDER BY created_at DESC")?;
                let rows = stmt.query_map(params![profile_id], |row| {
                    Ok(json!({ "id": row.get::<_, String>(0)?, "url": row.get::<_, String>(1)?, "title": row.get::<_, String>(2)?, "added": row.get::<_, i64>(3)?, "pinned": row.get::<_, bool>(4)? }))
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            }
            "history" | "topSites" => {
                let top = kind == "topSites";
                let (text, start, end, max) = if top {
                    ("", 0, i64::MAX, 10)
                } else {
                    (request["text"].as_str().unwrap_or_default(), request["start"].as_i64().unwrap_or(0), request["end"].as_i64().unwrap_or(i64::MAX), request["max"].as_i64().unwrap_or(100))
                };
                // One row per URL, its id that of its first visit. MAX(visited_at) is the only min/max aggregate,
                // so SQLite takes `title` from the latest visit.
                let order = if top { "COUNT(*)" } else { "MAX(visited_at)" };
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT (SELECT MIN(id) FROM history first WHERE first.profile_id = ?1 AND first.url = history.url), url, title, MAX(visited_at), COUNT(*)
                     FROM history WHERE profile_id = ?1 AND visited_at BETWEEN ?2 AND ?3 AND (url LIKE ?4 ESCAPE '\\' OR title LIKE ?4 ESCAPE '\\')
                     GROUP BY url ORDER BY {order} DESC LIMIT ?5"
                ))?;
                let rows = stmt.query_map(params![profile_id, start, end, like_pattern(text.trim()), max], |row| {
                    Ok(json!({ "id": row.get::<_, i64>(0)?, "url": row.get::<_, String>(1)?, "title": row.get::<_, String>(2)?, "last": row.get::<_, i64>(3)?, "visits": row.get::<_, i64>(4)? }))
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            }
            "visits" => {
                let mut stmt = conn.prepare_cached("SELECT id, visited_at FROM history WHERE profile_id = ?1 AND url = ?2 ORDER BY visited_at")?;
                let rows = stmt.query_map(params![profile_id, request["url"].as_str().unwrap_or_default()], |row| {
                    Ok(json!({ "id": row.get::<_, i64>(0)?, "at": row.get::<_, i64>(1)? }))
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            }
            "closed" => {
                let ours = |session: &str| self.sessions.iter().any(|candidate| candidate.id == session && candidate.profile_id == profile_id);
                self.closed.iter().rev().filter(|closed| ours(&closed.session)).map(|closed| json!({ "url": closed.url, "title": closed.title, "at": closed.at })).collect()
            }
            "downloads" => {
                // Chrome's download ids are numbers; the row id is one, and stays put.
                let mut stmt = conn.prepare_cached("SELECT rowid, url, path, status, created_at FROM downloads WHERE profile_id = ?1 ORDER BY created_at DESC")?;
                let rows = stmt.query_map(params![profile_id], |row| {
                    let path = row.get::<_, String>(2)?;
                    let size = std::fs::metadata(&path).ok().map(|meta| meta.len());
                    Ok(json!({ "id": row.get::<_, i64>(0)?, "url": row.get::<_, String>(1)?, "path": path, "status": row.get::<_, String>(3)?, "at": row.get::<_, i64>(4)?, "exists": size.is_some(), "size": size.unwrap_or(0) }))
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            }
            _ => anyhow::bail!("unknown request {kind:?}"),
        };
        Ok(json!({ "rows": rows }))
    }

    /// Removes finished and failed downloads from the active profile's list; running ones stay.
    pub fn clear_finished_downloads(&self) -> anyhow::Result<()> {
        self.storage.execute(
            "DELETE FROM downloads WHERE profile_id = ?1 AND status != 'running'",
            params![self.active_profile_id],
        )?;
        Ok(())
    }

    pub fn remove_download(&self, id: &str) -> anyhow::Result<()> {
        self.storage.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn add_download(&self, id: &str, url: &str, path: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "INSERT INTO downloads (id, profile_id, url, path, status, created_at) VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
            params![id, self.active_profile_id, url, path, now_secs()],
        )?;
        Ok(())
    }

    pub fn update_download(&self, id: &str, status: &str, path: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE downloads SET status = ?1, path = ?2 WHERE id = ?3",
            params![status, path, id],
        )?;
        Ok(())
    }

    pub fn permission(&self, origin: &str, permission: &str) -> anyhow::Result<Option<String>> {
        let value = self.storage.conn().query_row(
            "SELECT decision FROM permissions WHERE profile_id = ?1 AND origin = ?2 AND permission = ?3",
            params![self.active_profile_id, origin, permission],
            |row| row.get(0),
        );
        match value {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn set_permission(&self, origin: &str, permission: &str, decision: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "INSERT INTO permissions (profile_id, origin, permission, decision) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(profile_id, origin, permission) DO UPDATE SET decision = excluded.decision",
            params![self.active_profile_id, origin, permission, decision],
        )?;
        Ok(())
    }

    pub fn remove_permission(&self, origin: &str, permission: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "DELETE FROM permissions WHERE profile_id = ?1 AND origin = ?2 AND permission = ?3",
            params![self.active_profile_id, origin, permission],
        )?;
        Ok(())
    }

    pub fn permissions_map(&self) -> anyhow::Result<Vec<(String, String, String)>> {
        let mut stmt = self.storage.conn().prepare_cached(
            "SELECT origin, permission, decision FROM permissions WHERE profile_id = ?1",
        )?;
        let rows = stmt.query_map(params![self.active_profile_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Adds or updates an installed extension, keeping its enabled and pinned flags.
    pub fn upsert_extension(&mut self, id: &str, name: &str, path: &Path, source: &str) -> anyhow::Result<()> {
        self.storage.execute(
            "INSERT INTO extensions (id, path, enabled, manifest_json, source) VALUES (?1, ?2, 1, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET path = excluded.path, manifest_json = excluded.manifest_json, source = excluded.source",
            params![id, path.display().to_string(), serde_json::json!({ "name": name }).to_string(), source],
        )?;
        self.storage.execute(
            "INSERT OR IGNORE INTO profile_extensions (profile_id, extension_id) VALUES (?1, ?2)",
            params![self.active_profile_id, id],
        )?;
        self.extensions = query_extensions(&self.storage, &self.active_profile_id)?;
        Ok(())
    }

    /// Removes the extension from the active profile; true when no profile has it any more.
    pub fn remove_extension(&mut self, id: &str) -> anyhow::Result<bool> {
        self.storage.execute(
            "DELETE FROM profile_extensions WHERE profile_id = ?1 AND extension_id = ?2",
            params![self.active_profile_id, id],
        )?;
        self.extensions.retain(|extension| extension.id != id);
        let last = !self
            .storage
            .conn()
            .prepare_cached("SELECT 1 FROM profile_extensions WHERE extension_id = ?1")?
            .exists(params![id])?;
        if last {
            self.storage.execute("DELETE FROM extensions WHERE id = ?1", params![id])?;
        }
        Ok(last)
    }

    /// Data stores of every profile that has this extension installed and enabled.
    pub fn extension_stores(&self, id: &str) -> anyhow::Result<Vec<String>> {
        let mut stmt = self.storage.conn().prepare_cached(
            "SELECT p.data_store_id FROM profile_extensions l JOIN profiles p ON p.id = l.profile_id
             WHERE l.extension_id = ?1 AND l.enabled = 1",
        )?;
        let rows = stmt.query_map(params![id], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Every extension installed in any profile: id, folder and source.
    pub fn installed_extensions(&self) -> anyhow::Result<Vec<(String, PathBuf, String)>> {
        let mut stmt = self.storage.conn().prepare_cached("SELECT id, path, source FROM extensions ORDER BY rowid")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, PathBuf::from(row.get::<_, String>(1)?), row.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn set_extension_enabled(&mut self, id: &str, enabled: bool) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE profile_extensions SET enabled = ?1 WHERE profile_id = ?2 AND extension_id = ?3",
            params![enabled as i32, self.active_profile_id, id],
        )?;
        if let Some(extension) = self.extensions.iter_mut().find(|extension| extension.id == id) {
            extension.enabled = enabled;
        }
        Ok(())
    }

    pub fn set_extension_pinned(&mut self, id: &str, pinned: bool) -> anyhow::Result<()> {
        self.storage.execute(
            "UPDATE profile_extensions SET pinned = ?1 WHERE profile_id = ?2 AND extension_id = ?3",
            params![pinned as i32, self.active_profile_id, id],
        )?;
        if let Some(extension) = self.extensions.iter_mut().find(|extension| extension.id == id) {
            extension.pinned = pinned;
        }
        Ok(())
    }

    /// Leaves out saved passwords on purpose: the bundle is plain JSON. They leave only through the CSV export.
    pub fn export_active(&self) -> anyhow::Result<ProfileBundle> {
        let profile = self.active_profile().context("no profile")?;
        // shortcut: only the active space's tabs; the bundle has no spaces yet, add them if users export multi-space profiles.
        let tabs = self
            .session_tabs()
            .into_iter()
            .map(|tab| BundleTab {
                url: tab.url.clone(),
                title: tab.title.clone(),
                active: tab.active,
            })
            .collect();
        let bookmarks = self
            .bookmarks()?
            .into_iter()
            .map(|item| BundleBookmark { url: item.url, title: item.title, pinned: item.pinned })
            .collect();
        // All of it, not `history()`: that is the newest 40 for the panels.
        let history = self
            .storage
            .conn()
            .prepare_cached("SELECT url, title, visited_at FROM history WHERE profile_id = ?1 ORDER BY visited_at")?
            .query_map(params![profile.id], |row| Ok(BundleHistory { url: row.get(0)?, title: row.get(1)?, visited_at: row.get(2)? }))?
            .collect::<Result<Vec<_>, _>>()?;
        let permissions = self
            .permissions_map()?
            .into_iter()
            .map(|(origin, permission, decision)| BundlePermission {
                origin,
                permission,
                decision,
            })
            .collect();
        Ok(ProfileBundle {
            profile: BundleProfile {
                name: profile.name.clone(),
                data_store_id: profile.data_store_id.clone(),
                icon: profile.icon.clone(),
                color: profile.color.clone(),
            },
            tabs,
            bookmarks,
            history,
            permissions,
        })
    }

    pub fn import_bundle(&mut self, bundle: ProfileBundle) -> anyhow::Result<String> {
        let id = self.create_profile(&bundle.profile.name)?;
        // Reuse the bundle's store (restoring a backup keeps its logins) only when no profile has it: deleting
        // one of two profiles sharing a store would wipe the other's site data.
        let store = Some(bundle.profile.data_store_id.as_str())
            .filter(|store| Uuid::parse_str(store).is_ok() && !self.profiles.iter().any(|profile| profile.data_store_id == *store));
        // One transaction: a bundle can carry thousands of history rows.
        let tx = self.storage.conn().unchecked_transaction()?;
        self.storage.execute(
            "UPDATE profiles SET data_store_id = COALESCE(?1, data_store_id), icon = ?2, color = ?3 WHERE id = ?4",
            params![store, bundle.profile.icon, bundle.profile.color, id],
        )?;
        let session_id = self.active_session_id.clone();
        self.storage.execute("DELETE FROM tabs WHERE session_id = ?1", params![session_id])?;
        if bundle.tabs.is_empty() {
            self.insert_tab(&session_id, "nxbrowser://home", "New Tab", true, 0, TabState::Suspended)?;
        }
        for (index, tab) in bundle.tabs.iter().enumerate() {
            self.insert_tab(
                &session_id,
                &tab.url,
                &tab.title,
                tab.active || index == 0,
                index as i32,
                TabState::Suspended,
            )?;
        }
        for bookmark in bundle.bookmarks {
            self.storage.execute(
                "INSERT INTO bookmarks (id, profile_id, url, title, created_at, pinned) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![Uuid::new_v4().to_string(), id, bookmark.url, bookmark.title, now_secs(), bookmark.pinned],
            )?;
        }
        for entry in bundle.history {
            self.storage.execute(
                "INSERT INTO history (profile_id, url, title, visited_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, entry.url, entry.title, entry.visited_at],
            )?;
        }
        for permission in bundle.permissions {
            self.set_permission(&permission.origin, &permission.permission, &permission.decision)?;
        }
        tx.commit()?;
        self.reload()?;
        self.queue_show_active();
        Ok(id)
    }

    fn queue_show_active(&mut self) {
        let tab = self.active_tab().cloned();
        let store = tab.as_ref().and_then(|tab| self.tab_profile(&tab.id)).map(|profile| profile.data_store_id.clone());
        if let (Some(tab), Some(data_store_id)) = (tab, store) {
            self.effects.push(Effect::EnsureTab {
                tab_id: tab.id.clone(),
                data_store_id,
                url: tab.url.clone(),
            });
            self.effects.push(Effect::ShowTab {
                tab_id: Some(tab.id),
            });
        } else {
            self.effects.push(Effect::ShowTab { tab_id: None });
        }
    }

    fn mark_active_background(&mut self) {
        let now = now_secs();
        let previous: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| tab.session_id == self.active_session_id && tab.active)
            .map(|tab| tab.id.clone())
            .collect();
        for id in &previous {
            if !self.background_since.iter().any(|(tab_id, _)| tab_id == id) {
                self.background_since.push((id.clone(), now));
            }
            let _ = self.storage.execute(
                "UPDATE tabs SET active = 0, state = 'background' WHERE id = ?1",
                params![id],
            );
        }
    }

    fn focus_session_tab(&mut self) -> anyhow::Result<()> {
        let active = self
            .tabs
            .iter()
            .find(|tab| tab.session_id == self.active_session_id && tab.active)
            .map(|tab| tab.id.clone());
        let chosen = active.or_else(|| {
            self.tabs
                .iter()
                .find(|tab| tab.session_id == self.active_session_id)
                .map(|tab| tab.id.clone())
        });
        if let Some(id) = chosen {
            self.storage.execute(
                "UPDATE tabs SET active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE session_id = ?2",
                params![id, self.active_session_id],
            )?;
            self.storage.execute("UPDATE tabs SET state = 'active' WHERE id = ?1", params![id])?;
        }
        Ok(())
    }

    fn insert_profile(&self, profile: &Profile) -> anyhow::Result<()> {
        self.storage.execute(
            "INSERT INTO profiles (id, name, storage_path, data_store_id, created_at, icon, color, position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, (SELECT COALESCE(MAX(position), -1) + 1 FROM profiles))",
            params![
                profile.id,
                profile.name,
                profile.storage_path.display().to_string(),
                profile.data_store_id,
                profile.created_at,
                profile.icon,
                profile.color
            ],
        )?;
        Ok(())
    }

    fn insert_session(&self, profile_id: &str, name: &str) -> anyhow::Result<String> {
        let id = Uuid::new_v4().to_string();
        self.storage.execute(
            "UPDATE sessions SET active = 0 WHERE profile_id = ?1",
            params![profile_id],
        )?;
        self.storage.execute(
            "INSERT INTO sessions (id, profile_id, name, active, position) VALUES (?1, ?2, ?3, 1, (SELECT COALESCE(MAX(position), -1) + 1 FROM sessions))",
            params![id, profile_id, name],
        )?;
        Ok(id)
    }

    fn insert_tab(
        &self,
        session_id: &str,
        url: &str,
        title: &str,
        active: bool,
        position: i32,
        state: TabState,
    ) -> anyhow::Result<String> {
        let id = Uuid::new_v4().to_string();
        if active {
            self.storage.execute(
                "UPDATE tabs SET active = 0 WHERE session_id = ?1",
                params![session_id],
            )?;
        }
        self.storage.execute(
            "INSERT INTO tabs (id, session_id, url, title, active, position, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, session_id, url, title, active as i32, position, state.as_str()],
        )?;
        Ok(id)
    }

    fn save_active(&self) -> anyhow::Result<()> {
        self.storage.execute(
            "INSERT INTO active_context (id, profile_id, session_id) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET profile_id = excluded.profile_id, session_id = excluded.session_id",
            params![self.active_profile_id, self.active_session_id],
        )?;
        Ok(())
    }

    fn reload(&mut self) -> anyhow::Result<()> {
        self.profiles = query_profiles(&self.storage)?;
        self.sessions = query_sessions(&self.storage)?;
        self.tabs = query_tabs(&self.storage)?;
        // Only at open: afterwards the in-memory ids lead, and windows pin their own (see `set_active`).
        if let Ok((profile_id, session_id)) = self.storage.conn().query_row(
            "SELECT profile_id, session_id FROM active_context WHERE id = 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ) {
            if self.active_profile_id.is_empty() && self.profiles.iter().any(|profile| profile.id == profile_id) {
                self.active_profile_id = profile_id;
            }
            if self.active_session_id.is_empty() && self.sessions.iter().any(|session| session.id == session_id) {
                self.active_session_id = session_id;
            }
        }
        if self.active_profile_id.is_empty() {
            if let Some(profile) = self.profiles.first() {
                self.active_profile_id = profile.id.clone();
            }
        }
        if self.active_session_id.is_empty()
            || !self.sessions.iter().any(|session| {
                session.id == self.active_session_id && session.profile_id == self.active_profile_id
            })
        {
            if let Some(session) = self
                .sessions
                .iter()
                .find(|session| session.profile_id == self.active_profile_id)
            {
                self.active_session_id = session.id.clone();
            }
        }
        self.ext_cache.clear();
        self.extensions = query_extensions(&self.storage, &self.active_profile_id)?;
        Ok(())
    }
}

fn like_pattern(query: &str) -> String {
    format!("%{}%", query.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

/// Chrome-like address bar weight: frecency (visits × recency bucket), times how well `query` matches
/// (host prefix > word prefix > substring), doubled for a site's root page. `query` is lowercase, without scheme/`www.`.
fn suggest_score(url: &str, title: &str, visits: i64, age_secs: i64, bookmarked: bool, query: &str) -> f64 {
    let days = age_secs as f64 / 86_400.0;
    let recency = if days < 4.0 { 1.0 } else if days < 14.0 { 0.7 } else if days < 31.0 { 0.5 } else { 0.3 };
    let visits = visits.min(30) as f64 + if bookmarked { 5.0 } else { 0.0 };
    let (_, host, path) = split_url(url);
    let word_prefix = |text: &str| text.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|word| word.starts_with(query));
    let fit = if host_matches(host, query) { 4.0 } else if word_prefix(url) || word_prefix(title) { 2.0 } else { 1.0 };
    visits * recency * fit * if is_root(path) { 2.0 } else { 1.0 }
}

/// `https://a.com/x?y` → ("https", "a.com", "/x?y"); a url without `://` is all path.
fn split_url(url: &str) -> (&str, &str, &str) {
    let Some((scheme, rest)) = url.split_once("://") else { return ("", "", url) };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    (scheme, &rest[..end], &rest[end..])
}

fn host_matches(host: &str, query: &str) -> bool {
    let host = host.to_lowercase();
    !query.is_empty() && (host.starts_with(query) || host.strip_prefix("www.").is_some_and(|host| host.starts_with(query)))
}

fn is_root(path: &str) -> bool {
    path.is_empty() || path == "/"
}

fn read_history(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    Ok(HistoryEntry {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        url: row.get(2)?,
        title: row.get(3)?,
        visited_at: row.get(4)?,
    })
}

fn query_extensions(storage: &Storage, profile_id: &str) -> anyhow::Result<Vec<ExtensionRecord>> {
    let mut stmt = storage.conn().prepare_cached(
        "SELECT e.id, e.path, l.enabled, e.manifest_json, e.source, l.pinned
         FROM extensions e JOIN profile_extensions l ON l.extension_id = e.id AND l.profile_id = ?1
         ORDER BY e.rowid",
    )?;
    let rows = stmt.query_map(params![profile_id], |row| {
        let manifest: String = row.get(3)?;
        let name = serde_json::from_str::<serde_json::Value>(&manifest).ok().and_then(|json| json["name"].as_str().map(str::to_string));
        Ok(ExtensionRecord {
            id: row.get(0)?,
            path: PathBuf::from(row.get::<_, String>(1)?),
            enabled: row.get::<_, i32>(2)? != 0,
            name: name.unwrap_or_default(),
            source: row.get(4)?,
            pinned: row.get::<_, i32>(5)? != 0,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn query_profiles(storage: &Storage) -> anyhow::Result<Vec<Profile>> {
    let mut stmt = storage.conn().prepare_cached(
        "SELECT id, name, storage_path, data_store_id, created_at, icon, color FROM profiles ORDER BY position, created_at",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Profile {
            id: row.get(0)?,
            name: row.get(1)?,
            storage_path: PathBuf::from(row.get::<_, String>(2)?),
            data_store_id: row.get(3)?,
            created_at: row.get(4)?,
            icon: row.get(5)?,
            color: row.get(6)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn query_sessions(storage: &Storage) -> anyhow::Result<Vec<Session>> {
    let mut stmt = storage
        .conn()
        .prepare_cached("SELECT id, profile_id, name, active, free FROM sessions ORDER BY position, rowid")?;
    let rows = stmt.query_map([], |row| {
        Ok(Session {
            id: row.get(0)?,
            profile_id: row.get(1)?,
            name: row.get(2)?,
            active: row.get::<_, i32>(3)? != 0,
            free: row.get::<_, i32>(4)? != 0,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn query_tabs(storage: &Storage) -> anyhow::Result<Vec<Tab>> {
    let mut stmt = storage.conn().prepare_cached(
        "SELECT id, session_id, url, title, active, position, state, layout, profile_id FROM tabs ORDER BY position",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Tab {
            id: row.get(0)?,
            session_id: row.get(1)?,
            url: row.get(2)?,
            title: row.get(3)?,
            active: row.get::<_, i32>(4)? != 0,
            position: row.get(5)?,
            state: TabState::parse(&row.get::<_, String>(6)?),
            layout: row.get(7)?,
            profile_id: row.get(8)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspended_tab_shown_again_counts_toward_the_live_cap() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let first = model.active_tab().unwrap().id.clone();
        model.create_tab("https://example.com").unwrap();
        model.mark_suspended(&first).unwrap();
        model.mark_live(&first).unwrap();
        let tab = model.tabs.iter().find(|tab| tab.id == first).unwrap();
        assert_eq!(tab.state, TabState::Background);
        assert!(model.background_since.iter().any(|(id, _)| id == &first));
        // Persisted, so a reopen agrees.
        model.reload().unwrap();
        assert_eq!(model.tabs.iter().find(|tab| tab.id == first).unwrap().state, TabState::Background);
    }

    #[test]
    fn unreadable_settings_are_backed_up_before_defaults() {
        let storage = Storage::open_in_memory().unwrap();
        storage.set_setting("prefs", r#"{"page_zoom": "not a number"}"#).unwrap();
        let model = Model::open(storage).unwrap();
        assert_eq!(model.storage.setting("prefs.bak").unwrap().as_deref(), Some(r#"{"page_zoom": "not a number"}"#));
    }

    #[test]
    fn import_never_shares_a_live_profiles_data_store() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let bundle = model.export_active().unwrap();
        let original = bundle.profile.data_store_id.clone();
        let imported = model.import_bundle(bundle).unwrap();
        let store = |model: &Model, id: &str| model.profiles.iter().find(|p| p.id == id).unwrap().data_store_id.clone();
        assert_ne!(store(&model, &imported), original);

        // A backup whose store no profile uses (original deleted) gets it back.
        let mut bundle = model.export_active().unwrap();
        let unused = Uuid::new_v4().to_string();
        bundle.profile.data_store_id = unused.clone();
        let restored = model.import_bundle(bundle).unwrap();
        assert_eq!(store(&model, &restored), unused);
    }

    #[test]
    fn extension_data_is_the_asking_profiles_only() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let home = model.active_profile_id.clone();
        let now = now_secs();
        visit_at(&model, "https://a.example/", "Old A", now - 100);
        visit_at(&model, "https://a.example/", "A", now - 10);
        visit_at(&model, "https://b.example/", "B", now - 5);
        model.save_bookmark(None, "https://pinned.example/", "Pinned", true).unwrap();
        model.add_download("d1", "https://a.example/f.zip", "/nonexistent/f.zip").unwrap();
        let tab = model.create_tab("https://closed.example/").unwrap();
        model.close_tab(&tab).unwrap();
        model.create_profile("Work").unwrap();
        visit_at(&model, "https://work.example/", "Work", now);
        model.save_bookmark(None, "https://work.example/", "Work", false).unwrap();

        let rows = |profile: &str, request: serde_json::Value| model.extension_data(profile, &request).unwrap()["rows"].as_array().unwrap().clone();
        let history = rows(&home, serde_json::json!({ "kind": "history", "text": "" }));
        let urls = history.iter().map(|row| row["url"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(urls, ["https://b.example/", "https://a.example/"], "one row per URL, newest first, no other profile's");
        assert_eq!((history[1]["title"].as_str(), history[1]["visits"].as_i64()), (Some("A"), Some(2)), "latest title, every visit");
        let windowed = rows(&home, serde_json::json!({ "kind": "history", "text": "a.ex", "start": now - 50, "end": now }));
        assert_eq!((windowed.len(), windowed[0]["visits"].as_i64()), (1, Some(1)));
        assert_eq!(rows(&home, serde_json::json!({ "kind": "topSites" }))[0]["url"], "https://a.example/", "most visited first");
        let visits = rows(&home, serde_json::json!({ "kind": "visits", "url": "https://a.example/" }));
        assert_eq!(visits.len(), 2);
        assert_eq!(visits[0]["id"], history[1]["id"], "a URL's id is its first visit's");
        let bookmarks = rows(&home, serde_json::json!({ "kind": "bookmarks" }));
        assert_eq!((bookmarks.len(), bookmarks[0]["pinned"].as_bool()), (1, Some(true)));
        let closed = rows(&home, serde_json::json!({ "kind": "closed" }));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0]["url"], "https://closed.example/");
        let downloads = rows(&home, serde_json::json!({ "kind": "downloads" }));
        assert!(downloads[0]["id"].is_i64() && downloads[0]["exists"] == false);

        let work = model.active_profile_id.clone();
        assert_eq!(rows(&work, serde_json::json!({ "kind": "history" })).len(), 1);
        assert!(rows(&work, serde_json::json!({ "kind": "closed" })).is_empty() && rows(&work, serde_json::json!({ "kind": "downloads" })).is_empty());
        assert!(model.extension_data(&work, &serde_json::json!({ "kind": "passwords" })).is_err());
    }

    #[test]
    fn export_keeps_all_history_and_pinned_bookmarks() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let now = now_secs();
        for n in 0..100 {
            visit_at(&model, &format!("https://example.com/{n}"), "Page", now - n);
        }
        model.save_bookmark(None, "https://pinned.example/", "Pinned", true).unwrap();
        let bundle: ProfileBundle = serde_json::from_str(&serde_json::to_string(&model.export_active().unwrap()).unwrap()).unwrap();
        assert_eq!(bundle.history.len(), 100);
        model.import_bundle(bundle).unwrap();
        let count: i64 = model.storage.conn().query_row("SELECT COUNT(*) FROM history WHERE profile_id = ?1", params![model.active_profile_id], |row| row.get(0)).unwrap();
        assert_eq!(count, 100);
        assert!(model.bookmarks().unwrap().iter().any(|b| b.url == "https://pinned.example/" && b.pinned));
        // Bundles from before `pinned` still load.
        let old = r#"{"profile":{"name":"Old","data_store_id":"x"},"tabs":[],"bookmarks":[{"url":"https://a/","title":"A"}],"history":[],"permissions":[]}"#;
        assert!(!serde_json::from_str::<ProfileBundle>(old).unwrap().bookmarks[0].pinned);
    }

    #[test]
    fn two_profiles_keep_separate_ids_and_restore() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let first = model.active_profile().unwrap().data_store_id.clone();
        let second = {
            model.create_profile("Work").unwrap();
            model.active_profile().unwrap().data_store_id.clone()
        };
        assert_ne!(first, second);
        model.create_tab("https://example.com").unwrap();
        let path = std::env::temp_dir().join(format!("nxbrowser-test-{}.sqlite", Uuid::new_v4()));
        let mut disk = Model::open(Storage::open(&path).unwrap()).unwrap();
        disk.create_profile("Other").unwrap();
        disk.navigate_active("https://example.org").unwrap();
        let profile_id = disk.active_profile_id.clone();
        let url = disk.active_tab().unwrap().url.clone();
        drop(disk);
        let mut loaded = Model::open(Storage::open(&path).unwrap()).unwrap();
        assert!(loaded.profiles.iter().any(|profile| profile.id == profile_id));
        loaded.switch_profile(&profile_id).unwrap();
        assert_eq!(loaded.active_tab().unwrap().url, url);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn private_profile_keeps_no_history_and_is_gone_after_relaunch() {
        let path = std::env::temp_dir().join(format!("nxbrowser-test-{}.sqlite", Uuid::new_v4()));
        let mut disk = Model::open(Storage::open(&path).unwrap()).unwrap();
        let id = disk.create_private_profile().unwrap();
        assert!(disk.active_profile().unwrap().is_private());
        let tab = disk.create_tab("https://example.com/").unwrap();
        disk.note_navigation(&tab, "https://example.org/", "Example").unwrap();
        assert!(disk.history().unwrap().is_empty());
        drop(disk);
        let loaded = Model::open(Storage::open(&path).unwrap()).unwrap();
        assert!(loaded.profiles.iter().all(|profile| profile.id != id));
        assert!(!loaded.active_profile().unwrap().is_private());
        assert!(loaded.active_tab().is_some());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn moved_tabs_change_space_and_leave_a_home_tab() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let from = model.active_session_id.clone();
        let ids = model.session_tabs().iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
        model.create_session().unwrap();
        let to = model.active_session_id.clone();
        model.switch_session(&from).unwrap();
        model.move_tabs_to_session(&ids, &to).unwrap();
        assert!(ids.iter().all(|id| model.tabs.iter().any(|tab| tab.id == *id && tab.session_id == to)));
        let left = model.tabs.iter().filter(|tab| tab.session_id == from).collect::<Vec<_>>();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].url, "nxbrowser://home");
    }

    #[test]
    fn moved_tab_takes_the_target_place() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        model.create_tab("https://a.com/").unwrap();
        model.create_tab("https://b.com/").unwrap();
        let ids = model.session_tabs().iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
        model.move_tab(&ids[0], 2).unwrap();
        let order = model.session_tabs().iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
        assert_eq!(order, vec![ids[1].clone(), ids[2].clone(), ids[0].clone()]);
    }

    #[test]
    fn moved_space_keeps_its_place_and_new_ones_go_last() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        model.create_session().unwrap();
        model.create_session().unwrap();
        let ids = |model: &Model| model.profile_sessions().iter().map(|session| session.id.clone()).collect::<Vec<_>>();
        let before = ids(&model);
        assert_eq!(before.len(), 3);
        model.move_session(&before[2], 0).unwrap();
        assert_eq!(ids(&model), vec![before[2].clone(), before[0].clone(), before[1].clone()]);
        model.create_session().unwrap();
        assert_eq!(ids(&model)[..3], [before[2].clone(), before[0].clone(), before[1].clone()]);
    }

    #[test]
    fn new_tab_opens_last_after_a_close() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let a = model.create_tab("https://a.com/").unwrap();
        model.create_tab("https://b.com/").unwrap();
        model.close_tab(&a).unwrap();
        let c = model.create_tab("https://c.com/").unwrap();
        assert_eq!(model.session_tabs().last().unwrap().id, c);
    }

    #[test]
    fn empty_navigation_url_keeps_the_tab() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let id = model.active_tab().unwrap().id.clone();
        model.note_navigation(&id, "https://www.google.com/search?q=x", "x - Google Search").unwrap();
        model.note_navigation(&id, "", "").unwrap();
        model.reload().unwrap();
        let tab = model.active_tab().unwrap();
        assert_eq!((tab.url.as_str(), tab.title.as_str()), ("https://www.google.com/search?q=x", "x - Google Search"));
    }

    #[test]
    fn closed_tab_reopens_with_its_layout() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let id = model.create_tab("https://example.com/").unwrap();
        model.set_tab_layout(&id, "{\"x\":1}").unwrap();
        model.close_tab(&id).unwrap();
        let again = model.reopen_closed().unwrap().unwrap();
        let tab = model.tabs.iter().find(|tab| tab.id == again).unwrap();
        assert_eq!((tab.url.as_str(), tab.layout.as_str()), ("https://example.com/", "{\"x\":1}"));
        assert!(model.reopen_closed().unwrap().is_none());
    }

    #[test]
    fn navigation_updates_memory_like_a_reload() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let tab = model.active_tab().unwrap().id.clone();
        model.set_loading_title(&tab, "Loading").unwrap();
        model.note_navigation(&tab, "https://example.com/", "Example").unwrap();
        model.note_navigation(&tab, "https://example.com/", "Example 2").unwrap();
        let live = model.active_tab().map(|tab| (tab.url.clone(), tab.title.clone()));
        model.reload().unwrap();
        assert_eq!(live, model.active_tab().map(|tab| (tab.url.clone(), tab.title.clone())));
        assert_eq!(model.history().unwrap().len(), 1, "same url refreshes the entry");
        let writes = model.storage.generation();
        model.note_navigation(&tab, "https://example.com/", "Example 2").unwrap();
        assert_eq!(model.storage.generation(), writes, "an unchanged title writes nothing");
    }

    #[test]
    fn suggestions_rank_bookmarks_then_recent_history() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let tab = model.active_tab().unwrap().id.clone();
        model.note_navigation(&tab, "https://rust-lang.org/", "Rust").unwrap();
        model.note_navigation(&tab, "https://docs.rs/", "Docs rust").unwrap();
        model.note_navigation(&tab, "https://example.com/", "Example").unwrap();
        model.navigate_active("https://rust-lang.org/").unwrap();
        model.note_navigation(&tab, "https://rust-lang.org/", "Rust").unwrap();
        model.toggle_bookmark().unwrap();
        let urls: Vec<String> = model.suggest("rust", 5).unwrap().into_iter().map(|(url, _)| url).collect();
        assert_eq!(urls, ["https://rust-lang.org/", "https://docs.rs/"]);
        assert!(model.suggest("100%", 5).unwrap().is_empty());
    }

    #[test]
    fn pinning_reuses_the_bookmark_and_edits_stick() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        model.save_bookmark(None, "https://a.com/", "A", false).unwrap();
        model.save_bookmark(None, "https://a.com/", "A", true).unwrap();
        let saved = model.bookmarks().unwrap();
        assert_eq!(saved.len(), 1, "same url is one bookmark");
        assert!(saved[0].pinned);
        model.save_bookmark(Some(&saved[0].id), "https://b.com/", "B", true).unwrap();
        assert_eq!(model.bookmarks().unwrap()[0].url, "https://b.com/");
        model.delete_bookmark(&saved[0].id).unwrap();
        assert!(model.bookmarks().unwrap().is_empty());
    }

    #[test]
    fn logins_save_update_scope_and_import() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let a = model.active_profile_id.clone();
        assert!(model.save_login(&a, None, "https://a.com", "ann", "pw", "").is_err(), "no key, no write");
        model.set_vault_key([3u8; 32]);
        model.save_login(&a, None, "https://a.com", "ann", "pw1", "").unwrap();
        model.save_login(&a, None, "https://a.com", "ann", "pw2", "").unwrap();
        let logins = model.logins(&a, Some("https://a.com")).unwrap();
        assert_eq!(logins.len(), 1, "same origin and username updates");
        let id = logins[0].id.clone();
        assert_eq!(model.login_password(&a, &id, Some("https://a.com")).unwrap().as_deref(), Some("pw2"));
        assert_eq!(model.login_password(&a, &id, Some("https://evil.com")).unwrap(), None);
        let csv = "name,url,username,password,note\na,https://a.com/login,ann,pw3,\nb,https://b.com,bob,pw4,n\nx,android://x,c,pw,\n";
        assert_eq!(model.import_logins(&a, passwords::from_csv(csv).unwrap()).unwrap(), 2);
        assert_eq!(model.logins(&a, None).unwrap().len(), 2);
        assert_eq!(model.login_password(&a, &id, None).unwrap().as_deref(), Some("pw3"));
        model.never_save(&a, "https://c.com").unwrap();
        assert!(model.is_never_save(&a, "https://c.com").unwrap() && !model.is_never_save(&a, "https://a.com").unwrap());
        model.delete_login(&a, &id).unwrap();
        assert_eq!(model.logins_with_passwords(&a).unwrap()[0].1, "pw4");
    }

    #[test]
    fn logins_stay_in_their_profile() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        model.set_vault_key([3u8; 32]);
        let a = model.active_profile_id.clone();
        model.create_profile("Work").unwrap();
        let b = model.profiles.iter().find(|p| p.id != a).unwrap().id.clone();
        model.save_login(&a, None, "https://a.com", "ann", "pw-a", "").unwrap();
        model.never_save(&a, "https://n.com").unwrap();
        let id = model.logins(&a, None).unwrap()[0].id.clone();
        assert!(model.logins(&b, None).unwrap().is_empty());
        assert!(model.logins(&b, Some("https://a.com")).unwrap().is_empty());
        assert_eq!(model.login_password(&b, &id, None).unwrap(), None);
        assert!(!model.is_never_save(&b, "https://n.com").unwrap());
        assert!(model.save_login(&b, Some(&id), "https://a.com", "ann", "stolen", "").is_err());
        model.delete_login(&b, &id).unwrap();
        model.save_login(&b, None, "https://a.com", "ann", "pw-b", "").unwrap();
        assert_eq!(model.login_password(&a, &id, None).unwrap().as_deref(), Some("pw-a"), "b's writes leave a's login alone");
        assert_eq!(model.logins(&a, None).unwrap().len(), 1);
        assert_eq!(model.logins_with_passwords(&b).unwrap()[0].1, "pw-b");
    }

    #[test]
    fn search_history_filters_title_and_url() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let tab = model.active_tab().unwrap().id.clone();
        model.note_navigation(&tab, "https://example.com/docs", "Example Docs").unwrap();
        model.note_navigation(&tab, "https://rust-lang.org/", "Rust").unwrap();
        model.note_navigation(&tab, "https://docs.rs/percent", "Crate").unwrap();
        let urls: Vec<String> = model.search_history("rust", 10).unwrap().into_iter().map(|entry| entry.url).collect();
        assert_eq!(urls, ["https://rust-lang.org/"]);
        assert_eq!(model.search_history("docs", 10).unwrap().len(), 2);
        assert!(model.search_history("100%", 10).unwrap().is_empty());
        assert_eq!(model.search_history("", 1).unwrap()[0].url, "https://docs.rs/percent");
    }

    #[test]
    fn extensions_install_per_profile() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let first = model.active_profile_id.clone();
        model.upsert_extension("ext", "Ext", Path::new("/x"), "store").unwrap();
        model.create_profile("Work").unwrap();
        assert!(model.extensions.is_empty(), "new profile starts without extensions");
        model.upsert_extension("ext", "Ext", Path::new("/x"), "store").unwrap();
        model.set_extension_enabled("ext", false).unwrap();
        assert_eq!(model.extension_stores("ext").unwrap().len(), 1);
        assert!(!model.remove_extension("ext").unwrap(), "first profile still has it");
        model.switch_profile(&first).unwrap();
        assert_eq!(model.extensions.len(), 1);
        assert!(model.remove_extension("ext").unwrap());
        assert!(model.installed_extensions().unwrap().is_empty());
    }

    #[test]
    fn appearance_and_settings_persist() {
        let path = std::env::temp_dir().join(format!("nxbrowser-test-{}.sqlite", Uuid::new_v4()));
        let mut model = Model::open(Storage::open(&path).unwrap()).unwrap();
        let id = model.active_profile_id.clone();
        model.set_profile_appearance(&id, "🦊", "#e5484d").unwrap();
        model.update_settings(|s| { s.save_history = false; s.search_engine = "Google".into(); }).unwrap();
        let tab = model.active_tab().unwrap().id.clone();
        model.note_navigation(&tab, "https://example.com/", "Example").unwrap();
        assert!(model.history().unwrap().is_empty());
        drop(model);
        let loaded = Model::open(Storage::open(&path).unwrap()).unwrap();
        let profile = loaded.profiles.iter().find(|p| p.id == id).unwrap();
        assert_eq!((profile.icon.as_str(), profile.color.as_str()), ("🦊", "#e5484d"));
        assert_eq!(loaded.settings.search_engine, "Google");
        assert!(!loaded.settings.save_history);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn closing_a_space_drops_its_tabs_and_keeps_the_last() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let first = model.active_session_id.clone();
        model.create_session().unwrap();
        let second = model.active_session_id.clone();
        assert_ne!(first, second);
        model.create_tab("https://example.com").unwrap();
        assert_eq!(model.session_tabs().len(), 2);
        model.delete_session(&second).unwrap();
        assert_eq!(model.active_session_id, first);
        assert!(model.tabs.iter().all(|tab| tab.session_id != second));
        model.delete_session(&first).unwrap();
        assert_eq!(model.profile_sessions().len(), 1);
    }

    #[test]
    fn profiles_reorder() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        model.create_profile("B").unwrap();
        model.create_profile("C").unwrap();
        let names = |m: &Model| m.profiles.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&model), ["Personal", "B", "C"]);
        let c = model.profiles[2].id.clone();
        model.move_profile(&c, 0).unwrap();
        assert_eq!(names(&model), ["C", "Personal", "B"]);
        model.move_profile(&c, 99).unwrap();
        assert_eq!(names(&model), ["Personal", "B", "C"]);
    }

    #[test]
    fn extension_flags_survive_reinstall_and_reopen() {
        let path = std::env::temp_dir().join(format!("nxbrowser-test-{}.sqlite", Uuid::new_v4()));
        let mut model = Model::open(Storage::open(&path).unwrap()).unwrap();
        model.upsert_extension("abc", "Ext", Path::new("/tmp/ext"), "store").unwrap();
        model.set_extension_pinned("abc", true).unwrap();
        model.set_extension_enabled("abc", false).unwrap();
        model.upsert_extension("abc", "Ext 2", Path::new("/tmp/ext"), "store").unwrap();
        drop(model);
        let mut model = Model::open(Storage::open(&path).unwrap()).unwrap();
        let ext = &model.extensions[0];
        assert_eq!((ext.name.as_str(), ext.enabled, ext.pinned), ("Ext 2", false, true));
        model.remove_extension("abc").unwrap();
        assert!(model.extensions.is_empty());
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn detached_space_keeps_its_tabs_and_pin() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let main = model.active_session_id.clone();
        let moved = model.create_tab("https://example.com/").unwrap();
        let space = model.create_empty_session().unwrap();
        assert_eq!(model.active_session_id, main);
        model.move_tabs_to_session(std::slice::from_ref(&moved), &space).unwrap();
        model.set_active(&space).unwrap();
        assert_eq!(model.session_tabs().iter().map(|tab| tab.id.clone()).collect::<Vec<_>>(), std::slice::from_ref(&moved));
        // A tab opened while pinned stays in the pinned space even though reload runs.
        let second = model.create_tab("https://rust-lang.org/").unwrap();
        assert_eq!(model.active_session_id, space);
        model.set_active(&main).unwrap();
        assert!(model.session_tabs().iter().all(|tab| tab.id != moved && tab.id != second));
    }
    #[test]
    fn window_moved_to_another_profile_keeps_its_own_until_home() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let (home, home_space) = (model.active_profile_id.clone(), model.active_session_id.clone());
        let tab = model.create_tab("https://example.com/").unwrap();
        let other = model.create_profile("Work").unwrap();
        let other_space = model.active_session_id.clone();
        model.switch_profile(&home).unwrap();
        model.move_tabs_to_session(std::slice::from_ref(&tab), &other_space).unwrap();
        model.switch_profile(&other).unwrap();
        assert_eq!(model.tab_profile(&tab).unwrap().id, home);
        // A tab opened in its window shares its profile.
        let sibling = model.create_tab_beside("https://rust-lang.org/", &tab).unwrap();
        assert_eq!(model.tab_profile(&sibling).unwrap().id, home);
        model.move_tabs_to_session(std::slice::from_ref(&tab), &home_space).unwrap();
        assert!(model.tabs.iter().any(|t| t.id == tab && t.profile_id.is_empty()));
        // Deleting a profile takes its windows parked in other profiles with it.
        model.delete_profile(&home).unwrap();
        assert!(!model.tabs.iter().any(|t| t.id == sibling));
    }
    #[test]
    fn torn_off_window_merges_back_and_its_space_goes() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let main = model.active_session_id.clone();
        let tab = model.create_tab("https://example.com/").unwrap();
        let hidden = model.create_empty_session().unwrap();
        model.move_tabs_to_session(std::slice::from_ref(&tab), &hidden).unwrap();
        model.set_active(&hidden).unwrap();
        model.move_tabs_to_session(std::slice::from_ref(&tab), &main).unwrap();
        model.set_active(&main).unwrap();
        model.delete_session(&hidden).unwrap();
        assert!(model.session_tabs().iter().any(|t| t.id == tab));
        assert!(!model.sessions.iter().any(|s| s.id == hidden));
        assert_eq!(model.active_session_id, main);
    }

    #[test]
    fn profile_flips_reuse_extension_lists_and_keep_edits() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let personal = model.active_session_id.clone();
        let personal_profile = model.active_profile_id.clone();
        model.upsert_extension("ext", "Ext", Path::new("/tmp/ext"), "bundled").unwrap();
        model.set_extension_enabled("ext", false).unwrap();
        model.create_profile("Work").unwrap();
        let work = model.active_session_id.clone();
        assert!(model.extensions.is_empty());
        // A detached window flips back and forth like this on every lock.
        for _ in 0..2 {
            model.set_active(&personal).unwrap();
            assert_eq!(model.extensions.len(), 1);
            assert!(!model.extensions[0].enabled);
            assert_eq!(model.extensions.len(), query_extensions(&model.storage, &personal_profile).unwrap().len());
            model.set_active(&work).unwrap();
            assert!(model.extensions.is_empty());
        }
    }

    #[test]
    fn deleting_the_active_profile_loads_the_next_profiles_extensions() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        model.upsert_extension("ext", "Ext", Path::new("/tmp/ext"), "bundled").unwrap();
        model.create_profile("Work").unwrap();
        let work = model.active_profile_id.clone();
        model.delete_profile(&work).unwrap();
        assert_eq!(model.extensions.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["ext"]);
    }

    #[test]
    fn history_search_sees_new_visits_despite_the_memo() {
        let mut model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let tab = model.active_tab().unwrap().id.clone();
        model.note_navigation(&tab, "https://example.com/a", "A").unwrap();
        assert_eq!(model.search_history("example", 10).unwrap().len(), 1);
        assert_eq!(model.suggest("example", 10).unwrap().len(), 1);
        model.note_navigation(&tab, "https://example.com/b", "B").unwrap();
        assert_eq!(model.search_history("example", 10).unwrap().len(), 2);
        // Two pages on the typed host also bring in its root.
        assert_eq!(model.suggest("example", 10).unwrap().len(), 3);
    }

    fn visit_at(model: &Model, url: &str, title: &str, at: i64) {
        model
            .storage
            .execute(
                "INSERT INTO history (profile_id, url, title, visited_at) VALUES (?1, ?2, ?3, ?4)",
                params![model.active_profile_id, url, title, at],
            )
            .unwrap();
    }

    #[test]
    fn deleting_a_site_keeps_other_sites() {
        let model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        for url in ["https://a.com/", "https://www.a.com/x", "https://a.com?q", "https://a.company/", "https://b.com/a.com/"] {
            visit_at(&model, url, "", 1);
        }
        model.delete_history_site("a.com").unwrap();
        let left = model.search_history("", 10).unwrap().into_iter().map(|entry| entry.url).collect::<Vec<_>>();
        assert_eq!(left.len(), 2, "{left:?}");
        model.delete_history_url("https://a.company/").unwrap();
        assert_eq!(model.search_history("", 10).unwrap().len(), 1);
    }

    #[test]
    fn suggest_prefers_site_root_over_recent_deep_pages() {
        let model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let now = now_secs();
        visit_at(&model, "https://chatgpt.com/", "ChatGPT", now - 3600);
        for (n, title) in ["Rust help", "Trip plan", "Recipe"].iter().enumerate() {
            visit_at(&model, &format!("https://chatgpt.com/c/{n}"), &format!("ChatGPT - {title}"), now - n as i64);
        }
        let top = model.suggest("chat", 4).unwrap();
        assert_eq!(top[0], ("https://chatgpt.com/".to_string(), "ChatGPT".to_string()));
        assert_eq!(top.len(), 4);
    }

    #[test]
    fn suggest_creates_unvisited_site_root() {
        let model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        visit_at(&model, "https://chatgpt.com/c/1", "One", now_secs());
        visit_at(&model, "https://chatgpt.com/c/2", "Two", now_secs());
        assert_eq!(model.suggest("www.chat", 4).unwrap()[0].0, "https://chatgpt.com/");
        assert_eq!(model.suggest("Two", 4).unwrap()[0].0, "https://chatgpt.com/c/2", "title matches don't promote the root");
    }

    #[test]
    fn suggest_ranks_frequent_over_just_visited() {
        let model = Model::open(Storage::open_in_memory().unwrap()).unwrap();
        let week_ago = now_secs() - 7 * 24 * 60 * 60;
        for _ in 0..5 {
            visit_at(&model, "https://news.example/daily", "Daily", week_ago);
        }
        visit_at(&model, "https://news.example/once", "Once", now_secs());
        // "example" isn't the host's start, so no root is promoted and frecency alone decides.
        let urls: Vec<String> = model.suggest("example", 4).unwrap().into_iter().map(|(url, _)| url).collect();
        assert_eq!(urls, ["https://news.example/daily", "https://news.example/once"]);
    }

    #[test]
    fn old_history_is_pruned_on_open() {
        let path = std::env::temp_dir().join(format!("nxbrowser-test-{}.sqlite", Uuid::new_v4()));
        let model = Model::open(Storage::open(&path).unwrap()).unwrap();
        let old = now_secs() - (HISTORY_DAYS + 1) * 24 * 60 * 60;
        for (url, at) in [("https://old.example/", old), ("https://new.example/", now_secs())] {
            model
                .storage
                .execute(
                    "INSERT INTO history (profile_id, url, title, visited_at) VALUES (?1, ?2, '', ?3)",
                    params![model.active_profile_id, url, at],
                )
                .unwrap();
        }
        drop(model);
        let model = Model::open(Storage::open(&path).unwrap()).unwrap();
        let urls = model.history().unwrap().into_iter().map(|entry| entry.url).collect::<Vec<_>>();
        assert_eq!(urls, ["https://new.example/"]);
        let _ = std::fs::remove_file(path);
    }
}
