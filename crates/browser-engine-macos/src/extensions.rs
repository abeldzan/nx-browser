//! Web extensions on WebKit's own runtime (`WKWebExtensionController`), the engine Safari uses.
//! WebKit runs backgrounds, content scripts, popups and the `chrome.*`/`browser.*` APIs; this
//! module tells it about our tabs and windows and turns its requests into engine events.
//!
//! Borrow rule: never hold a `State` borrow across a WebKit call, since WebKit calls back into
//! the tab, window and delegate objects below, which borrow it again.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::sync::mpsc::Sender;

use block2::{DynBlock, RcBlock};
use browser_engine::EngineEvent;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{NSApplication, NSBitmapImageFileType, NSBitmapImageRep, NSDeviceRGBColorSpace, NSEvent, NSGraphicsContext, NSImage, NSMenuItem, NSPopover, NSPopoverBehavior, NSPopoverDelegate, NSViewController};
use objc2_foundation::{NSArray, NSData, NSDate, NSDictionary, NSError, NSJSONReadingOptions, NSJSONSerialization, NSJSONWritingOptions, NSLocalizedDescriptionKey, NSLocale, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRectEdge, NSSet, NSSize, NSString, NSURL, NSURLRequest, NSUserDefaults, NSNotification, NSNotificationCenter};
use objc2_web_kit::{
    WKWebExtension, WKWebExtensionAction, WKWebExtensionContext, WKWebExtensionContextPermissionStatus,
    WKWebExtensionController, WKWebExtensionControllerConfiguration, WKWebExtensionControllerDelegate,
    WKWebExtensionMatchPattern, WKWebExtensionMessagePort, WKWebExtensionPermission, WKWebExtensionTab, WKWebExtensionTabChangedProperties,
    WKWebExtensionTabConfiguration, WKWebExtensionWindow, WKWebExtensionWindowConfiguration, WKWebExtensionWindowState,
    WKWebExtensionWindowType, WKWebExtensionContextErrorsDidUpdateNotification, WKNavigationAction, WKSnapshotConfiguration, WKUIDelegate, WKWebView, WKWebViewConfiguration, WKWebsiteDataStore, WKWebsiteDataRecord, WKWindowFeatures,
    WKWebExtensionDataRecord, WKWebExtensionDataTypeLocal, WKWebExtensionDataTypeSession, WKWebExtensionDataTypeSynchronized,
};

pub const SCHEME: &str = "webkit-extension://";
/// What the polyfill's `sidePanel.open` puts before its page in the `tabs.create` it makes, so the page docks as a panel.
const PANEL_REQUEST: &str = "nxbrowser://side-panel#";

type TabReply = RcBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionTab>, *mut NSError)>;
type WindowReply = RcBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionWindow>, *mut NSError)>;
type NativeReply = RcBlock<dyn Fn(*mut AnyObject, *mut NSError)>;

/// The extension call a page the UI opens for it answers: `tabs.create`, `windows.create`, or
/// nothing (a window's later pages).
enum Reply {
    Tab(TabReply),
    Window(WindowReply),
    Nothing,
}

struct Pending {
    url: String,
    reply: Reply,
    /// The window from `windows.create` the page joins; None for the browser window.
    window: Option<Retained<NxExtWindow>>,
}

enum Prompt {
    Permissions(RcBlock<dyn Fn(NonNull<NSSet<WKWebExtensionPermission>>, *mut NSDate)>, Retained<NSSet<WKWebExtensionPermission>>),
    Urls(RcBlock<dyn Fn(NonNull<NSSet<NSURL>>, *mut NSDate)>, Retained<NSSet<NSURL>>),
    Patterns(RcBlock<dyn Fn(NonNull<NSSet<WKWebExtensionMatchPattern>>, *mut NSDate)>, Retained<NSSet<WKWebExtensionMatchPattern>>),
}

impl Prompt {
    /// Grants nothing; WebKit raises if a reply block is dropped uncalled.
    fn deny(self) {
        let none = std::ptr::null_mut();
        match self {
            Prompt::Permissions(reply, _) => reply.call((NonNull::from(&*NSSet::new()), none)),
            Prompt::Urls(reply, _) => reply.call((NonNull::from(&*NSSet::new()), none)),
            Prompt::Patterns(reply, _) => reply.call((NonNull::from(&*NSSet::new()), none)),
        }
    }
}

struct Profile {
    controller: Retained<WKWebExtensionController>,
    _delegate: Retained<NxExtDelegate>,
    window: Retained<NxExtWindow>,
    /// Windows extensions opened with `windows.create`, while they have pages.
    opened_windows: Vec<Retained<NxExtWindow>>,
    contexts: HashMap<String, Retained<WKWebExtensionContext>>,
    /// Hidden `KEEPALIVE_PAGE` per extension, which holds its background loaded.
    keepalive: HashMap<String, Retained<WKWebView>>,
}

struct State {
    events: Sender<EngineEvent>,
    inspectable: bool,
    /// Enabled extensions by id with the data stores (profiles) they run in, and their parsed form once WebKit has read them.
    wanted: HashMap<String, Vec<String>>,
    /// Extensions whose folder has the polyfill's `KEEPALIVE_PAGE` (store installs).
    keep_alive: std::collections::HashSet<String>,
    parsed: HashMap<String, Retained<WKWebExtension>>,
    /// One controller per website data store, so extension storage stays per profile.
    profiles: HashMap<String, Profile>,
    tabs: Vec<Retained<NxExtTab>>,
    active: Option<String>,
    /// Pending prompts with the profile and extension they are for.
    prompts: HashMap<u64, (String, String, String, Prompt)>,
    next_prompt: u64,
    /// `tabs.create` and `windows.create` replies waiting for the UI to open a tab at that URL.
    pending_tabs: Vec<Pending>,
    /// Pages the polyfill's `sidePanel.open` asked for (`PANEL_REQUEST`): the UI docks them, and they aren't tabs.
    // shortcut: kept until quit, one short URL per page asked for; prune on close if extensions vary them a lot.
    panels: std::collections::HashSet<String>,
    /// Where the last clicked action button sits, in window points from the top left: x, y, width, height.
    anchor: [f64; 4],
    /// UI delegate of the open popup's page; WebKit holds delegates weakly.
    popup_ui: Option<Retained<NxPopupUI>>,
    /// The popup shown on the last click before WebKit asked for it; see `presentPopupForAction`.
    early_popup: Option<Retained<WKWebExtensionAction>>,
    /// Action icons written out for the UI, by extension, profile and tab; cleared when the action changes.
    icons: HashMap<(String, String, Option<String>), Option<PathBuf>>,
    /// Prints each new extension error to stderr; the extensions panel only shows the first, truncated.
    _errors_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    /// Requests the user denied this run, as (store, extension, request text): asked again, they're denied quietly.
    denied: std::collections::HashSet<(String, String, String)>,
    /// Why an extension couldn't be read or started, by id; shown on its row instead of looking installed.
    failures: HashMap<String, String>,
}

#[derive(Clone)]
pub struct Extensions(Rc<RefCell<State>>);

impl Extensions {
    pub fn new(events: Sender<EngineEvent>) -> Self {
        let shared = Rc::new(RefCell::new(State {
            events,
            inspectable: true,
            wanted: HashMap::new(),
            keep_alive: Default::default(),
            parsed: HashMap::new(),
            profiles: HashMap::new(),
            tabs: Vec::new(),
            active: None,
            prompts: HashMap::new(),
            next_prompt: 1,
            pending_tabs: Vec::new(),
            panels: Default::default(),
            anchor: [0.0; 4],
            popup_ui: None,
            early_popup: None,
            icons: HashMap::new(),
            _errors_observer: observe_errors(),
            failures: HashMap::new(),
            denied: std::collections::HashSet::new(),
        }));
        CURRENT.with(|current| *current.borrow_mut() = Rc::downgrade(&shared));
        Self(shared)
    }

    pub fn set_inspectable(&self, inspectable: bool) {
        self.0.borrow_mut().inspectable = inspectable;
        let contexts = self.all_contexts();
        for context in contexts {
            unsafe { context.setInspectable(inspectable) };
        }
    }

    /// The controller every page view in this data store is attached to; created on first use.
    pub fn controller(&self, store: &WKWebsiteDataStore, store_id: &str, mtm: MainThreadMarker) -> Option<Retained<WKWebExtensionController>> {
        if let Some(profile) = self.0.borrow().profiles.get(store_id) {
            return Some(profile.controller.clone());
        }
        let uuid = objc2_foundation::NSUUID::from_string(&NSString::from_str(store_id))?;
        let controller = unsafe {
            let configuration = WKWebExtensionControllerConfiguration::configurationWithIdentifier(&uuid, mtm);
            configuration.setDefaultWebsiteDataStore(Some(store));
            // These are Chrome Web Store builds, which pick their code path from the user agent: without
            // " Chrome/" Bitwarden takes its Safari path, which needs its native app and spins forever.
            let pages = configuration.webViewConfiguration();
            pages.setApplicationNameForUserAgent(Some(&NSString::from_str(&format!("Chrome/131.0.0.0 {}", crate::webkit::safari_ua_suffix()))));
            configuration.setWebViewConfiguration(Some(&pages));
            WKWebExtensionController::initWithConfiguration(WKWebExtensionController::alloc(mtm), &configuration)
        };
        let weak = Rc::downgrade(&self.0);
        let delegate = NxExtDelegate::new(mtm, Ivars { shared: weak.clone(), store: store_id.to_string() });
        let window = NxExtWindow::new(mtm, WindowIvars { shared: weak, store: store_id.to_string(), opened: None });
        unsafe {
            controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            controller.didOpenWindow(ProtocolObject::from_ref(&*window));
            controller.didFocusWindow(Some(ProtocolObject::from_ref(&*window)));
        }
        self.0.borrow_mut().profiles.insert(
            store_id.to_string(),
            Profile { controller: controller.clone(), _delegate: delegate, window, opened_windows: Vec::new(), contexts: HashMap::new(), keepalive: HashMap::new() },
        );
        let ids = self.0.borrow().parsed.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            load_context(&self.0, store_id, &id);
        }
        Some(controller)
    }

    /// Reads the extension at `path` and runs it in every profile; replaces a loaded copy.
    /// Starts the extension in the given data stores only; other profiles never see it.
    pub fn load(&self, id: &str, path: &Path, stores: Vec<String>) {
        self.unload(id);
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        self.0.borrow_mut().wanted.insert(id.to_string(), stores);
        if path.join(KEEPALIVE_PAGE).is_file() {
            self.0.borrow_mut().keep_alive.insert(id.to_string());
        }
        let Some(url) = NSURL::from_directory_path(path) else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let id = id.to_string();
        let block = RcBlock::new(move |extension: *mut WKWebExtension, error: *mut NSError| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let events = shared.borrow().events.clone();
            // Disabled or replaced while WebKit was still reading it.
            if !shared.borrow().wanted.contains_key(&id) {
                return;
            }
            if let Some(extension) = unsafe { Retained::retain(extension) } {
                let patterns = connectable_patterns(&extension);
                shared.borrow_mut().failures.remove(&id);
                shared.borrow_mut().parsed.insert(id.clone(), extension);
                let stores = shared.borrow().profiles.keys().cloned().collect::<Vec<_>>();
                for store in stores {
                    load_context(&shared, &store, &id);
                }
                // Pages made before it loaded (restored tabs at launch) get its `chrome.runtime` too.
                let views = shared.borrow().tabs.iter().filter_map(|tab| tab.view()).collect::<Vec<_>>();
                for view in views {
                    crate::webkit::add_connectable_script(&view, &patterns, mtm);
                }
            } else if !error.is_null() {
                let message = error_text(unsafe { &*error });
                eprintln!("extension {id} failed to load: {message}");
                shared.borrow_mut().failures.insert(id.clone(), format!("Couldn't be read: {message}"));
            }
            let _ = events.send(EngineEvent::ExtensionChanged { id: id.clone() });
        });
        unsafe { WKWebExtension::extensionWithResourceBaseURL_completionHandler(&url, &block, mtm) };
    }

    pub fn unload(&self, id: &str) {
        let removed = {
            let mut state = self.0.borrow_mut();
            state.wanted.remove(id);
            state.parsed.remove(id);
            state.failures.remove(id);
            state.keep_alive.remove(id);
            state.icons.retain(|(icon_id, ..), _| icon_id != id);
            state
                .profiles
                .values_mut()
                .filter_map(|profile| {
                    profile.keepalive.remove(id);
                    Some((profile.controller.clone(), profile.contexts.remove(id)?))
                })
                .collect::<Vec<_>>()
        };
        for (controller, context) in removed {
            let _ = unsafe { controller.unloadExtensionContext_error(&context) };
        }
    }

    /// Parse and runtime errors for an extension, newest last.
    pub fn errors(&self, id: &str) -> Vec<String> {
        let (extension, contexts) = {
            let state = self.0.borrow();
            let contexts = state.profiles.values().filter_map(|profile| profile.contexts.get(id).cloned()).collect::<Vec<_>>();
            (state.parsed.get(id).cloned(), contexts)
        };
        let mut errors = extension.map(|extension| unsafe { extension.errors() }.to_vec()).unwrap_or_default();
        for context in contexts {
            errors.extend(unsafe { context.errors() }.to_vec());
        }
        let failure = self.0.borrow().failures.get(id).cloned();
        let mut messages = failure.into_iter().chain(errors.iter().map(|error| error_text(error))).collect::<Vec<_>>();
        messages.dedup();
        messages
    }

    /// Deletes what the extension kept in this profile: its `chrome.storage`, its pages' site data
    /// (IndexedDB, localStorage, caches) and the permissions the user granted it when asked.
    pub fn remove_data(&self, id: &str, store_id: &str) {
        NSUserDefaults::standardUserDefaults().removeObjectForKey(&grants_key(store_id, id));
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        // shortcut: a profile no page has opened this run has no controller, so its data stays; create one here if that bites.
        let Some(controller) = self.0.borrow().profiles.get(store_id).map(|profile| profile.controller.clone()) else {
            return;
        };
        let types = unsafe { [WKWebExtensionDataTypeLocal, WKWebExtensionDataTypeSession, WKWebExtensionDataTypeSynchronized] };
        let types = NSSet::from_slice(&types.into_iter().flatten().collect::<Vec<_>>());
        let (wanted, target, kinds) = (id.to_string(), controller.clone(), types.clone());
        let block = RcBlock::new(move |records: NonNull<NSArray<WKWebExtensionDataRecord>>| {
            let records = unsafe { records.as_ref() }.iter().filter(|record| unsafe { record.uniqueIdentifier() }.to_string() == wanted).collect::<Vec<_>>();
            if !records.is_empty() {
                unsafe { target.removeDataOfTypes_fromDataRecords_completionHandler(&kinds, &NSArray::from_retained_slice(&records), &RcBlock::new(|| {})) };
            }
        });
        unsafe { controller.fetchDataRecordsOfTypes_completionHandler(&types, &block) };

        // Extension pages store site data under their `webkit-extension://<id>` origin, named by that host.
        let Some(store) = (unsafe { controller.configuration().defaultWebsiteDataStore() }) else {
            return;
        };
        let (wanted, target, kinds) = (id.to_string(), store.clone(), unsafe { WKWebsiteDataStore::allWebsiteDataTypes(mtm) });
        let block = RcBlock::new(move |records: NonNull<NSArray<WKWebsiteDataRecord>>| {
            let records = unsafe { records.as_ref() }.iter().filter(|record| unsafe { record.displayName() }.to_string().eq_ignore_ascii_case(&wanted)).collect::<Vec<_>>();
            if !records.is_empty() {
                unsafe { target.removeDataOfTypes_forDataRecords_completionHandler(&kinds, &NSArray::from_retained_slice(&records), &RcBlock::new(|| {})) };
            }
        });
        unsafe { store.fetchDataRecordsOfTypes_completionHandler(&WKWebsiteDataStore::allWebsiteDataTypes(mtm), &block) };
    }

    /// Match patterns of web pages that may message a loaded extension (manifest `externally_connectable.matches`).
    pub fn connectable_patterns(&self) -> Vec<String> {
        let extensions = self.0.borrow().parsed.values().cloned().collect::<Vec<_>>();
        extensions.iter().flat_map(|extension| connectable_patterns(extension)).collect()
    }

    pub fn is_loaded(&self, id: &str) -> bool {
        self.0.borrow().parsed.contains_key(id)
    }

    /// The options page URL, once the extension has loaded in this profile.
    pub fn options_url(&self, id: &str, store_id: &str) -> Option<String> {
        let context = self.context(id, store_id)?;
        unsafe { context.optionsPageURL() }.and_then(|url| url.absoluteString()).map(|url| url.to_string())
    }

    /// Clicks the toolbar button at `anchor`: WebKit fires `action.onClicked`, or the popup opens below the button.
    /// False when there was nothing to click on: `onClicked` needs a page, and built-in pages aren't tabs to
    /// extensions (WebKit would pass no tab, where Chrome always passes one; Claude's handler throws on that).
    pub fn perform_action(&self, id: &str, store_id: &str, tab_id: Option<&str>, anchor: [f64; 4]) -> bool {
        let Some(context) = self.context(id, store_id) else {
            return true;
        };
        let tab = tab_id.and_then(|tab_id| self.tab(tab_id)).map(ProtocolObject::from_retained);
        if tab.is_none() && unsafe { context.actionForTab(None) }.is_none_or(|action| !unsafe { action.presentsPopup() }) {
            return false;
        }
        self.0.borrow_mut().anchor = anchor;
        unsafe { context.performActionForTab(tab.as_deref()) };
        // WebKit loads the popup but may never call `presentPopupForAction` (Bitwarden's never comes), so show it now.
        if let Some(action) = unsafe { context.actionForTab(tab.as_deref()) }.filter(|action| unsafe { action.presentsPopup() }) {
            if present_popup(&self.0, &action, &context) {
                self.0.borrow_mut().early_popup = Some(action);
            }
        }
        true
    }

    /// The extension's action as it stands for that tab, or its default one.
    fn action(&self, id: &str, store_id: &str, tab_id: Option<&str>) -> Option<Retained<WKWebExtensionAction>> {
        let context = self.context(id, store_id)?;
        let tab = tab_id.and_then(|tab_id| self.tab(tab_id));
        unsafe { context.actionForTab(tab.as_deref().map(ProtocolObject::from_ref)) }
    }

    pub fn badge(&self, id: &str, store_id: &str, tab_id: Option<&str>) -> String {
        self.action(id, store_id, tab_id).map(|action| unsafe { action.badgeText() }.to_string()).unwrap_or_default()
    }

    /// The button's tooltip: `action.setTitle`, else the manifest's `default_title`, else the extension's name.
    pub fn action_label(&self, id: &str, store_id: &str, tab_id: Option<&str>) -> String {
        self.action(id, store_id, tab_id).map(|action| unsafe { action.label() }.to_string()).unwrap_or_default()
    }

    /// The extension's own items for its button's right-click menu (`contextMenus` with `contexts: ["action"]`);
    /// WebKit runs a picked one.
    pub fn action_menu(&self, id: &str, store_id: &str, tab_id: Option<&str>) -> Vec<Retained<NSMenuItem>> {
        self.action(id, store_id, tab_id).map(|action| unsafe { action.menuItems() }.to_vec()).unwrap_or_default()
    }

    /// The action's icon as WebKit has it now (`action.setIcon`, else the manifest's), as a PNG file the UI can show.
    pub fn action_icon(&self, id: &str, store_id: &str, tab_id: Option<&str>) -> Option<PathBuf> {
        let key = (id.to_string(), store_id.to_string(), tab_id.map(str::to_string));
        if let Some(path) = self.0.borrow().icons.get(&key) {
            return path.clone();
        }
        let context = self.context(id, store_id)?;
        let tab = tab_id.and_then(|tab_id| self.tab(tab_id));
        let image = unsafe { context.actionForTab(tab.as_deref().map(ProtocolObject::from_ref)) }.and_then(|action| unsafe { action.iconForSize(NSSize::new(32., 32.)) });
        let path = image.and_then(|image| icon_file(&image));
        self.0.borrow_mut().icons.insert(key, path.clone());
        path
    }

    /// False while the extension has turned its button off (`action.disable`).
    pub fn action_enabled(&self, id: &str, store_id: &str, tab_id: Option<&str>) -> bool {
        self.action(id, store_id, tab_id).is_none_or(|action| unsafe { action.isEnabled() })
    }

    /// The page an extension running in this profile puts in place of the new tab page (`chrome_url_overrides.newtab`).
    pub fn new_tab_override(&self, store_id: &str) -> Option<String> {
        let mut contexts = self.0.borrow().profiles.get(store_id)?.contexts.iter().map(|(id, context)| (id.clone(), context.clone())).collect::<Vec<_>>();
        // shortcut: the first by id wins where Chrome takes the latest installed; track install order if two collide.
        contexts.sort_by(|a, b| a.0.cmp(&b.0));
        contexts.iter().find_map(|(_, context)| url_string(unsafe { context.overrideNewTabPageURL() }))
    }

    /// Answers an `EngineEvent::ExtensionQuery` with the JSON the polyfill reads, or an error it throws.
    pub fn answer_query(&self, query: u64, answer: Result<String, String>) {
        let Some(reply) = NATIVE_REPLIES.with_borrow_mut(|replies| replies.remove(&query)) else {
            return;
        };
        match answer.map(|json| from_json(json.as_bytes())) {
            Ok(Some(answer)) => reply.call((Retained::as_ptr(&answer) as *mut _, std::ptr::null_mut())),
            Ok(None) => reply_error(&reply, "NxBrowser gave an unreadable answer."),
            Err(error) => reply_error(&reply, &error),
        }
    }

    pub fn answer_prompt(&self, prompt: u64, allow: bool) {
        let Some((store, id, request, prompt)) = self.0.borrow_mut().prompts.remove(&prompt) else {
            return;
        };
        if !allow {
            self.0.borrow_mut().denied.insert((store.clone(), id.clone(), request));
        }
        let none = std::ptr::null_mut();
        let granted = match prompt {
            Prompt::Permissions(reply, asked) => {
                let set = if allow { asked } else { NSSet::new() };
                reply.call((NonNull::from(&*set), none));
                set.iter().map(|permission| format!("p:{permission}")).collect::<Vec<_>>()
            }
            Prompt::Urls(reply, asked) => {
                let set = if allow { asked } else { NSSet::new() };
                reply.call((NonNull::from(&*set), none));
                set.iter().filter_map(|url| url.absoluteString()).map(|url| format!("u:{url}")).collect()
            }
            Prompt::Patterns(reply, asked) => {
                let set = if allow { asked } else { NSSet::new() };
                reply.call((NonNull::from(&*set), none));
                set.iter().map(|pattern| format!("m:{}", unsafe { pattern.string() })).collect()
            }
        };
        if !granted.is_empty() {
            let mut saved = saved_grants(&store, &id);
            saved.extend(granted);
            saved.sort();
            saved.dedup();
            save_grants(&store, &id, &saved);
        }
    }

    /// Configuration for a `webkit-extension://` page, so it runs as part of its extension.
    pub fn page_configuration(&self, url: &str, store_id: &str) -> Option<Retained<WKWebViewConfiguration>> {
        let id = url.strip_prefix(SCHEME)?.split('/').next()?;
        unsafe { self.context(id, store_id)?.webViewConfiguration() }
    }

    /// A tab came to life, or a suspended one woke up. Extension pages in tabs are tabs too, as in
    /// Chrome: Phantom's connect window only gets its request when its port's `sender.tab` is set.
    pub fn opened(&self, tab_id: &str, store_id: &str, url: &str, view: &WKWebView, mtm: MainThreadMarker) {
        if let Some(tab) = self.tab(tab_id) {
            *tab.ivars().view.borrow_mut() = Some(view.retain());
            self.handle().changed(tab_id);
            return;
        }
        // Side panels aren't tabs in Chrome: Kluff only trusts its panel's messages when `sender.tab` is unset.
        if self.is_side_panel(url, store_id) {
            self.panel_shown(url);
            return;
        }
        let (pending, controller) = {
            let mut state = self.0.borrow_mut();
            // The UI may rewrite the URL (https-only, a trailing slash), so fall back to the oldest request.
            // shortcut: a tab the user opens while a `tabs.create` or `windows.create` is pending answers it (and joins that window); tag requests if that bites.
            let index = state.pending_tabs.iter().position(|pending| pending.url == url).or((!state.pending_tabs.is_empty()).then_some(0));
            let pending = index.map(|index| state.pending_tabs.remove(index));
            (pending, state.profiles.get(store_id).map(|profile| profile.controller.clone()))
        };
        let tab = NxExtTab::new(
            mtm,
            TabIvars {
                shared: Rc::downgrade(&self.0),
                store: store_id.to_string(),
                tab_id: tab_id.to_string(),
                window: pending.as_ref().and_then(|pending| pending.window.clone()),
                view: RefCell::new(Some(view.retain())),
                parked: RefCell::new((None, None)),
            },
        );
        self.0.borrow_mut().tabs.push(tab.clone());
        if let Some(controller) = controller {
            unsafe { controller.didOpenTab(ProtocolObject::from_ref(&*tab)) };
        }
        if let Some(pending) = pending {
            answer(pending, Some(&tab));
        }
    }

    /// The tab dropped its page to save memory; extensions keep seeing it, with its last URL and title.
    pub fn suspended(&self, tab_id: &str) {
        if let Some(tab) = self.tab(tab_id) {
            if let Some(view) = tab.ivars().view.borrow_mut().take() {
                *tab.ivars().parked.borrow_mut() = (unsafe { view.URL() }, unsafe { view.title() });
            }
        }
    }

    /// A tab closed; an extension's window closes with its last page, as in Chrome (`windows.onRemoved`).
    pub fn closed(&self, tab_id: &str) {
        let (tab, controller, emptied) = {
            let mut state = self.0.borrow_mut();
            if state.active.as_deref() == Some(tab_id) {
                state.active = None;
            }
            state.icons.retain(|(.., tab), _| tab.as_deref() != Some(tab_id));
            let Some(tab) = state.tabs.iter().position(|tab| tab.ivars().tab_id == tab_id).map(|index| state.tabs.remove(index)) else {
                return;
            };
            let emptied = tab.ivars().window.clone().filter(|window| {
                let window = Some(&**window);
                !state.tabs.iter().any(|other| same_window(other.ivars().window.as_deref(), window))
                    && !state.pending_tabs.iter().any(|pending| same_window(pending.window.as_deref(), window))
            });
            let controller = state.profiles.get_mut(&tab.ivars().store).map(|profile| {
                if let Some(window) = &emptied {
                    profile.opened_windows.retain(|opened| !std::ptr::eq(&**opened, &**window));
                }
                profile.controller.clone()
            });
            (tab, controller, emptied)
        };
        let Some(controller) = controller else {
            return;
        };
        unsafe { controller.didCloseTab_windowIsClosing(ProtocolObject::from_ref(&*tab), emptied.is_some()) };
        if let Some(window) = emptied {
            unsafe { controller.didCloseWindow(ProtocolObject::from_ref(&*window)) };
        }
    }

    pub fn activated(&self, tab_id: &str) {
        let Some(tab) = self.tab(tab_id) else {
            return;
        };
        let previous = {
            let mut state = self.0.borrow_mut();
            let previous = state.active.replace(tab_id.to_string());
            if previous.as_deref() == Some(tab_id) {
                return;
            }
            previous
        };
        let previous = previous.and_then(|id| self.tab(&id));
        if let Some(controller) = self.tab_controller(&tab) {
            unsafe { controller.didActivateTab_previousActiveTab(ProtocolObject::from_ref(&*tab), previous.as_deref().map(ProtocolObject::from_ref)) };
        }
    }

    /// A side panel at `url` opened or came forward: answers the `tabs.create` (`sidePanel.open`) that asked for it
    /// with no tab, as side panels aren't tabs. One already open never reaches `opened`, and an unanswered request
    /// would claim the next tab the user opens.
    pub fn panel_shown(&self, url: &str) {
        let pending = {
            let mut state = self.0.borrow_mut();
            let index = state.pending_tabs.iter().position(|pending| pending.url == url);
            index.map(|index| state.pending_tabs.remove(index))
        };
        if let Some(pending) = pending {
            answer(pending, None);
        }
    }

    /// The extension whose `sidePanel.open` asked for this page, if one did.
    pub fn panel_owner(&self, url: &str) -> Option<String> {
        if !self.0.borrow().panels.contains(url) {
            return None;
        }
        url.strip_prefix(SCHEME)?.split('/').next().map(str::to_string)
    }

    fn is_side_panel(&self, url: &str, store_id: &str) -> bool {
        if self.0.borrow().panels.contains(url) {
            return true;
        }
        let Some(context) = url.strip_prefix(SCHEME).and_then(|rest| rest.split('/').next()).and_then(|id| self.context(id, store_id)) else {
            return false;
        };
        let manifest = unsafe { context.webExtension().manifest() };
        let value: Option<Retained<AnyObject>> = unsafe { msg_send![&*manifest, valueForKeyPath: &*NSString::from_str("side_panel.default_path")] };
        let Some(path) = value.and_then(|value| value.downcast::<NSString>().ok()) else {
            return false;
        };
        url_string(NSURL::URLWithString_relativeToURL(&path, Some(&*unsafe { context.baseURL() }))).as_deref() == Some(url)
    }

    fn context(&self, id: &str, store_id: &str) -> Option<Retained<WKWebExtensionContext>> {
        self.0.borrow().profiles.get(store_id)?.contexts.get(id).cloned()
    }

    fn all_contexts(&self) -> Vec<Retained<WKWebExtensionContext>> {
        self.0.borrow().profiles.values().flat_map(|profile| profile.contexts.values().cloned()).collect()
    }

    fn tab(&self, tab_id: &str) -> Option<Retained<NxExtTab>> {
        self.0.borrow().tabs.iter().find(|tab| tab.ivars().tab_id == tab_id).cloned()
    }

    fn tab_controller(&self, tab: &NxExtTab) -> Option<Retained<WKWebExtensionController>> {
        self.0.borrow().profiles.get(&tab.ivars().store).map(|profile| profile.controller.clone())
    }

    pub fn handle(&self) -> TabNotifier {
        TabNotifier(Rc::downgrade(&self.0))
    }
}

/// Lets page delegates report URL, title and loading changes without owning the engine.
#[derive(Clone)]
pub struct TabNotifier(Weak<RefCell<State>>);

impl TabNotifier {
    pub fn changed(&self, tab_id: &str) {
        let Some(shared) = self.0.upgrade() else {
            return;
        };
        let found = {
            let state = shared.borrow();
            state.tabs.iter().find(|tab| tab.ivars().tab_id == tab_id).cloned().and_then(|tab| {
                let controller = state.profiles.get(&tab.ivars().store)?.controller.clone();
                Some((tab, controller))
            })
        };
        if let Some((tab, controller)) = found {
            let changed = WKWebExtensionTabChangedProperties::URL
                | WKWebExtensionTabChangedProperties::Title
                | WKWebExtensionTabChangedProperties::Loading
                | WKWebExtensionTabChangedProperties::Muted;
            unsafe { controller.didChangeTabProperties_forTab(changed, ProtocolObject::from_ref(&*tab)) };
        }
    }
}

thread_local! {
    /// The engine's extension state, for AppKit key hooks that have no engine reference.
    static CURRENT: RefCell<Weak<RefCell<State>>> = const { RefCell::new(Weak::new()) };
}

/// Runs the extension keyboard shortcut (manifest `commands`) for this key event, if there is one.
pub fn perform_command(event: &NSEvent) -> bool {
    let Some(shared) = CURRENT.with(|current| current.borrow().upgrade()) else {
        return false;
    };
    let contexts = {
        let state = shared.borrow();
        let store = state.active.as_ref().and_then(|active| state.tabs.iter().find(|tab| &tab.ivars().tab_id == active)).map(|tab| tab.ivars().store.clone());
        state.profiles.iter().filter(|(id, _)| store.as_ref().is_none_or(|store| store == *id)).flat_map(|(_, profile)| profile.contexts.values().cloned()).collect::<Vec<_>>()
    };
    contexts.iter().any(|context| unsafe { context.performCommandForEvent(event) })
}

/// Makes a context for a parsed extension in one profile, grants what its manifest asks for
/// (installing it is the user's consent) and starts it.
fn load_context(shared: &Rc<RefCell<State>>, store_id: &str, id: &str) {
    let (extension, controller, inspectable) = {
        let state = shared.borrow();
        let (Some(extension), Some(profile)) = (state.parsed.get(id), state.profiles.get(store_id)) else {
            return;
        };
        if profile.contexts.contains_key(id) || !state.wanted.get(id).is_some_and(|stores| stores.iter().any(|store| store == store_id)) {
            return;
        }
        (extension.clone(), profile.controller.clone(), state.inspectable)
    };
    let context = unsafe { WKWebExtensionContext::contextForExtension(&extension) };
    unsafe {
        context.setUniqueIdentifier(&NSString::from_str(id));
        if let Some(base) = NSURL::URLWithString(&NSString::from_str(&format!("{SCHEME}{id}/"))) {
            context.setBaseURL(&base);
        }
        context.setInspectable(inspectable);
        for permission in extension.requestedPermissions().iter() {
            context.setPermissionStatus_forPermission(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &permission);
        }
        for pattern in extension.allRequestedMatchPatterns().iter() {
            context.setPermissionStatus_forMatchPattern(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &pattern);
        }
        // WebKit leaves keeping the user's answers to optional-permission prompts to the app.
        let granted = WKWebExtensionContextPermissionStatus::GrantedExplicitly;
        for grant in saved_grants(store_id, id) {
            match grant.split_once(':') {
                Some(("p", permission)) => context.setPermissionStatus_forPermission(granted, &NSString::from_str(permission)),
                Some(("u", url)) => {
                    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
                        context.setPermissionStatus_forURL(granted, &url);
                    }
                }
                Some(("m", pattern)) => {
                    if let Some(pattern) = MainThreadMarker::new().and_then(|mtm| WKWebExtensionMatchPattern::matchPatternWithString(&NSString::from_str(pattern), mtm)) {
                        context.setPermissionStatus_forMatchPattern(granted, &pattern);
                    }
                }
                _ => {}
            }
        }
    }
    if let Err(error) = unsafe { controller.loadExtensionContext_error(&context) } {
        let message = error_text(&error);
        eprintln!("extension {id} did not start: {message}");
        shared.borrow_mut().failures.insert(id.to_string(), format!("Couldn't start: {message}"));
        let _ = shared.borrow().events.send(EngineEvent::ExtensionChanged { id: id.to_string() });
        return;
    }
    // Borrow released first: creating the page calls into WebKit, which may call back into the delegate.
    let keep = shared.borrow().keep_alive.contains(id);
    let keepalive = keep.then(|| keepalive_page(&context, id)).flatten();
    if let Some(profile) = shared.borrow_mut().profiles.get_mut(store_id) {
        profile.contexts.insert(id.to_string(), context);
        if let Some(view) = keepalive {
            profile.keepalive.insert(id.to_string(), view);
        }
    }
}

/// Pages that may message the extension: its manifest's `externally_connectable.matches`.
fn connectable_patterns(extension: &WKWebExtension) -> Vec<String> {
    let manifest = unsafe { extension.manifest() };
    let value: Option<Retained<AnyObject>> = unsafe { msg_send![&*manifest, valueForKeyPath: &*NSString::from_str("externally_connectable.matches")] };
    let Some(list) = value.and_then(|value| value.downcast::<NSArray>().ok()) else {
        return Vec::new();
    };
    list.iter().filter_map(|pattern| pattern.downcast::<NSString>().ok()).map(|pattern| pattern.to_string()).collect()
}

/// Written next to the polyfill by `browser_extensions::patch_missing_apis`.
const KEEPALIVE_PAGE: &str = "nx-keepalive.html";

/// Loads the extension's keep-alive page in a view no window shows. The polyfill in it holds a port
/// the background pings, so WebKit keeps the background loaded as Chrome does while pages use it.
fn keepalive_page(context: &WKWebExtensionContext, id: &str) -> Option<Retained<WKWebView>> {
    let mtm = MainThreadMarker::new()?;
    let url = NSURL::URLWithString(&NSString::from_str(&format!("{SCHEME}{id}/{KEEPALIVE_PAGE}")))?;
    let configuration = unsafe { context.webViewConfiguration() }?;
    let view = unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0)), &configuration) };
    unsafe { view.loadRequest(&NSURLRequest::requestWithURL(&url)) };
    Some(view)
}

fn grants_key(store: &str, id: &str) -> Retained<NSString> {
    NSString::from_str(&format!("NxExtensionGrants.{store}.{id}"))
}

/// Permissions the user allowed when prompted, as `p:`/`u:`/`m:` (permission, URL, match pattern) strings.
fn saved_grants(store: &str, id: &str) -> Vec<String> {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.stringArrayForKey(&grants_key(store, id)).map(|list| list.iter().map(|grant| grant.to_string()).collect()).unwrap_or_default()
}

fn save_grants(store: &str, id: &str, grants: &[String]) {
    let list = NSArray::from_retained_slice(&grants.iter().map(|grant| NSString::from_str(grant)).collect::<Vec<_>>());
    unsafe { NSUserDefaults::standardUserDefaults().setObject_forKey(Some(&list), &grants_key(store, id)) };
}

fn observe_errors() -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    // The last error printed per context. WebKit may cap or trim the list, so a count can't tell
    // what is new; everything after the last printed message is.
    let printed = RefCell::new(HashMap::<String, String>::new());
    let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
        let Some(context) = unsafe { notification.as_ref() }.object().and_then(|object| object.downcast::<WKWebExtensionContext>().ok()) else {
            return;
        };
        let id = context_id(&context);
        let errors = unsafe { context.errors() }.iter().map(|error| error_text(&error)).collect::<Vec<_>>();
        let mut printed = printed.borrow_mut();
        let start = printed.get(&id).and_then(|last| errors.iter().rposition(|error| error == last)).map_or(0, |index| index + 1);
        for error in &errors[start..] {
            eprintln!("extension {id} error: {error}");
        }
        if let Some(last) = errors.last() {
            printed.insert(id, last.clone());
        }
    });
    unsafe { NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(Some(WKWebExtensionContextErrorsDidUpdateNotification), None, None, &block) }
}

/// Shows the action's popup as a popover under the clicked button; WebKit sizes it to the page.
/// False when it can't be shown, so WebKit drops the popup instead of counting it as open.
fn present_popup(shared: &Rc<RefCell<State>>, action: &WKWebExtensionAction, context: &WKWebExtensionContext) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(content) = app.keyWindow().or_else(|| app.mainWindow()).or_else(|| app.windows().firstObject()).and_then(|window| window.contentView()) else {
        return false;
    };
    let (popover, view, own) = match (unsafe { action.popupPopover() }, unsafe { action.popupWebView() }) {
        (Some(popover), Some(view)) => (popover, view, false),
        // The extension cleared its popup right after `action.openPopup()` (Phantom does), so WebKit has no page left to give.
        _ => match manifest_popup(context, mtm) {
            Some((popover, view)) => (popover, view, true),
            None => return false,
        },
    };
    if popover.isShown() {
        return true;
    }
    let original = if own { None } else { unsafe { view.UIDelegate() } };
    let own_popover = own.then(|| popover.clone());
    let ui = NxPopupUI::new(mtm, PopupIvars { original, events: shared.borrow().events.clone(), action: action.retain(), own_popover });
    unsafe { view.setUIDelegate(Some(ProtocolObject::from_ref(&*ui))) };
    // WebKit only hears of its popover closing once; a popover shown again would close unnoticed.
    popover.setDelegate(Some(ProtocolObject::from_ref(&*ui)));
    let [x, y, w, h] = shared.borrow().anchor;
    shared.borrow_mut().popup_ui = Some(ui);
    // Beside its button in the rail along the window's left edge; else under it, or over it when it sits low.
    // shortcut: 64pt stands in for the UI's 50pt RAIL_W, which this crate can't see; pass the edge if the rail widens.
    let beside = x + w < 64.;
    let above = y > content.bounds().size.height / 2.;
    let (rect, edge) = if content.isFlipped() {
        (NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)), if above { NSRectEdge::MinY } else { NSRectEdge::MaxY })
    } else {
        (NSRect::new(NSPoint::new(x, content.bounds().size.height - y - h), NSSize::new(w, h)), if above { NSRectEdge::MaxY } else { NSRectEdge::MinY })
    };
    let edge = if beside { NSRectEdge::MaxX } else { edge };
    popover.showRelativeToRect_ofView_preferredEdge(rect, &content, edge);
    true
}

/// The popup page the manifest names, in a popover of our own.
fn manifest_popup(context: &WKWebExtensionContext, mtm: MainThreadMarker) -> Option<(Retained<NSPopover>, Retained<WKWebView>)> {
    let manifest = unsafe { context.webExtension().manifest() };
    let path = ["action.default_popup", "browser_action.default_popup"].into_iter().find_map(|key| {
        let value: Option<Retained<AnyObject>> = unsafe { msg_send![&*manifest, valueForKeyPath: &*NSString::from_str(key)] };
        value?.downcast::<NSString>().ok().filter(|path| path.length() > 0)
    })?;
    let url = NSURL::URLWithString_relativeToURL(&path, Some(&*unsafe { context.baseURL() }))?;
    let configuration = unsafe { context.webViewConfiguration() }?;
    // shortcut: a fixed size where WebKit sizes its own popover to the page; measure the page if a popup looks cramped.
    let size = NSSize::new(360.0, 600.0);
    let view = unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), size), &configuration) };
    unsafe { view.loadRequest(&NSURLRequest::requestWithURL(&url)) };
    let controller = NSViewController::new(mtm);
    controller.setView(&view);
    let popover = NSPopover::new(mtm);
    popover.setBehavior(NSPopoverBehavior::Semitransient);
    popover.setContentViewController(Some(&controller));
    popover.setContentSize(size);
    Some((popover, view))
}

/// WebKit hands back `WKNSError`s that forward `NSError` methods, which objc2's debug method check rejects.
fn error_text(error: &NSError) -> String {
    let text: Option<Retained<NSString>> = unsafe { msg_send![error, performSelector: objc2::sel!(localizedDescription)] };
    text.map(|text| text.to_string()).unwrap_or_default()
}

fn send(shared: &Weak<RefCell<State>>, event: EngineEvent) {
    if let Some(shared) = shared.upgrade() {
        let _ = shared.borrow().events.send(event);
    }
}

fn url_string(url: Option<Retained<NSURL>>) -> Option<String> {
    url.and_then(|url| url.absoluteString()).map(|url| url.to_string())
}

fn window_of(shared: &Weak<RefCell<State>>, store: &str) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
    let window = shared.upgrade()?.borrow().profiles.get(store)?.window.clone();
    Some(ProtocolObject::from_retained(window))
}

/// The tabs in an extension's `window`, or in the browser window for None, in the order they opened.
fn window_tabs(shared: &Weak<RefCell<State>>, store: &str, window: Option<&NxExtWindow>) -> Vec<Retained<NxExtTab>> {
    let Some(shared) = shared.upgrade() else {
        return Vec::new();
    };
    let state = shared.borrow();
    state.tabs.iter().filter(|tab| tab.ivars().store == store && same_window(tab.ivars().window.as_deref(), window)).cloned().collect()
}

fn same_window(a: Option<&NxExtWindow>, b: Option<&NxExtWindow>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => std::ptr::eq(a, b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// Answers the extension call a page was opened for; `tab` is None for a page extensions don't see as a tab.
fn answer(pending: Pending, tab: Option<&NxExtTab>) {
    match pending.reply {
        Reply::Tab(reply) => {
            let tab = tab.map_or(std::ptr::null_mut(), |tab| ProtocolObject::<dyn WKWebExtensionTab>::from_ref(tab) as *const _ as *mut _);
            reply.call((tab, std::ptr::null_mut()));
        }
        Reply::Window(reply) => {
            let window = pending.window.as_deref().map_or(std::ptr::null_mut(), |window| ProtocolObject::<dyn WKWebExtensionWindow>::from_ref(window) as *const _ as *mut _);
            reply.call((window, std::ptr::null_mut()));
        }
        Reply::Nothing => {}
    }
}

/// The browser window's frame and its screen's, in screen points; extensions place their popups by them.
fn browser_frame() -> (NSRect, NSRect) {
    let window = MainThreadMarker::new().and_then(|mtm| {
        let app = NSApplication::sharedApplication(mtm);
        app.keyWindow().or_else(|| app.mainWindow()).or_else(|| app.windows().firstObject())
    });
    let Some(window) = window else {
        return (NSRect::ZERO, NSRect::ZERO);
    };
    (window.frame(), window.screen().map_or(NSRect::ZERO, |screen| screen.frame()))
}

fn fail(reply: &DynBlock<dyn Fn(*mut NSError)>) {
    let error = NSError::new(1, &NSString::from_str("NxBrowser"));
    reply.call((Retained::as_ptr(&error) as *mut _,));
}

fn context_id(context: &WKWebExtensionContext) -> String {
    unsafe { context.uniqueIdentifier() }.to_string()
}

fn queue_prompt(shared: &Weak<RefCell<State>>, store: &str, context: &WKWebExtensionContext, request: String, prompt: Prompt) {
    let Some(state) = shared.upgrade() else {
        return;
    };
    let mut state = state.borrow_mut();
    if state.denied.contains(&(store.to_string(), context_id(context), request.clone())) {
        drop(state);
        return prompt.deny();
    }
    let key = state.next_prompt;
    state.next_prompt += 1;
    state.prompts.insert(key, (store.to_string(), context_id(context), request.clone(), prompt));
    let _ = state.events.send(EngineEvent::ExtensionPrompt { prompt: key, id: context_id(context), request });
}

pub struct Ivars {
    shared: Weak<RefCell<State>>,
    store: String,
}

pub struct WindowIvars {
    shared: Weak<RefCell<State>>,
    store: String,
    /// The type `windows.create` asked for; None for the browser window.
    opened: Option<WKWebExtensionWindowType>,
}

type Parked = (Option<Retained<NSURL>>, Option<Retained<NSString>>);

pub struct TabIvars {
    shared: Weak<RefCell<State>>,
    store: String,
    tab_id: String,
    /// The `windows.create` window the tab opened in; None for the browser window.
    window: Option<Retained<NxExtWindow>>,
    /// None while the tab is suspended.
    view: RefCell<Option<Retained<WKWebView>>>,
    /// URL and title from before the tab was suspended.
    parked: RefCell<Parked>,
}

fn done(reply: &DynBlock<dyn Fn(*mut NSError)>) {
    reply.call((std::ptr::null_mut(),));
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxExtTab"]
    #[ivars = TabIvars]
    pub struct NxExtTab;

    unsafe impl NSObjectProtocol for NxExtTab {}

    unsafe impl WKWebExtensionTab for NxExtTab {
        #[unsafe(method_id(windowForWebExtensionContext:))]
        unsafe fn window_for(&self, _context: &WKWebExtensionContext) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
            match &self.ivars().window {
                Some(window) => Some(ProtocolObject::from_retained(window.clone())),
                None => window_of(&self.ivars().shared, &self.ivars().store),
            }
        }

        #[unsafe(method(indexInWindowForWebExtensionContext:))]
        unsafe fn index_in_window(&self, _context: &WKWebExtensionContext) -> usize {
            let tabs = window_tabs(&self.ivars().shared, &self.ivars().store, self.ivars().window.as_deref());
            tabs.iter().position(|tab| tab.ivars().tab_id == self.ivars().tab_id).unwrap_or(0)
        }

        #[unsafe(method_id(webViewForWebExtensionContext:))]
        unsafe fn web_view(&self, _context: &WKWebExtensionContext) -> Option<Retained<WKWebView>> {
            self.view()
        }

        #[unsafe(method_id(titleForWebExtensionContext:))]
        unsafe fn title(&self, _context: &WKWebExtensionContext) -> Option<Retained<NSString>> {
            match self.view() {
                Some(view) => unsafe { view.title() },
                None => self.ivars().parked.borrow().1.clone(),
            }
        }

        #[unsafe(method_id(urlForWebExtensionContext:))]
        unsafe fn url(&self, _context: &WKWebExtensionContext) -> Option<Retained<NSURL>> {
            match self.view() {
                Some(view) => unsafe { view.URL() },
                None => self.ivars().parked.borrow().0.clone(),
            }
        }

        #[unsafe(method(isLoadingCompleteForWebExtensionContext:))]
        unsafe fn loading_complete(&self, _context: &WKWebExtensionContext) -> bool {
            self.view().is_none_or(|view| !unsafe { view.isLoading() })
        }

        #[unsafe(method(isSelectedForWebExtensionContext:))]
        unsafe fn selected(&self, _context: &WKWebExtensionContext) -> bool {
            self.ivars().shared.upgrade().is_some_and(|state| state.borrow().active.as_deref() == Some(self.ivars().tab_id.as_str()))
        }

        #[unsafe(method(isMutedForWebExtensionContext:))]
        unsafe fn muted(&self, _context: &WKWebExtensionContext) -> bool {
            crate::webkit::tab_muted(&self.ivars().tab_id)
        }

        #[unsafe(method(setMuted:forWebExtensionContext:completionHandler:))]
        unsafe fn set_muted(&self, muted: bool, context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            crate::webkit::mute_tab(&self.ivars().tab_id, self.view().as_deref(), muted);
            TabNotifier(self.ivars().shared.clone()).changed(&self.ivars().tab_id);
            // Redraws the tab strip's speaker.
            send(&self.ivars().shared, EngineEvent::ExtensionChanged { id: context_id(context) });
            done(reply);
        }

        #[unsafe(method(zoomFactorForWebExtensionContext:))]
        unsafe fn zoom(&self, _context: &WKWebExtensionContext) -> f64 {
            self.view().map_or(1.0, |view| unsafe { view.pageZoom() })
        }

        // shortcut: page commands on a suspended tab do nothing; wake it first if extensions rely on them.
        #[unsafe(method(setZoomFactor:forWebExtensionContext:completionHandler:))]
        unsafe fn set_zoom(&self, zoom: f64, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(view) = self.view() {
                unsafe { view.setPageZoom(zoom) };
            }
            done(reply);
        }

        #[unsafe(method(loadURL:forWebExtensionContext:completionHandler:))]
        unsafe fn load_url(&self, url: &NSURL, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(view) = self.view() {
                unsafe { view.loadRequest(&NSURLRequest::requestWithURL(url)) };
            }
            done(reply);
        }

        #[unsafe(method(reloadFromOrigin:forWebExtensionContext:completionHandler:))]
        unsafe fn reload(&self, from_origin: bool, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(view) = self.view() {
                unsafe {
                    if from_origin {
                        view.reloadFromOrigin();
                    } else {
                        view.reload();
                    }
                }
            }
            done(reply);
        }

        #[unsafe(method(goBackForWebExtensionContext:completionHandler:))]
        unsafe fn go_back(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(view) = self.view() {
                unsafe { view.goBack() };
            }
            done(reply);
        }

        #[unsafe(method(goForwardForWebExtensionContext:completionHandler:))]
        unsafe fn go_forward(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(view) = self.view() {
                unsafe { view.goForward() };
            }
            done(reply);
        }

        // `tabs.captureVisibleTab`.
        #[unsafe(method(takeSnapshotUsingConfiguration:forWebExtensionContext:completionHandler:))]
        unsafe fn snapshot(&self, configuration: &WKSnapshotConfiguration, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSImage, *mut NSError)>) {
            match self.view() {
                Some(view) => unsafe { view.takeSnapshotWithConfiguration_completionHandler(Some(configuration), reply) },
                None => reply.call((std::ptr::null_mut(), std::ptr::null_mut())),
            }
        }

        // `tabs.detectLanguage`: the page's declared language, as Chrome falls back to when it can't tell from the text.
        #[unsafe(method(detectWebpageLocaleForWebExtensionContext:completionHandler:))]
        unsafe fn detect_locale(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSLocale, *mut NSError)>) {
            let Some(view) = self.view() else {
                return reply.call((std::ptr::null_mut(), std::ptr::null_mut()));
            };
            let reply = reply.copy();
            let block = RcBlock::new(move |value: *mut AnyObject, _error: *mut NSError| {
                let lang = unsafe { value.as_ref() }.and_then(|value| value.downcast_ref::<NSString>()).map(|lang| lang.to_string());
                let locale = lang.filter(|lang| !lang.trim().is_empty()).map(|lang| NSLocale::localeWithLocaleIdentifier(&NSString::from_str(lang.trim())));
                reply.call((locale.as_ref().map_or(std::ptr::null_mut(), |locale| Retained::as_ptr(locale) as *mut _), std::ptr::null_mut()));
            });
            unsafe { view.evaluateJavaScript_completionHandler(&NSString::from_str("document.documentElement.lang"), Some(&block)) };
        }

        #[unsafe(method(duplicateUsingConfiguration:forWebExtensionContext:completionHandler:))]
        unsafe fn duplicate(
            &self,
            _configuration: &WKWebExtensionTabConfiguration,
            _context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionTab>, *mut NSError)>,
        ) {
            let url = url_string(match self.view() {
                Some(view) => unsafe { view.URL() },
                None => self.ivars().parked.borrow().0.clone(),
            });
            let (Some(url), Some(shared)) = (url, self.ivars().shared.upgrade()) else {
                return reply.call((std::ptr::null_mut(), std::ptr::null_mut()));
            };
            shared.borrow_mut().pending_tabs.push(Pending { url: url.clone(), reply: Reply::Tab(reply.copy()), window: self.ivars().window.clone() });
            let _ = shared.borrow().events.send(EngineEvent::OpenInNewTab { url, from: Some(self.ivars().tab_id.clone()) });
        }

        // `tabs.update({ highlighted })`: one tab is selected at a time, so selecting one activates it.
        #[unsafe(method(setSelected:forWebExtensionContext:completionHandler:))]
        unsafe fn set_selected(&self, selected: bool, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if selected {
                send(&self.ivars().shared, EngineEvent::ActivateTab { tab_id: self.ivars().tab_id.clone() });
            }
            done(reply);
        }

        #[unsafe(method(activateForWebExtensionContext:completionHandler:))]
        unsafe fn activate(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            send(&self.ivars().shared, EngineEvent::ActivateTab { tab_id: self.ivars().tab_id.clone() });
            done(reply);
        }

        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        unsafe fn close(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            send(&self.ivars().shared, EngineEvent::CloseTab { tab_id: self.ivars().tab_id.clone() });
            done(reply);
        }

        // `activeTab`: clicking an extension's button grants it the current page.
        #[unsafe(method(shouldGrantPermissionsOnUserGestureForWebExtensionContext:))]
        unsafe fn grant_on_gesture(&self, _context: &WKWebExtensionContext) -> bool {
            true
        }
    }
);

impl NxExtTab {
    fn new(mtm: MainThreadMarker, ivars: TabIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }

    fn view(&self) -> Option<Retained<WKWebView>> {
        self.ivars().view.borrow().clone()
    }
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxExtWindow"]
    #[ivars = WindowIvars]
    pub struct NxExtWindow;

    unsafe impl NSObjectProtocol for NxExtWindow {}

    unsafe impl WKWebExtensionWindow for NxExtWindow {
        #[unsafe(method_id(tabsForWebExtensionContext:))]
        unsafe fn tabs(&self, _context: &WKWebExtensionContext) -> Retained<NSArray<ProtocolObject<dyn WKWebExtensionTab>>> {
            let tabs = self.own_tabs().into_iter().map(ProtocolObject::from_retained).collect::<Vec<_>>();
            NSArray::from_retained_slice(&tabs)
        }

        #[unsafe(method_id(activeTabForWebExtensionContext:))]
        unsafe fn active_tab(&self, _context: &WKWebExtensionContext) -> Option<Retained<ProtocolObject<dyn WKWebExtensionTab>>> {
            let active = self.ivars().shared.upgrade().and_then(|state| state.borrow().active.clone());
            let tabs = self.own_tabs();
            let tab = tabs.iter().find(|tab| Some(&tab.ivars().tab_id) == active.as_ref()).or(tabs.first());
            tab.map(|tab| ProtocolObject::from_retained(tab.clone()))
        }

        #[unsafe(method(windowTypeForWebExtensionContext:))]
        unsafe fn window_type(&self, _context: &WKWebExtensionContext) -> WKWebExtensionWindowType {
            self.ivars().opened.unwrap_or(WKWebExtensionWindowType::Normal)
        }

        // Pages of every window live in the browser window, so extension windows report its place on screen.
        #[unsafe(method(frameForWebExtensionContext:))]
        unsafe fn frame(&self, _context: &WKWebExtensionContext) -> NSRect {
            browser_frame().0
        }

        #[unsafe(method(screenFrameForWebExtensionContext:))]
        unsafe fn screen_frame(&self, _context: &WKWebExtensionContext) -> NSRect {
            browser_frame().1
        }

        // The browser lays out its windows itself; moving, resizing and minimizing requests are accepted and left alone.
        #[unsafe(method(setFrame:forWebExtensionContext:completionHandler:))]
        unsafe fn set_frame(&self, _frame: NSRect, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            done(reply);
        }

        #[unsafe(method(setWindowState:forWebExtensionContext:completionHandler:))]
        unsafe fn set_window_state(&self, _state: WKWebExtensionWindowState, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            done(reply);
        }

        // `windows.remove`: closes the pages of a window an extension opened; never the browser window.
        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        unsafe fn close(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if self.ivars().opened.is_none() {
                return fail(reply);
            }
            for tab in self.own_tabs() {
                send(&self.ivars().shared, EngineEvent::CloseTab { tab_id: tab.ivars().tab_id.clone() });
            }
            done(reply);
        }

        #[unsafe(method(windowStateForWebExtensionContext:))]
        unsafe fn window_state(&self, _context: &WKWebExtensionContext) -> WKWebExtensionWindowState {
            WKWebExtensionWindowState::Normal
        }

        #[unsafe(method(isPrivateForWebExtensionContext:))]
        unsafe fn private(&self, _context: &WKWebExtensionContext) -> bool {
            false
        }

        #[unsafe(method(focusForWebExtensionContext:completionHandler:))]
        unsafe fn focus(&self, _context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(tab) = self.ivars().opened.and_then(|_| self.own_tabs().into_iter().next()) {
                send(&self.ivars().shared, EngineEvent::ActivateTab { tab_id: tab.ivars().tab_id.clone() });
            }
            done(reply);
        }
    }
);

impl NxExtWindow {
    fn new(mtm: MainThreadMarker, ivars: WindowIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }

    fn own_tabs(&self) -> Vec<Retained<NxExtTab>> {
        window_tabs(&self.ivars().shared, &self.ivars().store, self.ivars().opened.map(|_| self))
    }
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxExtDelegate"]
    #[ivars = Ivars]
    struct NxExtDelegate;

    unsafe impl NSObjectProtocol for NxExtDelegate {}

    unsafe impl WKWebExtensionControllerDelegate for NxExtDelegate {
        #[unsafe(method_id(webExtensionController:openWindowsForExtensionContext:))]
        unsafe fn open_windows(&self, _controller: &WKWebExtensionController, _context: &WKWebExtensionContext) -> Retained<NSArray<ProtocolObject<dyn WKWebExtensionWindow>>> {
            let opened = self.ivars().shared.upgrade().and_then(|state| Some(state.borrow().profiles.get(&self.ivars().store)?.opened_windows.clone())).unwrap_or_default();
            let windows = window_of(&self.ivars().shared, &self.ivars().store).into_iter().chain(opened.into_iter().map(ProtocolObject::from_retained));
            NSArray::from_retained_slice(&windows.collect::<Vec<_>>())
        }

        // The window of the active tab: an extension's own window while one of its pages is showing.
        #[unsafe(method_id(webExtensionController:focusedWindowForExtensionContext:))]
        unsafe fn focused_window(&self, _controller: &WKWebExtensionController, _context: &WKWebExtensionContext) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
            let opened = self.ivars().shared.upgrade().and_then(|state| {
                let state = state.borrow();
                let active = state.active.as_ref()?;
                state.tabs.iter().find(|tab| &tab.ivars().tab_id == active)?.ivars().window.clone()
            });
            match opened {
                Some(window) => Some(ProtocolObject::from_retained(window)),
                None => window_of(&self.ivars().shared, &self.ivars().store),
            }
        }

        #[unsafe(method(webExtensionController:openNewTabUsingConfiguration:forExtensionContext:completionHandler:))]
        unsafe fn open_new_tab(
            &self,
            _controller: &WKWebExtensionController,
            configuration: &WKWebExtensionTabConfiguration,
            context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionTab>, *mut NSError)>,
        ) {
            let mut url = url_string(unsafe { configuration.url() }).unwrap_or_else(|| "nxbrowser://home".into());
            let Some(shared) = self.ivars().shared.upgrade() else {
                return;
            };
            if let Some(page) = url.strip_prefix(PANEL_REQUEST) {
                // Only the extension's own pages dock as its panel.
                if !page.starts_with(&format!("{SCHEME}{}/", context_id(context))) {
                    return reply.call((std::ptr::null_mut(), Retained::as_ptr(&ns_error("Invalid side panel path.")) as *mut _));
                }
                url = page.to_string();
                shared.borrow_mut().panels.insert(url.clone());
            }
            // Built-in pages and side panels are not tabs to extensions, so no tab will ever answer.
            if url.starts_with("nxbrowser://") || shared.borrow().panels.contains(&url) {
                reply.call((std::ptr::null_mut(), std::ptr::null_mut()));
            } else {
                shared.borrow_mut().pending_tabs.push(Pending { url: url.clone(), reply: Reply::Tab(reply.copy()), window: None });
            }
            let _ = shared.borrow().events.send(EngineEvent::OpenInNewTab { url, from: None });
        }

        #[unsafe(method(webExtensionController:openNewWindowUsingConfiguration:forExtensionContext:completionHandler:))]
        unsafe fn open_new_window(
            &self,
            controller: &WKWebExtensionController,
            configuration: &WKWebExtensionWindowConfiguration,
            _context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionWindow>, *mut NSError)>,
        ) {
            // Every page here is its own floating window already; the URLs open as pages of the one browser window,
            // grouped as a window of their own for the extension, which closes with its last page (wallets' approval windows).
            let urls = unsafe { configuration.tabURLs() }.iter().filter_map(|url| url.absoluteString()).map(|url| url.to_string()).collect::<Vec<_>>();
            let Some(shared) = self.ivars().shared.upgrade() else {
                return;
            };
            if urls.is_empty() {
                let window = window_of(&self.ivars().shared, &self.ivars().store);
                return reply.call((window.map_or(std::ptr::null_mut(), |window| Retained::as_ptr(&window) as *mut _), std::ptr::null_mut()));
            }
            let window = NxExtWindow::new(
                MainThreadMarker::from(self),
                WindowIvars { shared: self.ivars().shared.clone(), store: self.ivars().store.clone(), opened: Some(unsafe { configuration.windowType() }) },
            );
            if let Some(profile) = shared.borrow_mut().profiles.get_mut(&self.ivars().store) {
                profile.opened_windows.push(window.clone());
            }
            unsafe { controller.didOpenWindow(ProtocolObject::from_ref(&*window)) };
            // The first page answers, so `windows.create` resolves with its tab in it.
            let mut reply = Some(Reply::Window(reply.copy()));
            for url in urls {
                let pending = Pending { url: url.clone(), reply: reply.take().unwrap_or(Reply::Nothing), window: Some(window.clone()) };
                shared.borrow_mut().pending_tabs.push(pending);
                let _ = shared.borrow().events.send(EngineEvent::OpenInNewTab { url, from: None });
            }
        }

        #[unsafe(method(webExtensionController:openOptionsPageForExtensionContext:completionHandler:))]
        unsafe fn open_options(&self, _controller: &WKWebExtensionController, context: &WKWebExtensionContext, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(url) = url_string(unsafe { context.optionsPageURL() }) {
                send(&self.ivars().shared, EngineEvent::OpenInNewTab { url, from: None });
            }
            done(reply);
        }

        #[unsafe(method(webExtensionController:promptForPermissions:inTab:forExtensionContext:completionHandler:))]
        unsafe fn prompt_permissions(
            &self,
            _controller: &WKWebExtensionController,
            permissions: &NSSet<WKWebExtensionPermission>,
            _tab: Option<&ProtocolObject<dyn WKWebExtensionTab>>,
            context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(NonNull<NSSet<WKWebExtensionPermission>>, *mut NSDate)>,
        ) {
            let request = format!("to {}", browser_extensions::join_words(permissions.iter().map(|permission| browser_extensions::permission_words(&permission.to_string()))));
            queue_prompt(&self.ivars().shared, &self.ivars().store, context, request, Prompt::Permissions(reply.copy(), permissions.retain()));
        }

        #[unsafe(method(webExtensionController:promptForPermissionToAccessURLs:inTab:forExtensionContext:completionHandler:))]
        unsafe fn prompt_urls(
            &self,
            _controller: &WKWebExtensionController,
            urls: &NSSet<NSURL>,
            _tab: Option<&ProtocolObject<dyn WKWebExtensionTab>>,
            context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(NonNull<NSSet<NSURL>>, *mut NSDate)>,
        ) {
            let request = browser_extensions::join_words(urls.iter().filter_map(|url| url.host()).map(|host| host.to_string()));
            queue_prompt(&self.ivars().shared, &self.ivars().store, context, format!("to read and change data on {request}"), Prompt::Urls(reply.copy(), urls.retain()));
        }

        #[unsafe(method(webExtensionController:promptForPermissionMatchPatterns:inTab:forExtensionContext:completionHandler:))]
        unsafe fn prompt_patterns(
            &self,
            _controller: &WKWebExtensionController,
            patterns: &NSSet<WKWebExtensionMatchPattern>,
            _tab: Option<&ProtocolObject<dyn WKWebExtensionTab>>,
            context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(NonNull<NSSet<WKWebExtensionMatchPattern>>, *mut NSDate)>,
        ) {
            let request = browser_extensions::join_words(patterns.iter().map(|pattern| browser_extensions::pattern_words(&unsafe { pattern.string() }.to_string())));
            queue_prompt(&self.ivars().shared, &self.ivars().store, context, format!("to read and change data on {request}"), Prompt::Patterns(reply.copy(), patterns.retain()));
        }

        #[unsafe(method(webExtensionController:didUpdateAction:forExtensionContext:))]
        unsafe fn did_update_action(&self, _controller: &WKWebExtensionController, _action: &WKWebExtensionAction, context: &WKWebExtensionContext) {
            let id = context_id(context);
            if let Some(shared) = self.ivars().shared.upgrade() {
                shared.borrow_mut().icons.retain(|(icon_id, ..), _| *icon_id != id);
            }
            send(&self.ivars().shared, EngineEvent::ExtensionChanged { id });
        }

        #[unsafe(method(webExtensionController:presentPopupForAction:forExtensionContext:completionHandler:))]
        unsafe fn present_popup(
            &self,
            _controller: &WKWebExtensionController,
            action: &WKWebExtensionAction,
            context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let Some(shared) = self.ivars().shared.upgrade() else {
                return done(reply);
            };
            // We showed it on the click and the user has closed it since: WebKit's close came before WebKit
            // counted it as open, so refuse, or it stays "open" and blocks every later popup in the profile.
            let early = shared.borrow_mut().early_popup.take().is_some_and(|early| std::ptr::eq(&*early, action));
            let dismissed = early && unsafe { action.popupPopover() }.is_none_or(|popover| !popover.isShown());
            if !dismissed && present_popup(&shared, action, context) {
                done(reply);
            } else {
                fail(reply);
            }
        }

        // `runtime.sendNativeMessage`: to the polyfill's bridge into the app, or to a Chrome native messaging host.
        #[unsafe(method(webExtensionController:sendMessage:toApplicationWithIdentifier:forExtensionContext:replyHandler:))]
        unsafe fn send_native_message(
            &self,
            _controller: &WKWebExtensionController,
            message: &AnyObject,
            application: Option<&NSString>,
            context: &WKWebExtensionContext,
            reply: &DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>,
        ) {
            let (id, application) = (context_id(context), application.map(|name| name.to_string()).unwrap_or_default());
            let Some(json) = to_json(message) else {
                return reply_error(reply, "Message is not JSON-serializable.");
            };
            if application == APP_BRIDGE {
                return app_message(&self.ivars().shared, &self.ivars().store, &id, &json, reply);
            }
            let host = match browser_extensions::find_host(&application, &id) {
                Ok(host) => host,
                Err(error) => return reply_error(reply, &error.to_string()),
            };
            let key = NEXT_NATIVE.with(|next| next.replace(next.get() + 1));
            NATIVE_REPLIES.with_borrow_mut(|replies| replies.insert(key, reply.copy()));
            std::thread::spawn(move || {
                let result = browser_extensions::native_request(&host, &id, &json).map_err(|error| format!("{error:#}"));
                dispatch2::DispatchQueue::main().exec_async(move || {
                    let Some(reply) = NATIVE_REPLIES.with_borrow_mut(|replies| replies.remove(&key)) else {
                        return;
                    };
                    match result.map(|bytes| from_json(&bytes)) {
                        Ok(Some(answer)) => reply.call((Retained::as_ptr(&answer) as *mut _, std::ptr::null_mut())),
                        Ok(None) => reply_error(&reply, "Error when communicating with the native messaging host."),
                        Err(error) => reply_error(&reply, &error),
                    }
                });
            });
        }

        // `runtime.connectNative`: a long-lived Chrome native messaging host.
        #[unsafe(method(webExtensionController:connectUsingMessagePort:forExtensionContext:completionHandler:))]
        unsafe fn connect_native(
            &self,
            _controller: &WKWebExtensionController,
            port: &WKWebExtensionMessagePort,
            context: &WKWebExtensionContext,
            completion: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let application = unsafe { port.applicationIdentifier() }.map(|name| name.to_string()).unwrap_or_default();
            match open_native_port(port, &application, &context_id(context)) {
                Ok(()) => done(completion),
                Err(error) => completion.call((Retained::as_ptr(&ns_error(&error.to_string())) as *mut _,)),
            }
        }
    }
);

/// What the polyfill names as the application for its requests to the app.
const APP_BRIDGE: &str = "nxbrowser";

/// The polyfill's requests to the app. `{ download: { url, filename } }` is `chrome.downloads.download`, fetched with the
/// profile's cookies and saved where the browser's own downloads go; the reply carries its id.
fn app_message(shared: &Weak<RefCell<State>>, store: &str, id: &str, json: &[u8], reply: &DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
    let request = serde_json::from_slice::<serde_json::Value>(json).unwrap_or_default();
    if let Some(query) = request.get("query") {
        return app_query(shared, store, id, query, reply);
    }
    if !may(shared, store, id, "downloads") {
        return reply_error(reply, "Missing the \"downloads\" permission.");
    }
    let download = &request["download"];
    // Web and data URLs and the extension's own files; never local files or other extensions'.
    let own = format!("{SCHEME}{id}/");
    let url = download["url"].as_str().filter(|url| {
        let lower = url.to_ascii_lowercase();
        ["http://", "https://", "data:"].iter().any(|scheme| lower.starts_with(scheme)) || url.starts_with(&own)
    });
    let Some(url) = url.and_then(|url| NSURL::URLWithString(&NSString::from_str(url))) else {
        return reply_error(reply, "Invalid URL.");
    };
    let Some(shared) = shared.upgrade() else {
        return reply_error(reply, "NxBrowser is closing.");
    };
    // The hidden keep-alive page is in the profile's data store, so the download carries its cookies.
    let (view, events) = {
        let state = shared.borrow();
        (state.profiles.get(store).and_then(|profile| profile.keepalive.get(id).cloned()), state.events.clone())
    };
    let Some(view) = view else {
        return reply_error(reply, "Downloads are not available to this extension yet.");
    };
    let filename = download["filename"].as_str().filter(|name| !name.is_empty()).map(str::to_string);
    let reply = reply.copy();
    crate::webkit::download_for_extension(&view, &url, filename, events, move |download| {
        if let Some(answer) = from_json(format!(r#"{{"id":{download}}}"#).as_bytes()) {
            reply.call((Retained::as_ptr(&answer) as *mut _, std::ptr::null_mut()));
        }
    });
}

/// `{ query: { kind, … } }`: the polyfill reading the browser's bookmarks, history, closed tabs or downloads, which the
/// UI answers (`answer_query`) from this profile's data.
fn app_query(shared: &Weak<RefCell<State>>, store: &str, id: &str, query: &serde_json::Value, reply: &DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
    let permission = match query["kind"].as_str().unwrap_or_default() {
        "bookmarks" => "bookmarks",
        "history" | "visits" => "history",
        "topSites" => "topSites",
        "closed" => "sessions",
        "downloads" => "downloads",
        _ => return reply_error(reply, "Unknown request."),
    };
    if !may(shared, store, id, permission) {
        return reply_error(reply, &format!("Missing the \"{permission}\" permission."));
    }
    let Some(shared) = shared.upgrade() else {
        return reply_error(reply, "NxBrowser is closing.");
    };
    let key = NEXT_NATIVE.with(|next| next.replace(next.get() + 1));
    NATIVE_REPLIES.with_borrow_mut(|replies| replies.insert(key, reply.copy()));
    let _ = shared.borrow().events.send(EngineEvent::ExtensionQuery { query: key, store: store.to_string(), request: query.to_string() });
}

/// Whether extension `id` in data store `store` holds `permission`. Any extension with `nativeMessaging` can reach the
/// app bridge, so each request checks the permission its Chrome API needs.
fn may(shared: &Weak<RefCell<State>>, store: &str, id: &str, permission: &str) -> bool {
    let Some(shared) = shared.upgrade() else {
        return false;
    };
    let context = shared.borrow().profiles.get(store).and_then(|profile| profile.contexts.get(id).cloned());
    context.is_some_and(|context| unsafe { context.hasPermission(&NSString::from_str(permission)) })
}

/// A host process behind a `connectNative` port; messages for it go to its writer thread.
struct NativePort {
    port: Retained<WKWebExtensionMessagePort>,
    to_host: std::sync::mpsc::Sender<Vec<u8>>,
    child: Child,
}

thread_local! {
    static NEXT_NATIVE: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
    static NATIVE_PORTS: RefCell<HashMap<u64, NativePort>> = RefCell::new(HashMap::new());
    /// `sendNativeMessage` replies waiting on a host's answer.
    static NATIVE_REPLIES: RefCell<HashMap<u64, NativeReply>> = RefCell::new(HashMap::new());
}

/// Starts the host and wires it to `port`: a thread writes what the extension sends, another reads what the host answers.
fn open_native_port(port: &WKWebExtensionMessagePort, application: &str, id: &str) -> anyhow::Result<()> {
    let host = browser_extensions::find_host(application, id)?;
    let mut child = browser_extensions::spawn_host(&host, id)?;
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("Failed to start native messaging host.");
    };
    let key = NEXT_NATIVE.with(|next| next.replace(next.get() + 1));
    let (to_host, outbox) = std::sync::mpsc::channel::<Vec<u8>>();
    // A host that stops reading would block its pipe, so writes never happen on the main thread.
    std::thread::spawn(move || {
        for message in outbox {
            if browser_extensions::write_message(&mut stdin, &message).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        while let Ok(Some(message)) = browser_extensions::read_message(&mut stdout) {
            dispatch2::DispatchQueue::main().exec_async(move || {
                let port = NATIVE_PORTS.with_borrow(|ports| ports.get(&key).map(|entry| entry.port.clone()));
                if let (Some(port), Some(message)) = (port, from_json(&message)) {
                    unsafe { port.sendMessage_completionHandler(Some(&message), None) };
                }
            });
        }
        dispatch2::DispatchQueue::main().exec_async(move || close_native_port(key, Some("Native host has exited.")));
    });
    let on_message = RcBlock::new(move |message: *mut AnyObject, _error: *mut NSError| {
        let Some(json) = unsafe { message.as_ref() }.and_then(to_json) else {
            return;
        };
        NATIVE_PORTS.with_borrow(|ports| {
            if let Some(entry) = ports.get(&key) {
                let _ = entry.to_host.send(json);
            }
        });
    });
    let on_disconnect = RcBlock::new(move |_error: *mut NSError| close_native_port(key, None));
    unsafe {
        port.setMessageHandler(Some(&on_message));
        port.setDisconnectHandler(Some(&on_disconnect));
    }
    NATIVE_PORTS.with_borrow_mut(|ports| ports.insert(key, NativePort { port: port.retain(), to_host, child }));
    Ok(())
}

/// Ends a native port from either side: the host stops, and the extension hears why unless it hung up itself.
fn close_native_port(key: u64, error: Option<&str>) {
    let Some(mut entry) = NATIVE_PORTS.with_borrow_mut(|ports| ports.remove(&key)) else {
        return;
    };
    let _ = entry.child.kill();
    let _ = entry.child.wait();
    if let Some(error) = error {
        unsafe { entry.port.disconnectWithError(Some(&ns_error(error))) };
    }
}

/// JSON for a message WebKit hands over. Wrapped in an array first: Foundation raises, rather than fails, on a bare
/// string or number, and an Objective-C exception would abort the app.
fn to_json(value: &AnyObject) -> Option<Vec<u8>> {
    let list = NSArray::from_slice(&[value]);
    if !unsafe { NSJSONSerialization::isValidJSONObject(&list) } {
        return None;
    }
    let data = unsafe { NSJSONSerialization::dataWithJSONObject_options_error(&list, NSJSONWritingOptions::empty()) }.ok()?;
    let bytes = data.to_vec();
    Some(bytes.get(1..bytes.len().checked_sub(1)?)?.to_vec())
}

fn from_json(json: &[u8]) -> Option<Retained<AnyObject>> {
    let wrapped = [b"[", json, b"]"].concat();
    let value = NSJSONSerialization::JSONObjectWithData_options_error(&NSData::with_bytes(&wrapped), NSJSONReadingOptions::empty()).ok()?;
    value.downcast::<NSArray>().ok()?.firstObject()
}

fn ns_error(message: &str) -> Retained<NSError> {
    let text = NSString::from_str(message);
    let info = NSDictionary::<NSString, AnyObject>::from_slices(&[unsafe { NSLocalizedDescriptionKey }], &[text.as_ref()]);
    unsafe { NSError::errorWithDomain_code_userInfo(&NSString::from_str("NxBrowser"), 1, Some(&info)) }
}

fn reply_error(reply: &DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>, message: &str) {
    reply.call((std::ptr::null_mut(), Retained::as_ptr(&ns_error(message)) as *mut _));
}

/// `image` drawn at 32pt on a 2x bitmap, written as a PNG named by its contents, so a changed icon gets a new path.
fn icon_file(image: &NSImage) -> Option<PathBuf> {
    let size = NSSize::new(32., 32.);
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            64,
            64,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }?;
    rep.setSize(size);
    let graphics = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&graphics));
    image.drawInRect(NSRect::new(NSPoint::new(0., 0.), size));
    NSGraphicsContext::restoreGraphicsState_class();
    let png = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }?.to_vec();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&png, &mut hash);
    let dir = std::env::temp_dir().join("nx-action-icons");
    let path = dir.join(format!("{:016x}.png", std::hash::Hasher::finish(&hash)));
    if !path.is_file() {
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(&path, png).ok()?;
    }
    Some(path)
}

impl NxExtDelegate {
    fn new(mtm: MainThreadMarker, ivars: Ivars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }
}

pub struct PopupIvars {
    /// WebKit's own delegate for the popup page, which keeps handling everything we don't.
    original: Option<Retained<ProtocolObject<dyn WKUIDelegate>>>,
    events: Sender<EngineEvent>,
    action: Retained<WKWebExtensionAction>,
    /// Set when the popup is our `manifest_popup`, which WebKit doesn't know to close.
    own_popover: Option<Retained<NSPopover>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxPopupUI"]
    #[ivars = PopupIvars]
    struct NxPopupUI;

    impl NxPopupUI {
        #[unsafe(method(respondsToSelector:))]
        fn responds_to(&self, selector: Sel) -> bool {
            let own: bool = unsafe { msg_send![super(self), respondsToSelector: selector] };
            own || self.ivars().original.as_ref().is_some_and(|original| unsafe { msg_send![&**original, respondsToSelector: selector] })
        }

        #[unsafe(method(forwardingTargetForSelector:))]
        fn forwarding_target(&self, _selector: Sel) -> *mut AnyObject {
            self.ivars().original.as_ref().map_or(std::ptr::null_mut(), |original| Retained::as_ptr(original) as *mut AnyObject)
        }
    }

    unsafe impl NSObjectProtocol for NxPopupUI {}

    unsafe impl WKUIDelegate for NxPopupUI {
        // `window.open` and `target=_blank` (sign-in links) open a tab, and the popup closes as it does in Chrome.
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        unsafe fn create_web_view(
            &self,
            _web_view: &WKWebView,
            _configuration: &WKWebViewConfiguration,
            navigation_action: &WKNavigationAction,
            _window_features: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            if let Some(url) = url_string(unsafe { navigation_action.request() }.URL()) {
                let _ = self.ivars().events.send(EngineEvent::OpenInNewTab { url, from: None });
                self.close();
            }
            None
        }

        #[unsafe(method(webViewDidClose:))]
        unsafe fn did_close(&self, _web_view: &WKWebView) {
            self.close();
        }
    }

    unsafe impl NSPopoverDelegate for NxPopupUI {
        // Tell WebKit, which may still count the popup as open; closing twice is harmless.
        #[unsafe(method(popoverDidClose:))]
        fn popover_did_close(&self, _notification: &NSNotification) {
            unsafe { self.ivars().action.closePopup() };
        }
    }
);

impl NxPopupUI {
    fn new(mtm: MainThreadMarker, ivars: PopupIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }

    fn close(&self) {
        if let Some(popover) = &self.ivars().own_popover {
            popover.close();
        }
        unsafe { self.ivars().action.closePopup() };
    }
}
