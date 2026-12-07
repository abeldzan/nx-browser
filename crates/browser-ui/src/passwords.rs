use crate::native::{
    button, button_if, field, heading, label, para, sheet, text, title, Ink, Key, Node, Pop, Style, Weight, LOGIN_NOTE, LOGIN_PASSWORD,
    LOGIN_SITE, LOGIN_USER, PASSWORD_SEARCH,
};
use crate::window::{site_image, BrowserWindow};
use browser_core::passwords::{self, site_of};
use browser_engine_macos::{authenticate, vault_key};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long one Touch ID / password check keeps reveal, copy and export open.
const UNLOCK_FOR: Duration = Duration::from_secs(5 * 60);
/// Rows the manager draws: Settings rebuilds every view on each change, so hundreds of logins made it crawl.
const LIST_LIMIT: usize = 50;

/// A sign-in the page just submitted, waiting on Save / Update.
#[derive(Clone)]
pub(crate) struct SavePrompt {
    /// The profile of the tab the form was sent from, which may not be the one active when Save is clicked.
    profile_id: String,
    origin: String,
    username: String,
    password: String,
    /// The saved login this would update.
    existing: Option<String>,
}

#[derive(Default)]
pub(crate) struct PasswordState {
    pub(crate) prompt: Option<SavePrompt>,
    /// An "Update password?" held until the sign-in looks successful: (tab, its URL when sent, when, prompt).
    /// A mistyped password for a saved login would otherwise be one click from replacing the right one.
    pending: Option<(String, String, Instant, SavePrompt)>,
    /// Login editor: `Some(None)` adds one, `Some(Some(id))` edits that login.
    pub(crate) edit: Option<Option<String>>,
    unlocked_until: Option<Instant>,
    /// Passwords shown in the manager, by login id; dropped when settings close.
    revealed: HashMap<String, String>,
    /// (weak, reused) by login id, from the last "Check passwords".
    health: HashMap<String, (bool, bool)>,
}

impl PasswordState {
    fn unlocked(&self) -> bool {
        self.unlocked_until.is_some_and(|until| Instant::now() < until)
    }

    /// Forgets every decrypted password the manager holds.
    pub(crate) fn lock_view(&mut self) {
        self.revealed.clear();
    }
}

/// What the page script sends (see `browser-engine-macos/src/passwords.js`).
#[derive(Deserialize)]
struct PageMessage {
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    new_password: Option<String>,
}

impl BrowserWindow {
    /// Loads the Keychain key into the model the first time a password is read or written.
    fn load_vault_key(&mut self) -> bool {
        if self.model.lock().has_vault_key() {
            return true;
        }
        match vault_key() {
            Ok(key) => {
                self.model.lock().set_vault_key(key);
                true
            }
            Err(error) => {
                self.status = format!("Passwords unavailable: {error}");
                false
            }
        }
    }

    /// The profile the Settings manager shows: the active one.
    fn manager_profile(&self) -> String {
        self.model.lock().active_profile_id.clone()
    }

    /// Answers the page's password script; the page waits on every message until it gets a reply.
    /// Everything is scoped to the profile of the tab that sent it.
    pub(crate) fn on_password_message(&mut self, tab_id: &str, origin: &str, request: u64, message: &str) {
        let profile = self.model.lock().tab_profile(tab_id).map(|profile| (profile.id.clone(), profile.is_private()));
        let (Ok(message), Some((profile_id, private))) = (serde_json::from_str::<PageMessage>(message), profile) else {
            return self.engine.answer_script(request, "null");
        };
        let (autofill, offer) = {
            let model = self.model.lock();
            (model.settings.autofill_passwords, model.settings.offer_passwords)
        };
        let reply = match message.kind.as_str() {
            "form" if autofill => {
                let logins = self.model.lock().logins(&profile_id, Some(origin)).unwrap_or_default();
                let list: Vec<_> = logins.iter().map(|login| serde_json::json!({ "id": login.id, "username": login.username })).collect();
                serde_json::to_string(&list).unwrap_or_default()
            }
            "fill" if autofill && self.load_vault_key() => {
                let model = self.model.lock();
                // Scoped to the asking frame's origin: a page never gets another site's password.
                let password = model.login_password(&profile_id, &message.id, Some(origin)).ok().flatten();
                if password.is_some() {
                    let _ = model.note_login_used(&profile_id, &message.id);
                }
                serde_json::to_string(&password).unwrap_or_default()
            }
            "generate" => serde_json::to_string(&passwords::generate()).unwrap_or_default(),
            "submit" => {
                if offer && !private {
                    self.offer_save(tab_id, profile_id, origin, message);
                }
                "null".into()
            }
            _ => "null".into(),
        };
        self.engine.answer_script(request, &reply);
    }

    fn offer_save(&mut self, tab_id: &str, profile_id: String, origin: &str, message: PageMessage) {
        let changing = message.new_password.as_ref().is_some_and(|p| !p.is_empty());
        let current = message.password;
        let password = message.new_password.filter(|p| !p.is_empty()).unwrap_or_else(|| current.clone());
        if password.is_empty() || self.model.lock().is_never_save(&profile_id, origin).unwrap_or(false) || !self.load_vault_key() {
            return;
        }
        let model = self.model.lock();
        let logins = model.logins(&profile_id, Some(origin)).unwrap_or_default();
        let saved = |id: &str| model.login_password(&profile_id, id, None).ok().flatten();
        // The login with this username; with none typed (a change-password page), the one whose old password was entered.
        let existing = if message.username.is_empty() {
            logins.iter().find(|login| !current.is_empty() && saved(&login.id).as_deref() == Some(current.as_str()))
        } else {
            logins.iter().find(|login| login.username == message.username)
        };
        if existing.is_some_and(|login| saved(&login.id).as_deref() == Some(password.as_str())) {
            return;
        }
        let username = existing.filter(|_| message.username.is_empty()).map_or(message.username, |login| login.username.clone());
        let existing = existing.map(|login| login.id.clone());
        drop(model);
        let prompt = SavePrompt { profile_id, origin: origin.to_string(), username, password, existing };
        if prompt.existing.is_some() && !changing {
            let url = self.model.lock().tabs.iter().find(|tab| tab.id == tab_id).map(|tab| tab.url.clone()).unwrap_or_default();
            self.passwords.pending = Some((tab_id.to_string(), url, Instant::now(), prompt));
            return;
        }
        // One prompt at a time: the newest submission is the one the user is looking at.
        self.passwords.prompt = Some(prompt);
        self.notify();
    }

    /// Shows a held "Update password?" once its tab moved on to another page (the sign-in went through);
    /// drops it if the tab stays on the sign-in page. Returns whether anything changed.
    pub(crate) fn promote_password_update(&mut self) -> bool {
        let Some((tab_id, url, since, _)) = self.passwords.pending.as_ref() else {
            return false;
        };
        let now = self.model.lock().tabs.iter().find(|tab| &tab.id == tab_id).map(|tab| tab.url.clone());
        let page = |url: &str| url.split('#').next().unwrap_or_default().to_string();
        match now {
            Some(now) if page(&now) != page(url) => {
                self.passwords.prompt = self.passwords.pending.take().map(|(_, _, _, prompt)| prompt);
                true
            }
            Some(_) if since.elapsed() < std::time::Duration::from_secs(20) => false,
            _ => {
                self.passwords.pending = None;
                false
            }
        }
    }

    /// "Save password for site?" under the title bar after a sign-in form is sent; it stays until answered.
    pub(crate) fn save_password_popover(&self, pop: &mut Pop) -> Option<Node> {
        let prompt = self.passwords.prompt.clone()?;
        let host = site_of(&prompt.origin).to_string();
        let update = prompt.existing.is_some();
        let save = {
            let prompt = prompt.clone();
            pop.act(move |this| {
                let saved =
                    this.model.lock().save_login(&prompt.profile_id, prompt.existing.as_deref(), &prompt.origin, &prompt.username, &prompt.password, "");
                this.status = match saved {
                    Ok(()) => "Password saved".into(),
                    Err(error) => format!("Password not saved: {error}"),
                };
                this.passwords.prompt = None;
            })
        };
        let not_now = pop.act(|this| this.passwords.prompt = None);
        let username = if prompt.username.is_empty() { "No username".to_string() } else { prompt.username.clone() };
        let dots = "•".repeat(prompt.password.chars().count().min(16));
        let mut buttons = Vec::new();
        if !update {
            let never = pop.act(move |this| {
                let _ = this.model.lock().never_save(&prompt.profile_id, &prompt.origin);
                this.passwords.prompt = None;
            });
            buttons.push(button("Never", never, Style::Plain, Key::None));
        }
        buttons.push(Node::Spacer);
        buttons.push(button("Not now", not_now, Style::Plain, Key::None));
        buttons.push(button(if update { "Update" } else { "Save" }, save, Style::Primary, Key::None));
        Some(Node::Column {
            gap: 10.,
            pad: (14., 14.),
            children: vec![
                text(if update { format!("Update password for {host}?") } else { format!("Save password for {host}?") }, 13., Weight::Semibold, Ink::Primary),
                Node::Column { gap: 2., pad: (0., 0.), children: vec![title(username, 13., Weight::Regular, Ink::Primary), text(dots, 13., Weight::Regular, Ink::Secondary)] },
                Node::Row { gap: 8., children: buttons },
            ],
        })
    }

    /// Runs `then` after Touch ID or the Mac password, or straight away within `UNLOCK_FOR` of the last check.
    fn with_unlock(&mut self, reason: &str, then: impl FnOnce(&mut Self) + 'static) {
        if self.passwords.unlocked() {
            if self.load_vault_key() {
                then(self);
            }
            return;
        }
        let (no, then) = (self.shell.number(), crate::SendAnyway(then));
        // The answer comes on another thread; `then` only ever runs back on the main thread.
        authenticate(reason, move |ok| {
            crate::later(no, move |this| {
                let then = then;
                if !ok {
                    this.settings_note = Some("Passwords stay locked".into());
                    return;
                }
                this.passwords.unlocked_until = Some(Instant::now() + UNLOCK_FOR);
                if this.load_vault_key() {
                    (then.0)(this);
                }
            });
        });
    }

    /// Settings → Passwords, below the two switches.
    pub(crate) fn passwords_settings(&self, pop: &mut Pop) -> Vec<Node> {
        // Not inline: `manager_profile` locks the model too, and a second lock on this thread deadlocks.
        let profile_id = self.manager_profile();
        let logins = self.model.lock().logins(&profile_id, None).unwrap_or_default();
        let query = self.typed(PASSWORD_SEARCH).trim().to_lowercase();
        let unlocked = self.passwords.unlocked();
        // Counted over this profile's logins: `health` may still hold another profile's results (ids never collide).
        let checks: Vec<(bool, bool)> = logins.iter().filter_map(|login| self.passwords.health.get(&login.id).copied()).collect();
        let (weak, reused) = checks.iter().fold((0, 0), |(w, r), &(weak, reused)| (w + weak as usize, r + reused as usize));
        let add = pop.act(|this| this.open_login_editor(None));
        let import = pop.act(|this| this.import_logins());
        let export = pop.act(|this| this.with_unlock("export your saved passwords", |this| this.export_logins()));
        let check = pop.act(|this| this.with_unlock("check your saved passwords", |this| this.check_logins()));
        let summary = if logins.is_empty() {
            "No saved passwords yet. They are kept on this Mac only, encrypted with a key in your Keychain.".to_string()
        } else if checks.is_empty() {
            format!("{} saved on this Mac.", logins.len())
        } else {
            format!("{} saved on this Mac · {weak} weak · {reused} reused.", logins.len())
        };
        let mut page = vec![
            Node::Column {
                gap: 0.,
                pad: (0., 8.),
                children: vec![Node::Row {
                    gap: 8.,
                    children: vec![
                        button("Add…", add, Style::Plain, Key::None),
                        button("Import CSV…", import, Style::Plain, Key::None),
                        button_if(!logins.is_empty(), "Export CSV…", export),
                        button_if(!logins.is_empty(), "Check passwords", check),
                        Node::Spacer,
                    ],
                }],
            },
            heading("Saved passwords (current profile)"),
            para(summary, 11., Ink::Secondary),
        ];
        let shown: Vec<_> = logins
            .iter()
            .filter(|login| query.is_empty() || login.origin.to_lowercase().contains(&query) || login.username.to_lowercase().contains(&query))
            .collect();
        if !logins.is_empty() {
            let search = pop.act(|_| {});
            page.push(Node::Row { gap: 0., children: vec![Node::Width(260., Box::new(field(PASSWORD_SEARCH, "", "Search sites and usernames", search))), Node::Spacer] });
        }
        if !logins.is_empty() && shown.is_empty() {
            page.push(para("No matches", 13., Ink::Secondary));
        }
        if shown.len() > LIST_LIMIT {
            page.push(para(format!("Showing {LIST_LIMIT} of {}. Search to find the rest.", shown.len()), 11., Ink::Secondary));
        }
        let mut rows = Vec::new();
        for login in shown.iter().take(LIST_LIMIT) {
            let revealed = unlocked.then(|| self.passwords.revealed.get(&login.id)).flatten();
            let (is_weak, is_reused) = self.passwords.health.get(&login.id).copied().unwrap_or_default();
            let (reveal, copy, edit) = (login.id.clone(), login.id.clone(), login.id.clone());
            let mut children = vec![
                site_image(&login.origin, 16.),
                Node::Column {
                    gap: 1.,
                    pad: (0., 0.),
                    children: vec![
                        title(site_of(&login.origin).to_string(), 13., Weight::Regular, Ink::Primary),
                        title(if login.username.is_empty() { "No username".to_string() } else { login.username.clone() }, 11., Weight::Regular, Ink::Secondary),
                    ],
                },
                Node::Spacer,
            ];
            for (on, badge) in [(is_weak, "Weak"), (is_reused, "Reused")] {
                if on {
                    children.push(Node::Card { tint: Ink::Secondary, child: Box::new(Node::Column { gap: 0., pad: (6., 1.), children: vec![text(badge, 10.5, Weight::Regular, Ink::Secondary)] }) });
                }
            }
            let reveal = pop.act(move |this| {
                if this.passwords.unlocked() && this.passwords.revealed.remove(&reveal).is_some() {
                    return;
                }
                let id = reveal.clone();
                this.with_unlock("show a saved password", move |this| {
                    let profile_id = this.manager_profile();
                    if let Ok(Some(password)) = this.model.lock().login_password(&profile_id, &id, None) {
                        this.passwords.revealed.insert(id, password);
                    }
                    this.notify();
                });
            });
            let copy = pop.act(move |this| {
                let id = copy.clone();
                this.with_unlock("copy a saved password", move |this| {
                    let profile_id = this.manager_profile();
                    if let Ok(Some(password)) = this.model.lock().login_password(&profile_id, &id, None) {
                        browser_engine_macos::set_secret_clipboard_text(&password);
                        this.settings_note = Some("Password copied".into());
                    }
                    this.notify();
                });
            });
            let edit = pop.act(move |this| this.open_login_editor(Some(edit.clone())));
            children.extend([
                Node::Width(140., Box::new(title(revealed.cloned().unwrap_or_else(|| "••••••••".into()), 12., Weight::Regular, Ink::Secondary))),
                Node::Tool {
                    symbol: if revealed.is_some() { "eye.slash" } else { "eye" },
                    tip: if revealed.is_some() { "Hide password" } else { "Show password" },
                    action: reveal,
                    on: false,
                },
                Node::Tool { symbol: "doc.on.doc", tip: "Copy password", action: copy, on: false },
                Node::Tool { symbol: "pencil", tip: "Edit", action: edit, on: false },
            ]);
            rows.push(Node::Column { gap: 0., pad: (0., 0.), children: vec![Node::Column { gap: 0., pad: (0., 6.), children: vec![Node::Row { gap: 10., children }] }, Node::Separator] });
        }
        page.push(Node::Column { gap: 0., pad: (0., 0.), children: rows });
        page
    }

    fn check_logins(&mut self) {
        let profile_id = self.manager_profile();
        let rows = self.model.lock().logins_with_passwords(&profile_id).unwrap_or_default();
        let reused = passwords::reused(&rows);
        self.passwords.health = rows
            .iter()
            .map(|(login, password)| (login.id.clone(), (passwords::is_weak(password), reused.contains(&login.id))))
            .collect();
        self.notify();
    }

    fn import_logins(&mut self) {
        let no = self.shell.number();
        browser_engine_macos::choose_path(no, false, move |path| {
            if let Some(path) = path {
                crate::update(no, |this| this.import_logins_from(&path));
            }
        });
    }

    fn import_logins_from(&mut self, path: &std::path::Path) {
        if !self.load_vault_key() {
            self.settings_note = Some(self.status.clone());
            return self.notify();
        }
        let imported = std::fs::read_to_string(path)
            .map_err(anyhow::Error::from)
            .and_then(|text| passwords::from_csv(&text))
            .and_then(|rows| {
                let total = rows.len();
                let profile_id = self.manager_profile();
                Ok((self.model.lock().import_logins(&profile_id, rows)?, total))
            });
        self.settings_note = Some(match imported {
            Ok((taken, total)) if taken == total => format!("Imported {taken} passwords"),
            Ok((taken, total)) => format!("Imported {taken} of {total} passwords; the rest had no web address or password"),
            Err(error) => format!("Import failed: {error}"),
        });
        self.passwords.health.clear();
        self.notify();
    }

    fn export_logins(&mut self) {
        let profile_id = self.manager_profile();
        let rows = match self.model.lock().logins_with_passwords(&profile_id) {
            Ok(rows) => rows,
            Err(error) => {
                self.settings_note = Some(format!("Export failed: {error}"));
                return self.notify();
            }
        };
        let no = self.shell.number();
        browser_engine_macos::save_path(no, &browser_core::downloads_dir(), Some("Passwords.csv"), move |path| {
            if let Some(path) = path {
                crate::update(no, |this| this.write_logins(&path, &rows));
            }
        });
    }

    fn write_logins(&mut self, path: &std::path::Path, rows: &[(passwords::Login, String)]) {
        let written = write_private(path, passwords::to_csv(rows).as_bytes());
        self.settings_note = Some(match written {
            Ok(()) => format!("Exported {} passwords to {}. Anyone who can open that file can read them.", rows.len(), path.display()),
            Err(error) => format!("Export failed: {error}"),
        });
        self.notify();
    }

    /// `None` adds a login; editing shows the password, so it asks for Touch ID first.
    fn open_login_editor(&mut self, id: Option<String>) {
        let Some(id) = id else {
            for field in [LOGIN_SITE, LOGIN_USER, LOGIN_PASSWORD, LOGIN_NOTE] {
                self.popover_texts.remove(&field);
            }
            self.passwords.edit = Some(None);
            return self.notify();
        };
        self.with_unlock("edit a saved password", move |this| {
            let (login, password) = {
                let model = this.model.lock();
                let profile_id = model.active_profile_id.clone();
                let login = model.logins(&profile_id, None).unwrap_or_default().into_iter().find(|login| login.id == id);
                (login, model.login_password(&profile_id, &id, None).ok().flatten())
            };
            let (Some(login), Some(password)) = (login, password) else {
                return;
            };
            let values = [login.origin, login.username, password, login.note];
            for (field, value) in [LOGIN_SITE, LOGIN_USER, LOGIN_PASSWORD, LOGIN_NOTE].into_iter().zip(values) {
                this.popover_texts.insert(field, value);
            }
            this.passwords.edit = Some(Some(id));
            this.notify();
        });
    }

    pub(crate) fn save_login_edit(&mut self) {
        let Some(id) = self.passwords.edit.clone() else {
            return;
        };
        let (site, username, password, note) =
            (self.typed(LOGIN_SITE), self.typed(LOGIN_USER).trim().to_string(), self.typed(LOGIN_PASSWORD), self.typed(LOGIN_NOTE));
        let site = site.trim();
        let origin = passwords::origin_of(site).or_else(|| passwords::origin_of(&format!("https://{site}")));
        let (Some(origin), false) = (origin, password.is_empty()) else {
            self.settings_note = Some("A login needs a web address and a password".into());
            return self.notify();
        };
        if !self.load_vault_key() {
            return self.notify();
        }
        let profile_id = self.manager_profile();
        match self.model.lock().save_login(&profile_id, id.as_deref(), &origin, &username, &password, &note) {
            Ok(()) => self.settings_note = Some("Password saved".into()),
            Err(error) => self.settings_note = Some(format!("Password not saved: {error}")),
        }
        self.passwords.edit = None;
        self.passwords.health.clear();
        self.passwords.revealed.clear();
        self.notify();
    }

    fn delete_login_now(&mut self, id: &str) {
        let profile_id = self.manager_profile();
        if let Err(error) = self.model.lock().delete_login(&profile_id, id) {
            self.settings_note = Some(format!("Couldn't delete the password: {error}"));
            return;
        }
        self.passwords.edit = None;
        self.passwords.revealed.remove(id);
        self.passwords.health.clear();
        self.settings_note = Some("Password deleted".into());
    }

    pub(crate) fn login_sheet(&self, pop: &mut Pop) -> Node {
        let id = self.passwords.edit.clone().flatten();
        let save = pop.act(|this| this.save_login_edit());
        let cancel = pop.act(|this| this.passwords.edit = None);
        let generate = pop.act(|this| {
            let password = passwords::generate();
            this.engine.set_popover_field(LOGIN_PASSWORD, &password);
            this.popover_texts.insert(LOGIN_PASSWORD, password);
        });
        let mut buttons = Vec::new();
        if let Some(id) = id.clone() {
            let delete = pop.act(move |this| {
                let id = id.clone();
                this.ask_confirm("Delete this password?", "It's removed from this profile's saved passwords.", "Delete", move |this| this.delete_login_now(&id));
            });
            buttons.push(button("Delete", delete, Style::Danger, Key::None));
            buttons.push(Node::Spacer);
        }
        buttons.push(button("Cancel", cancel, Style::Plain, Key::Escape));
        buttons.push(button("Save", save, Style::Primary, Key::Return));
        sheet(
            if id.is_some() { "Edit password" } else { "Add password" },
            vec![
                label("Website"),
                field(LOGIN_SITE, self.typed(LOGIN_SITE), "example.com", save),
                label("Username"),
                field(LOGIN_USER, self.typed(LOGIN_USER), "Username or email", save),
                label("Password"),
                Node::Row { gap: 8., children: vec![field(LOGIN_PASSWORD, self.typed(LOGIN_PASSWORD), "Password", save), button("Generate", generate, Style::Plain, Key::None)] },
                label("Note"),
                field(LOGIN_NOTE, self.typed(LOGIN_NOTE), "Optional", save),
            ],
            buttons,
        )
    }
}

/// Owner-only from creation: the export is the one place passwords sit unencrypted.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    // `mode` only applies to a new file; an overwritten one keeps its old permissions otherwise.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}
