use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::Context;
use block2::RcBlock;
use browser_engine::{DialogKind, EngineEvent, EngineSettings, Hole, LogicalRect, Notch, ScreenshotArea, Shortcut, WebEngine, SHORTCUTS};
use crate::extensions::{Extensions, TabNotifier, SCHEME};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{NSAppearance, NSDragOperation, NSPasteboard, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication, NSAutoresizingMaskOptions, NSEvent, NSMenu, NSMenuItem, NSModalResponseOK, NSOpenPanel, NSPrintInfo, NSWorkspace, NSEventMask, NSEventModifierFlags, NSEventType, NSBox, NSBoxType, NSFont, NSGlassEffectView, NSImage, NSResponder, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectView, NSView, NSWindowButton, NSWindowOrderingMode, NSWindowStyleMask};
use objc2_core_graphics::{CGColor, CGMutablePath};
use objc2_security::SecTrust;
use objc2_quartz_core::{
    kCAFillModeBackwards, kCAFillModeForwards, kCAFillRuleEvenOdd, kCAGravityResizeAspectFill, kCAMediaTimingFunctionEaseOut,
    CABasicAnimation, CACornerMask, CALayer, CAMediaTiming, CAMediaTimingFunction, CAShapeLayer, CASpringAnimation, CATransaction, CATransform3D,
    NSValueCATransform3DAdditions,
};
use objc2_foundation::{
    ns_string, NSArray, NSBundle, NSData, NSDate, NSDictionary, NSError, NSHTTPCookie, NSObject, NSObjectProtocol,
    NSKeyValueObservingOptions, NSNumber, NSObjectNSKeyValueObserverRegistration, NSPoint, NSPropertyListFormat, NSPropertyListMutabilityOptions, NSPropertyListSerialization, NSRect, NSRunLoop, NSSize, NSString, NSURL, NSURLAuthenticationChallenge, NSURLCredential, NSURLProtectionSpace, NSURLRequest, NSURLResponse, NSURLSessionAuthChallengeDisposition, NSHTTPURLResponse, NSProgress, NSUUID, NSValue,
};
use objc2_web_kit::{
    WKContentWorld, WKFindConfiguration, WKMediaCaptureType, WKNavigation, WKNavigationAction,
    WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse, WKNavigationResponsePolicy,
    WKPermissionDecision, WKScriptMessage, WKScriptMessageHandler, WKScriptMessageHandlerWithReply, WKSecurityOrigin, WKUIDelegate,
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
    WKAudiovisualMediaTypes, WKDownload, WKDownloadDelegate, WKFullscreenState, WKNavigationType, WKContentRuleList, WKContentRuleListStore, WKWebsiteDataStore, WKWindowFeatures,
};
use uuid::Uuid;

/// `_isPlayingAudio` is private but KVO-observable, as Safari's tab speaker uses it.
const OBSERVED_KEYS: [&str; 5] = ["URL", "title", "_isPlayingAudio", "cameraCaptureState", "microphoneCaptureState"];

thread_local! {
    /// Popup views WebKit is already loading, keyed by the URL their new tab is created with.
    /// shortcut: a popup whose tab is never created stays here; evict if that ever matters.
    static POPUPS: RefCell<HashMap<String, Retained<WKWebView>>> = RefCell::new(HashMap::new());
    /// Muted tabs, kept across windows and page re-creation (a suspended tab comes back muted).
    static MUTED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Page views (by address) whose current page the user typed into: suspending them would lose the text.
    static EDITED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
    /// App shortcuts by keystroke (`cmd-shift-t`), shared by every window's key monitor.
    static KEYMAP: RefCell<HashMap<String, Shortcut>> = RefCell::new(HashMap::new());
    /// The page-first shortcut of the last key handed to a page, fired if the page reports it unhandled.
    /// shortcut: a second key pressed before the page's reply overwrites it; key the reply by event if that bites.
    static PENDING_PAGE_FIRST: std::cell::Cell<Option<(isize, Shortcut)>> = const { std::cell::Cell::new(None) };
    /// The compiled block list, once WebKit has it; `views` waits for it with each view's wanted state.
    static BLOCKLIST: RefCell<Blocklist> = RefCell::new(Blocklist::default());
    /// Camera/microphone requests waiting for the user, by `EngineEvent::Permission::request`.
    static ASKS: RefCell<HashMap<u64, PermissionReply>> = RefCell::new(HashMap::new());
    /// Password- and store-script messages waiting for the UI, by their event's `request`.
    /// shortcut: a tab closed before the UI answers leaves its entry here; evict on close if that ever matters.
    static SCRIPT_ASKS: RefCell<HashMap<u64, ScriptReply>> = RefCell::new(HashMap::new());
    /// Page dialogs waiting for the user, by `EngineEvent::Dialog::request`.
    static DIALOGS: RefCell<HashMap<u64, DialogReply>> = RefCell::new(HashMap::new());
    static PRIVATE_STORES: RefCell<HashMap<String, Retained<WKWebsiteDataStore>>> = RefCell::new(HashMap::new());
    /// Downloads WebKit is running, by `EngineEvent::Download::download`.
    static DOWNLOADS: RefCell<HashMap<u64, Download>> = RefCell::new(HashMap::new());
    /// `WKDownload` holds its delegate weakly; this one serves every download.
    static DOWNLOAD_DELEGATE: Retained<NxDownloadDelegate> = NxDownloadDelegate::new(MainThreadMarker::new().expect("downloads start on the main thread"));
}

struct Download {
    download: Retained<WKDownload>,
    /// The starting tab's window, which records the download and hears when it ends.
    events: Sender<EngineEvent>,
    tab_id: String,
    /// WebKit waits on this for the file to write to, until `save_download`.
    choose: Option<RcBlock<dyn Fn(*mut NSURL)>>,
    /// The name an extension asked for (`downloads.download({ filename })`), over WebKit's suggestion.
    filename: Option<String>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxDownloadDelegate"]
    struct NxDownloadDelegate;

    unsafe impl NSObjectProtocol for NxDownloadDelegate {}

    unsafe impl WKDownloadDelegate for NxDownloadDelegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        unsafe fn download_decideDestinationUsingResponse_suggestedFilename_completionHandler(
            &self,
            download: &WKDownload,
            _response: &NSURLResponse,
            suggested_filename: &NSString,
            completion_handler: &block2::DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            let url = download.originalRequest().and_then(|request| request.URL()).and_then(|url| url.absoluteString()).map(|url| ns_string(&url)).unwrap_or_default();
            let asked = DOWNLOADS.with_borrow_mut(|downloads| {
                let (id, entry) = downloads.iter_mut().find(|(_, entry)| std::ptr::eq(&*entry.download, download))?;
                entry.choose = Some(completion_handler.copy());
                let filename = entry.filename.clone().unwrap_or_else(|| ns_string(suggested_filename));
                entry.events.send(EngineEvent::Download { tab_id: entry.tab_id.clone(), url, filename, download: *id }).ok()
            });
            if asked.is_none() {
                completion_handler.call((std::ptr::null_mut(),));
            }
        }

        #[unsafe(method(downloadDidFinish:))]
        unsafe fn downloadDidFinish(&self, download: &WKDownload) {
            finish_download(download, None);
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        unsafe fn download_didFailWithError_resumeData(&self, download: &WKDownload, error: &NSError, _resume_data: Option<&NSData>) {
            finish_download(download, Some(ns_string(&error.localizedDescription())));
        }
    }
);

impl NxDownloadDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

fn download_progress(download: &WKDownload) -> Retained<NSProgress> {
    unsafe { msg_send![download, progress] }
}

/// Records a download WebKit started, so its file is asked for through `events`; returns its id.
fn track_download(download: &WKDownload, events: Sender<EngineEvent>, tab_id: String, filename: Option<String>) -> u64 {
    let id = NEXT_ASK.fetch_add(1, Ordering::Relaxed);
    DOWNLOAD_DELEGATE.with(|delegate| unsafe { download.setDelegate(Some(ProtocolObject::from_ref(&**delegate))) });
    let entry = Download { download: download.retain(), events, tab_id, choose: None, filename };
    DOWNLOADS.with_borrow_mut(|downloads| downloads.insert(id, entry));
    id
}

/// `chrome.downloads.download`: fetches `url` with `view`'s cookies and saves it as page downloads are; `started` gets its id.
pub(crate) fn download_for_extension(view: &WKWebView, url: &NSURL, filename: Option<String>, events: Sender<EngineEvent>, started: impl Fn(u64) + 'static) {
    let block = RcBlock::new(move |download: NonNull<WKDownload>| started(track_download(unsafe { download.as_ref() }, events.clone(), String::new(), filename.clone())));
    unsafe { view.startDownloadUsingRequest_completionHandler(&NSURLRequest::requestWithURL(url), &block) };
}

fn finish_download(download: &WKDownload, error: Option<String>) {
    let ended = DOWNLOADS.with_borrow_mut(|downloads| {
        let id = *downloads.iter().find(|(_, entry)| std::ptr::eq(&*entry.download, download))?.0;
        downloads.remove(&id).map(|entry| (id, entry))
    });
    if let Some((id, entry)) = ended {
        let bytes = download_progress(download).completedUnitCount().max(0) as u64;
        let _ = entry.events.send(EngineEvent::DownloadDone { download: id, bytes, error });
    }
}

define_class!(
    /// WebKit's page view, with the right-click menu's "… in New Window" items saying "… in New Tab":
    /// they open in the page's own window (see `OpenInNewTab::from`).
    #[unsafe(super(WKWebView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct NxWebView;

    impl NxWebView {
        #[unsafe(method(willOpenMenu:withEvent:))]
        fn will_open_menu(&self, menu: &NSMenu, event: &NSEvent) {
            for item in menu.itemArray().iter() {
                let title = item.title().to_string();
                if title.contains("New Window") {
                    item.setTitle(&NSString::from_str(&title.replace("New Window", "New Tab")));
                }
            }
            let _: () = unsafe { msg_send![super(self), willOpenMenu: menu, withEvent: event] };
        }

        /// WebKit re-sends Cmd keys the page ignored down the responder chain, which ends in the system beep;
        /// the page-first ones are run by the key script instead, so stop them here.
        /// Plain keys the page ignored (arrows on YouTube, which seeks without preventDefault) come back the
        /// same way as the same NSEvent object; nothing past the page wants them, so drop them too.
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let resent = take_sent_key(event);
            if !resent {
                note_sent_key(event);
            }
            let flags = event.modifierFlags();
            let page_first = bound(event).is_some_and(Shortcut::page_first);
            let ignored_plain_key = resent && !flags.contains(NSEventModifierFlags::Command);
            if !page_first && !ignored_plain_key {
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            }
        }

        /// Arrows and other function keys reach the focused page through here, not keyDown:, and their resend
        /// comes to keyDown: only; note them so it is known for one. WebKit declines resends here, so they aren't noted.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> Bool {
            let taken: Bool = unsafe { msg_send![super(self), performKeyEquivalent: event] };
            if taken.as_bool() {
                note_sent_key(event);
            }
            taken
        }
    }
);

thread_local! {
    // Key-downs sent to a page. Retained so a fresh event can't reuse the address and pass for a resend. Several,
    // since repeated or quick taps arrive before the page has answered the earlier ones.
    static SENT_KEY_DOWNS: RefCell<Vec<Retained<NSEvent>>> = const { RefCell::new(Vec::new()) };
}

fn note_sent_key(event: &NSEvent) {
    SENT_KEY_DOWNS.with_borrow_mut(|sent| {
        // Keys the page handled never come back; keep only the latest.
        if sent.len() == 16 {
            sent.remove(0);
        }
        sent.push(event.retain());
    });
}

/// Whether `event` is WebKit resending a key the page ignored; forgets it.
fn take_sent_key(event: &NSEvent) -> bool {
    SENT_KEY_DOWNS.with_borrow_mut(|sent| {
        let at = sent.iter().position(|sent| std::ptr::eq(&**sent, event));
        at.map(|at| sent.remove(at)).is_some()
    })
}

struct DelegateIvars {
    /// Swapped when the page moves to another window's engine.
    events: RefCell<Sender<EngineEvent>>,
    tab_id: String,
    permissions: Arc<Mutex<HashMap<String, String>>>,
    https_only: Arc<AtomicBool>,
    extensions: TabNotifier,
    /// The error page's "visit anyway" link: its one-time token, the URL it opens, and the host whose certificate
    /// it accepts (none when it falls back to http). The token keeps other pages from following the link.
    proceed: RefCell<Option<Proceed>>,
}

/// The "visit anyway" link's token, the URL it opens, and the host whose certificate it accepts.
type Proceed = (String, Retained<NSURL>, Option<String>);

/// Hosts whose untrusted certificate the user accepted this run, in any window; never saved, as in Safari.
static TRUSTED_HOSTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
const PROCEED_SCHEME: &str = "nxbrowser-proceed:";

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxWebDelegate"]
    #[ivars = DelegateIvars]
    struct NxWebDelegate;

    impl NxWebDelegate {
        /// Private WKUIDelegate hook for the right-click menu's "Download Image" / "Download Linked File".
        #[unsafe(method(_webView:contextMenuDidCreateDownload:))]
        fn context_menu_download(&self, _web_view: &WKWebView, download: &WKDownload) {
            self.track_download(download);
        }
    }

    unsafe impl NSObjectProtocol for NxWebDelegate {}

    unsafe impl WKNavigationDelegate for NxWebDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        unsafe fn webView_decidePolicyForNavigationAction_decisionHandler(
            &self,
            web_view: &WKWebView,
            navigation_action: &WKNavigationAction,
            decision_handler: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // An extension page (side panel, options) sending the user to a site, e.g. to log in:
            // open the site in a tab and leave the extension page where it is.
            let main_frame = navigation_action.targetFrame().is_some_and(|frame| frame.isMainFrame());
            let from_extension = web_view.URL().and_then(|url| url.absoluteString()).is_some_and(|url| ns_string(&url).starts_with(crate::EXTENSION_SCHEME));
            let target = navigation_action.request().URL().and_then(|url| url.absoluteString()).map(|url| ns_string(&url));
            if let Some(token) = target.as_deref().and_then(|url| url.strip_prefix(PROCEED_SCHEME)) {
                decision_handler.call((WKNavigationActionPolicy::Cancel,));
                let proceed = self.ivars().proceed.borrow_mut().take_if(|(expected, _, _)| expected == token);
                if let Some((_, url, host)) = proceed {
                    TRUSTED_HOSTS.lock().unwrap_or_else(PoisonError::into_inner).extend(host);
                    web_view.loadRequest(&NSURLRequest::requestWithURL(&url));
                }
                return;
            }
            if let Some((url, app)) = navigation_action.request().URL().and_then(|url| external_app(&url, MainThreadMarker::from(self)).map(|app| (url, app))) {
                decision_handler.call((WKNavigationActionPolicy::Cancel,));
                self.open_external(&url, &app, navigation_action.sourceFrame());
                return;
            }
            // ⌥-click (WebKit's default would download the link) previews it instead, as Zen's Glance.
            let peek = navigation_action.navigationType() == WKNavigationType::LinkActivated
                && navigation_action.modifierFlags().contains(NSEventModifierFlags::Option);
            if let (true, Some(url)) = (peek, target.clone().filter(|url| url.starts_with("https://") || url.starts_with("http://"))) {
                decision_handler.call((WKNavigationActionPolicy::Cancel,));
                let _ = self.ivars().events.borrow().send(EngineEvent::Peek { url });
                return;
            }
            // ⌘-click and middle-click (button 2 on macOS) open the link in a new tab, as in Safari and Chrome.
            let flags = navigation_action.modifierFlags();
            let new_tab = navigation_action.navigationType() == WKNavigationType::LinkActivated
                && (flags.contains(NSEventModifierFlags::Command) || navigation_action.buttonNumber() == 2);
            if let (true, Some(url)) = (new_tab, target.clone().filter(|url| url.starts_with("https://") || url.starts_with("http://"))) {
                decision_handler.call((WKNavigationActionPolicy::Cancel,));
                let background = !flags.contains(NSEventModifierFlags::Shift);
                let _ = self.ivars().events.borrow().send(EngineEvent::OpenLink { url, from: self.ivars().tab_id.clone(), background });
                return;
            }
            if let (true, true, Some(url)) = (main_frame, from_extension, target.filter(|url| url.starts_with("https://") || url.starts_with("http://"))) {
                decision_handler.call((WKNavigationActionPolicy::Cancel,));
                let _ = self.ivars().events.borrow().send(EngineEvent::OpenInNewTab { url, from: None });
                return;
            }
            if navigation_action.shouldPerformDownload() {
                decision_handler.call((WKNavigationActionPolicy::Download,));
                return;
            }
            if self.ivars().https_only.load(Ordering::Relaxed) {
                let main_frame = navigation_action.targetFrame().is_some_and(|frame| frame.isMainFrame());
                let url = navigation_action.request().URL().and_then(|url| url.absoluteString()).map(|url| ns_string(&url));
                if let (true, Some(rest)) = (main_frame, url.as_deref().and_then(|url| url.strip_prefix("http://"))) {
                    decision_handler.call((WKNavigationActionPolicy::Cancel,));
                    if let Some(secure) = NSURL::URLWithString(&NSString::from_str(&format!("https://{rest}"))) {
                        web_view.loadRequest(&NSURLRequest::requestWithURL(&secure));
                    }
                    return;
                }
            }
            decision_handler.call((WKNavigationActionPolicy::Allow,));
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        unsafe fn webView_decidePolicyForNavigationResponse_decisionHandler(
            &self,
            _web_view: &WKWebView,
            navigation_response: &WKNavigationResponse,
            decision_handler: &block2::DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
        ) {
            // The generated `response()` assumes non-null, but WebKit can hand back nil; a panic here aborts the app.
            let response: Option<Retained<NSURLResponse>> = msg_send![navigation_response, response];
            let attachment = response
                .as_ref()
                .and_then(|response| response.downcast_ref::<NSHTTPURLResponse>())
                .and_then(|response| response.valueForHTTPHeaderField(ns_string!("Content-Disposition")))
                .is_some_and(|value| ns_string(&value).trim_start().to_ascii_lowercase().starts_with("attachment"));
            // A page WebKit can show (SVG, image, PDF) still downloads when the server says it's an attachment.
            if attachment || (navigation_response.isForMainFrame() && !navigation_response.canShowMIMEType()) {
                decision_handler.call((WKNavigationResponsePolicy::Download,));
                return;
            }
            decision_handler.call((WKNavigationResponsePolicy::Allow,));
        }

        #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
        unsafe fn webView_navigationAction_didBecomeDownload(&self, _web_view: &WKWebView, _navigation_action: &WKNavigationAction, download: &WKDownload) {
            self.track_download(download);
        }

        #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
        unsafe fn webView_navigationResponse_didBecomeDownload(&self, _web_view: &WKWebView, _navigation_response: &WKNavigationResponse, download: &WKDownload) {
            self.track_download(download);
        }

        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        unsafe fn webView_didStartProvisionalNavigation(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
        ) {
            self.emit_page(web_view, true);
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        unsafe fn webView_didFinishNavigation(&self, web_view: &WKWebView, _navigation: Option<&WKNavigation>) {
            EDITED.with_borrow_mut(|edited| edited.remove(&(std::ptr::from_ref(web_view) as usize)));
            self.emit_page(web_view, false);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        unsafe fn webView_didFailProvisionalNavigation_withError(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            // Cancelled (a newer navigation took over) and frame-load-interrupted (became a download) aren't failures.
            let (domain, code) = (ns_string(&error.domain()), error.code());
            if (domain == "NSURLErrorDomain" && code == -999) || (domain == "WebKitErrorDomain" && code == 102) {
                return;
            }
            let detail = ns_string(&error.localizedDescription());
            let info = error.userInfo();
            let url = info.objectForKey(ns_string!("NSErrorFailingURLKey")).and_then(|url| url.downcast::<NSURL>().ok());
            let _ = self.ivars().events.borrow().send(EngineEvent::Failed {
                tab_id: self.ivars().tab_id.clone(),
                url: url.as_ref().and_then(|url| url.absoluteString()).map(|url| ns_string(&url)).unwrap_or_default(),
                message: detail.clone(),
            });
            let Some(url) = url else {
                return;
            };
            // A certificate WebKit didn't trust comes with its trust, which can be accepted; a failed handshake
            // (a site without working https) can only be opened over http instead. Neither helps a missing host or network.
            let untrusted = info.objectForKey(ns_string!("NSURLErrorFailingURLPeerTrustErrorKey")).is_some();
            let address = url.absoluteString().map(|url| ns_string(&url)).unwrap_or_default();
            let proceed = match (untrusted, address.strip_prefix("https://")) {
                (true, _) => Some(("Visit Website Anyway", url.clone(), url.host().map(|host| ns_string(&host)))),
                (false, Some(rest)) if code != -1003 && code != -1009 => NSURL::URLWithString(&NSString::from_str(&format!("http://{rest}")))
                    .map(|http| ("Open over HTTP (Not Secure)", http, None)),
                _ => None,
            };
            let token = Uuid::new_v4().to_string();
            *self.ivars().proceed.borrow_mut() = proceed.as_ref().map(|(_, open, host)| (token.clone(), open.clone(), host.clone()));
            let title = match code {
                _ if untrusted => "This Connection Is Not Private",
                -1003 => "Can\u{2019}t Find the Server",
                -1009 => "You\u{2019}re Not Connected to the Internet",
                _ => "Can\u{2019}t Open This Page",
            };
            let link = proceed.map(|(label, _, _)| (label, format!("{PROCEED_SCHEME}{token}")));
            let html = NSString::from_str(&error_page(title, &detail, link.as_ref().map(|(label, href)| (*label, href.as_str()))));
            // Private WebKit API Safari uses: the failed URL stays in the address bar and Reload retries it.
            let _: () = msg_send![web_view, _loadAlternateHTMLString: &*html, baseURL: &*url, forUnreachableURL: &*url];
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        unsafe fn webView_didFailNavigation_withError(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            let _ = self.ivars().events.borrow().send(EngineEvent::Failed {
                tab_id: self.ivars().tab_id.clone(),
                url: web_view.URL().and_then(|url| url.absoluteString()).map(|url| ns_string(&url)).unwrap_or_default(),
                message: ns_string(&error.localizedDescription()),
            });
        }

        /// The page's process crashed or was killed: say so with a Reload link instead of leaving it blank.
        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        unsafe fn webViewWebContentProcessDidTerminate(&self, web_view: &WKWebView) {
            let Some(url) = web_view.URL() else {
                return;
            };
            let address = url.absoluteString().map(|url| ns_string(&url)).unwrap_or_default();
            let html = NSString::from_str(&error_page("This Page Stopped Working", "A problem occurred with this webpage.", Some(("Reload", &address))));
            let _: () = msg_send![web_view, _loadAlternateHTMLString: &*html, baseURL: &*url, forUnreachableURL: &*url];
        }

        /// Accepts a server certificate only for hosts the user chose to visit anyway; everything else is WebKit's call.
        #[unsafe(method(webView:didReceiveAuthenticationChallenge:completionHandler:))]
        unsafe fn webView_didReceiveAuthenticationChallenge_completionHandler(
            &self,
            _web_view: &WKWebView,
            challenge: &NSURLAuthenticationChallenge,
            completion_handler: &block2::DynBlock<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>,
        ) {
            // objc2's debug check looks up `protectionSpace` on WebKit's private subclass and
            // aborts, even though the real send succeeds. Call it directly.
            extern "C" {
                fn objc_msgSend();
            }
            let space = {
                let send: unsafe extern "C-unwind" fn(*const NSURLAuthenticationChallenge, Sel) -> *mut NSURLProtectionSpace =
                    std::mem::transmute(objc_msgSend as *const ());
                let Some(space) = Retained::retain(send(challenge, sel!(protectionSpace))) else {
                    completion_handler.call((NSURLSessionAuthChallengeDisposition::PerformDefaultHandling, std::ptr::null_mut()));
                    return;
                };
                space
            };
            let host = ns_string(&space.host());
            let server_trust = ns_string(&space.authenticationMethod()) == "NSURLAuthenticationMethodServerTrust";
            if server_trust && TRUSTED_HOSTS.lock().unwrap_or_else(PoisonError::into_inner).contains(&host) {
                // objc2-foundation doesn't bind `serverTrust` / `credentialForTrust:`.
                let trust: *mut SecTrust = msg_send![&*space, serverTrust];
                if !trust.is_null() {
                    let credential: Retained<NSURLCredential> = msg_send![NSURLCredential::class(), credentialForTrust: trust];
                    completion_handler.call((NSURLSessionAuthChallengeDisposition::UseCredential, Retained::as_ptr(&credential).cast_mut()));
                    return;
                }
            }
            completion_handler.call((NSURLSessionAuthChallengeDisposition::PerformDefaultHandling, std::ptr::null_mut()));
        }
    }

    unsafe impl WKUIDelegate for NxWebDelegate {
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        unsafe fn webView_createWebViewWithConfiguration_forNavigationAction_windowFeatures(
            &self,
            web_view: &WKWebView,
            configuration: &WKWebViewConfiguration,
            navigation_action: &WKNavigationAction,
            _window_features: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            self.open_popup(web_view, configuration, navigation_action)
        }

        #[unsafe(method(webViewDidClose:))]
        unsafe fn webViewDidClose(&self, _web_view: &WKWebView) {
            let _ = self.ivars().events.borrow().send(EngineEvent::CloseTab { tab_id: self.ivars().tab_id.clone() });
        }

        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        unsafe fn webView_runJavaScriptAlertPanelWithMessage_initiatedByFrame_completionHandler(
            &self,
            _web_view: &WKWebView,
            message: &NSString,
            frame: &objc2_web_kit::WKFrameInfo,
            completion_handler: &block2::DynBlock<dyn Fn()>,
        ) {
            self.ask(Some(frame), DialogKind::Alert, message, None, DialogReply::Done(completion_handler.copy()));
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        unsafe fn webView_runJavaScriptConfirmPanelWithMessage_initiatedByFrame_completionHandler(
            &self,
            _web_view: &WKWebView,
            message: &NSString,
            frame: &objc2_web_kit::WKFrameInfo,
            completion_handler: &block2::DynBlock<dyn Fn(Bool)>,
        ) {
            self.ask(Some(frame), DialogKind::Confirm, message, None, DialogReply::Bool(completion_handler.copy()));
        }

        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        unsafe fn webView_runJavaScriptTextInputPanelWithPrompt_defaultText_initiatedByFrame_completionHandler(
            &self,
            _web_view: &WKWebView,
            prompt: &NSString,
            default_text: Option<&NSString>,
            frame: &objc2_web_kit::WKFrameInfo,
            completion_handler: &block2::DynBlock<dyn Fn(*mut NSString)>,
        ) {
            self.ask(Some(frame), DialogKind::Prompt, prompt, default_text, DialogReply::Text(completion_handler.copy()));
        }

        // `<input type=file>`: without this WebKit on macOS shows no picker at all.
        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        unsafe fn webView_runOpenPanelWithParameters_initiatedByFrame_completionHandler(
            &self,
            web_view: &WKWebView,
            parameters: &objc2_web_kit::WKOpenPanelParameters,
            _frame: &objc2_web_kit::WKFrameInfo,
            completion_handler: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
        ) {
            let panel = NSOpenPanel::openPanel(MainThreadMarker::from(self));
            panel.setAllowsMultipleSelection(parameters.allowsMultipleSelection());
            panel.setCanChooseDirectories(parameters.allowsDirectories());
            let (picked, done) = (panel.clone(), completion_handler.copy());
            let handler = RcBlock::new(move |response: isize| {
                let urls = (response == NSModalResponseOK).then(|| picked.URLs());
                done.call((urls.as_ref().map_or(std::ptr::null_mut(), |urls| Retained::as_ptr(urls).cast_mut()),));
            });
            // A sheet on the page's window: an app-modal panel blocked every window and let timers re-enter.
            match web_view.window() {
                Some(window) => panel.beginSheetModalForWindow_completionHandler(&window, &handler),
                None => panel.beginWithCompletionHandler(&handler),
            }
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        unsafe fn webView_requestMediaCapturePermissionForOrigin_initiatedByFrame_type_decisionHandler(
            &self,
            _web_view: &WKWebView,
            origin: &WKSecurityOrigin,
            _frame: &objc2_web_kit::WKFrameInfo,
            kind: WKMediaCaptureType,
            decision_handler: &block2::DynBlock<dyn Fn(WKPermissionDecision)>,
        ) {
            let kind = match kind {
                WKMediaCaptureType::Microphone => "microphone",
                WKMediaCaptureType::CameraAndMicrophone => "camera-microphone",
                _ => "camera",
            };
            // The port too (0 is the scheme's default): a grant to localhost:3000 isn't one to localhost:8080.
            let port = match unsafe { origin.port() } {
                0 => String::new(),
                port => format!(":{port}"),
            };
            let origin = format!("{}://{}{port}", ns_string(&origin.protocol()), ns_string(&origin.host()));
            let key = format!("{origin}\n{kind}");
            let decision = self
                .ivars()
                .permissions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
                .cloned();
            match decision.as_deref() {
                Some("allow") => decision_handler.call((WKPermissionDecision::Grant,)),
                Some(_) => decision_handler.call((WKPermissionDecision::Deny,)),
                None => {
                    // Ask, and let WebKit wait: it raises if a decision handler is dropped uncalled, so each one is kept until answered.
                    let request = NEXT_ASK.fetch_add(1, Ordering::Relaxed);
                    ASKS.with_borrow_mut(|asks| asks.insert(request, decision_handler.copy()));
                    let _ = self.ivars().events.borrow().send(EngineEvent::Permission {
                        tab_id: self.ivars().tab_id.clone(),
                        origin,
                        kind: kind.into(),
                        request,
                    });
                }
            }
        }
    }

    impl NxWebDelegate {
        /// `beforeunload` (WKUIDelegatePrivate, as Safari uses): without it WebKit leaves without asking.
        #[unsafe(method(_webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        unsafe fn run_before_unload(
            &self,
            _web_view: &WKWebView,
            message: &NSString,
            frame: &objc2_web_kit::WKFrameInfo,
            completion_handler: &block2::DynBlock<dyn Fn(Bool)>,
        ) {
            self.ask(Some(frame), DialogKind::Leave, message, None, DialogReply::Bool(completion_handler.copy()));
        }

        /// KVO on the view's `URL` and `title`: in-page navigations (pushState, as on YouTube) never
        /// reach the navigation delegate, so the address bar would lag behind them.
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        unsafe fn observe_value(
            &self,
            key_path: Option<&NSString>,
            object: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: *mut c_void,
        ) {
            if key_path.is_some_and(|key| ns_string(key) == "_isPlayingAudio") {
                if let Some(web_view) = object {
                    let playing: Bool = unsafe { msg_send![web_view, _isPlayingAudio] };
                    let _ = self.ivars().events.borrow().send(EngineEvent::Audio { tab_id: self.ivars().tab_id.clone(), playing: playing.as_bool() });
                }
                return;
            }
            if key_path.is_some_and(|key| ns_string(key).ends_with("CaptureState")) {
                if let Some(web_view) = object {
                    // WKMediaCaptureState: 0 none, 1 active, 2 muted; muted counts as off.
                    let camera: isize = unsafe { msg_send![web_view, cameraCaptureState] };
                    let microphone: isize = unsafe { msg_send![web_view, microphoneCaptureState] };
                    let _ = self.ivars().events.borrow().send(EngineEvent::Capture { tab_id: self.ivars().tab_id.clone(), camera: camera == 1, microphone: microphone == 1 });
                }
                return;
            }
            if let Some(web_view) = object.and_then(|object| object.downcast_ref::<WKWebView>()) {
                self.emit_page(web_view, web_view.isLoading());
            }
        }
    }

    unsafe impl WKScriptMessageHandler for NxWebDelegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        unsafe fn userContentController_didReceiveScriptMessage(
            &self,
            _controller: &WKUserContentController,
            message: &WKScriptMessage,
        ) {
            if ns_string(&message.name()) == "nxShortcut" {
                // A popup shares its opener's handlers, so the view comes from the message, not this delegate.
                if message.body().downcast_ref::<NSString>().is_some_and(|body| ns_string(body) == "edited") {
                    if let Some(view) = message.webView() {
                        EDITED.with_borrow_mut(|edited| edited.insert(Retained::as_ptr(&view) as usize));
                    }
                    return;
                }
                if let Some((window_no, shortcut)) = PENDING_PAGE_FIRST.take() {
                    send_event(window_no, EngineEvent::Shortcut(shortcut));
                }
            }
        }
    }

    unsafe impl WKScriptMessageHandlerWithReply for NxWebDelegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:replyHandler:))]
        unsafe fn userContentController_didReceiveScriptMessage_replyHandler(
            &self,
            _controller: &WKUserContentController,
            message: &WKScriptMessage,
            reply_handler: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSString)>,
        ) {
            // The Chrome Web Store listing's button (`store.js`). The extension is the one the tab's address names.
            if ns_string(&message.name()) == "nxStore" {
                let url = message.webView().filter(|_| message.frameInfo().isMainFrame()).and_then(|view| view.URL()).and_then(|url| url.absoluteString()).map(|url| url.to_string());
                let Some(id) = url.filter(|url| url.starts_with("https://")).and_then(|url| browser_extensions::store_id(&url)) else {
                    return reply_json(reply_handler, "null");
                };
                let install = message.body().downcast_ref::<NSString>().is_some_and(|body| ns_string(body) == "install");
                let request = NEXT_ASK.fetch_add(1, Ordering::Relaxed);
                SCRIPT_ASKS.with_borrow_mut(|asks| asks.insert(request, reply_handler.copy()));
                let _ = self.ivars().events.borrow().send(EngineEvent::StoreButton { id, install, request });
                return;
            }
            // The frame's real origin, from WebKit: the page script could claim any.
            let origin = message.frameInfo().securityOrigin();
            let (protocol, host, port) = (ns_string(&origin.protocol()), ns_string(&origin.host()), origin.port());
            let body = message.body();
            let body = body.downcast_ref::<NSString>().map(ns_string);
            let web = protocol == "https" || protocol == "http";
            let (Some(body), true, false) = (body, web, host.is_empty()) else {
                return reply_json(reply_handler, "null");
            };
            let default_port = port == 0 || (protocol == "https" && port == 443) || (protocol == "http" && port == 80);
            let origin = if default_port { format!("{protocol}://{host}") } else { format!("{protocol}://{host}:{port}") };
            // WebKit wants each reply handler called exactly once, so it waits here until the UI answers.
            let request = NEXT_ASK.fetch_add(1, Ordering::Relaxed);
            SCRIPT_ASKS.with_borrow_mut(|asks| asks.insert(request, reply_handler.copy()));
            let _ = self.ivars().events.borrow().send(EngineEvent::Passwords {
                tab_id: self.ivars().tab_id.clone(),
                origin,
                request,
                message: body,
            });
        }
    }
);

impl NxWebDelegate {
    fn new(mtm: MainThreadMarker, ivars: DelegateIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }

    /// Holds a page dialog's handler until the UI answers; WebKit keeps the page waiting meanwhile.
    fn ask(&self, frame: Option<&objc2_web_kit::WKFrameInfo>, kind: DialogKind, message: &NSString, default: Option<&NSString>, reply: DialogReply) {
        let origin = frame.map(|frame| unsafe {
            let origin = frame.securityOrigin();
            format!("{}://{}", ns_string(&origin.protocol()), ns_string(&origin.host()))
        });
        let request = NEXT_ASK.fetch_add(1, Ordering::Relaxed);
        DIALOGS.with_borrow_mut(|dialogs| dialogs.insert(request, reply));
        let _ = self.ivars().events.borrow().send(EngineEvent::Dialog {
            tab_id: self.ivars().tab_id.clone(),
            origin: origin.unwrap_or_default(),
            kind,
            message: ns_string(message),
            default: default.map(ns_string).unwrap_or_default(),
            request,
        });
    }

    /// Asks before handing a link to `app`, as Safari does.
    fn open_external(&self, url: &NSURL, app: &NSURL, frame: Option<Retained<objc2_web_kit::WKFrameInfo>>) {
        let name = app.lastPathComponent().map(|name| ns_string(&name)).unwrap_or_default();
        let name = NSString::from_str(name.trim_end_matches(".app"));
        self.ask(frame.as_deref(), DialogKind::OpenApp, &name, None, DialogReply::Open(url.retain()));
    }

    fn track_download(&self, download: &WKDownload) {
        track_download(download, self.ivars().events.borrow().clone(), self.ivars().tab_id.clone(), None);
    }

    fn open_popup(&self, web_view: &WKWebView, configuration: &WKWebViewConfiguration, navigation_action: &WKNavigationAction) -> Option<Retained<WKWebView>> {
        if unsafe { navigation_action.targetFrame() }.is_some() {
            return None;
        }
        if let Some(url) = unsafe { navigation_action.request() }.URL() {
            if let Some(app) = external_app(&url, MainThreadMarker::from(self)) {
                // No tab for it: it would stay empty while the app takes the link.
                self.open_external(&url, &app, unsafe { navigation_action.sourceFrame() });
                return None;
            }
        }
        let url = unsafe { navigation_action.request() }.URL().and_then(|url| url.absoluteString()).map(|url| ns_string(&url))?;
        let from_extension = unsafe { web_view.URL() }.and_then(|url| url.absoluteString()).is_some_and(|url| ns_string(&url).starts_with(crate::EXTENSION_SCHEME));
        // Web popups get a real view built from WebKit's configuration so `window.opener` works:
        // OAuth sign-ins (Figma, Google, ...) post their result back through it. `ensure_tab` adopts it.
        let popup = (!from_extension).then(|| {
            let frame = objc2_core_foundation::CGRect {
                origin: objc2_core_foundation::CGPoint { x: 0.0, y: 0.0 },
                size: objc2_core_foundation::CGSize { width: 100.0, height: 100.0 },
            };
            let view: Retained<NxWebView> = unsafe { msg_send![NxWebView::alloc(MainThreadMarker::from(self)), initWithFrame: frame, configuration: configuration] };
            let view = Retained::into_super(view);
            POPUPS.with_borrow_mut(|popups| popups.insert(url.clone(), view.clone()));
            view
        });
        let _ = self.ivars().events.borrow().send(EngineEvent::OpenInNewTab { url, from: Some(self.ivars().tab_id.clone()) });
        popup
    }

    fn emit_page(&self, web_view: &WKWebView, loading: bool) {
        let url = unsafe { web_view.URL() }
            .and_then(|url| url.absoluteString())
            .map(|url| ns_string(&url))
            .unwrap_or_default();
        let title = unsafe { web_view.title() }
            .map(|title| ns_string(&title))
            .unwrap_or_default();
        let _ = self.ivars().events.borrow().send(EngineEvent::Navigated {
            tab_id: self.ivars().tab_id.clone(),
            url,
            title,
            loading,
        });
        self.ivars().extensions.changed(&self.ivars().tab_id);
    }
}

/// The in-page notice for a load that never reached the site, in the style of Safari's; `link` is a
/// (label, href) button to go ahead anyway.
fn error_page(title: &str, detail: &str, link: Option<(&str, &str)>) -> String {
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let (title, detail) = (escape(title), escape(detail));
    let link = link.map_or(String::new(), |(label, href)| format!("<a href=\"{}\">{}</a>", escape(href), escape(label)));
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title><style>\
         :root{{color-scheme:light dark}}\
         body{{margin:0;height:100vh;display:flex;flex-direction:column;align-items:center;justify-content:center;\
         font:13px -apple-system,system-ui,sans-serif;color:#8e8e93;text-align:center;padding:0 24px;box-sizing:border-box}}\
         h1{{font-size:24px;margin:0 0 10px}}p{{margin:0;max-width:440px;line-height:1.4}}\
         a{{margin-top:20px;padding:6px 14px;border-radius:6px;background:rgba(128,128,128,.2);color:inherit;text-decoration:none}}\
         a:hover{{background:rgba(128,128,128,.3)}}\
         </style></head><body><h1>{title}</h1><p>{detail}</p>{link}</body></html>"
    )
}

/// A page with its delegate, handed between window engines with `take_tab` / `adopt_tab`.
pub struct LiveTab {
    view: Retained<WKWebView>,
    delegate: Retained<NxWebDelegate>,
}

pub struct MacEngine {
    events_tx: Sender<EngineEvent>,
    events_rx: Receiver<EngineEvent>,
    tabs: HashMap<String, LiveTab>,
    visible: Option<String>,
    content: Option<Retained<NSView>>,
    chrome: Option<Retained<NSView>>,
    bounds: LogicalRect,
    stacked: Vec<String>,
    placed_holes: Option<(Vec<Hole>, Vec<Notch>, NSSize)>,
    /// Native new tab pages by tab id: placed, stacked and faded like pages, but no WebKit inside.
    homes: HashMap<String, Retained<NSView>>,
    /// Where each home was last placed (content coordinates), for one made after its first placement.
    home_frames: HashMap<String, Option<NSRect>>,
    /// Native chrome by key (the rail, …), over the root view: the view placed, and the one holding the content.
    bars: HashMap<String, (Retained<NSView>, Retained<NSView>)>,
    /// Browser window frames by key, each stacked just above its page.
    frames: HashMap<String, Retained<crate::frame::NxFrameView>>,
    /// The snap preview while a dragged window would snap.
    snap: Option<Retained<NSView>>,
    /// The window's own background under everything, and the wallpaper it shows (empty for Liquid Glass).
    backdrop: Option<(Retained<NSView>, String)>,
    permissions: Arc<Mutex<HashMap<String, String>>>,
    settings: EngineSettings,
    https_only: Arc<AtomicBool>,
    dimmers: HashMap<String, Retained<NSView>>,
    /// `windowNumber` of the window this engine is attached to; keys its entry in `WINDOWS`.
    window_no: isize,
    /// Where session cookies are snapshotted, as `<dir>/<data store id>.plist`; None when not restoring.
    cookie_dir: Option<PathBuf>,
    /// Stores with a snapshot still to restore before their first page loads.
    cookie_restore: HashSet<String>,
    /// Stores that had a tab this run; only their in-memory session cookies are current.
    cookie_used: HashSet<String>,
    /// Page loads held until a store's session cookies are back, per store.
    held_loads: HeldLoads,
    /// Tabs whose next page must not start media on its own (restored at launch or woken from suspension).
    hold_media: HashSet<String>,
    /// Suspended tabs' back/forward lists and scroll positions (`interactionState`), restored when they wake.
    saved_states: HashMap<String, Retained<AnyObject>>,
    /// Closed tabs' pages (URL) and history, newest last, for ⇧⌘T to bring back with Back working.
    closed_states: Vec<(String, Retained<AnyObject>)>,
    extensions: Extensions,
}

impl MacEngine {
    /// `extensions` is the app's one extension host, shared by every window; `None` creates it.
    pub fn new(extensions: Option<Extensions>) -> Self {
        if let Ok(home) = std::env::var("HOME") {
            if let Err(error) = unify_data_root(&std::path::Path::new(&home).join("Library/WebKit")) {
                eprintln!("could not unify WebKit data stores: {error}");
            }
        }
        let (events_tx, events_rx) = mpsc::channel();
        let permissions = Arc::new(Mutex::new(HashMap::new()));
        // App-wide monitors; they route each event to its own window's engine through `WINDOWS`.
        static MONITORS: OnceLock<()> = OnceLock::new();
        MONITORS.get_or_init(|| {
            std::mem::forget(install_shortcuts());
            std::mem::forget(install_page_clicks());
        });
        Self {
            extensions: extensions.unwrap_or_else(|| Extensions::new(events_tx.clone())),
            events_tx,
            events_rx,
            tabs: HashMap::new(),
            visible: None,
            content: None,
            chrome: None,
            bounds: LogicalRect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 },
            stacked: Vec::new(),
            placed_holes: None,
            homes: HashMap::new(),
            home_frames: HashMap::new(),
            bars: HashMap::new(),
            frames: HashMap::new(),
            snap: None,
            backdrop: None,
            permissions,
            settings: EngineSettings::default(),
            https_only: Arc::new(AtomicBool::new(false)),
            dimmers: HashMap::new(),
            window_no: 0,
            cookie_dir: None,
            cookie_restore: HashSet::new(),
            cookie_used: HashSet::new(),
            held_loads: Rc::new(RefCell::new(HashMap::new())),
            hold_media: HashSet::new(),
            saved_states: HashMap::new(),
            closed_states: Vec::new(),
        }
    }

    /// The next page created for each of these tabs waits for a click before playing media,
    /// so a video that was playing when the app quit comes back paused.
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    pub fn hold_media(&mut self, tab_ids: impl IntoIterator<Item = String>) {
        self.hold_media.extend(tab_ids);
    }

    /// WebKit drops session cookies (no expiry) on quit, logging users out of sites that use them.
    /// With `restore`, snapshots in `dir` are put back before a store's first page loads and kept
    /// current by `save_session_cookies`; without it the snapshots are deleted.
    pub fn set_session_cookie_dir(&mut self, dir: PathBuf, restore: bool) {
        if !restore {
            let _ = std::fs::remove_dir_all(&dir);
            self.cookie_dir = None;
            return;
        }
        self.cookie_restore = cookie_snapshots(&dir);
        self.cookie_dir = Some(dir);
    }

    /// Snapshots the session cookies of every store used this run.
    pub fn save_session_cookies(&mut self) {
        let (Some(dir), Some(mtm)) = (self.cookie_dir.clone(), MainThreadMarker::new()) else {
            return;
        };
        for id in &self.cookie_used {
            // Saving mid-restore would overwrite the snapshot with the cookies not yet put back.
            // Private stores live in memory only: their cookies never touch the disk.
            if id.starts_with(PRIVATE_PREFIX) || self.held_loads.borrow().contains_key(id) {
                continue;
            }
            let Ok(store) = data_store(id, mtm) else {
                continue;
            };
            let path = dir.join(format!("{id}.plist"));
            let block = RcBlock::new(move |cookies: NonNull<NSArray<NSHTTPCookie>>| {
                write_session_cookies(&path, unsafe { cookies.as_ref() });
            });
            unsafe { store.httpCookieStore().getAllCookies(&block) };
        }
    }

    fn begin_cookie_restore(&self, id: &str, store: &WKWebsiteDataStore) {
        let Some(cookies) = self.cookie_dir.as_ref().and_then(|dir| read_session_cookies(&dir.join(format!("{id}.plist")))) else {
            return;
        };
        if cookies.is_empty() {
            return;
        }
        self.held_loads.borrow_mut().insert(id.to_string(), Vec::new());
        let held = Rc::clone(&self.held_loads);
        let id = id.to_string();
        let done = RcBlock::new(move || {
            let loads = held.borrow_mut().remove(&id).unwrap_or_default();
            for (view, url) in loads {
                load_url(&view, &url);
            }
        });
        unsafe { store.httpCookieStore().setCookies_completionHandler(&cookies, Some(&done)) };
    }

    /// Takes a live page out of this window, still loaded, for another window's engine to `adopt_tab`.
    pub fn take_tab(&mut self, tab_id: &str) -> Option<LiveTab> {
        let live = self.tabs.remove(tab_id)?;
        live.view.removeFromSuperview();
        if let Some(dimmer) = self.dimmers.remove(tab_id) {
            dimmer.removeFromSuperview();
        }
        self.stacked.clear();
        if self.visible.as_deref() == Some(tab_id) {
            self.visible = None;
        }
        Some(live)
    }

    /// Takes over a page from another window; it shows on the next `place_tab`.
    pub fn adopt_tab(&mut self, tab_id: &str, live: LiveTab) {
        *live.delegate.ivars().events.borrow_mut() = self.events_tx.clone();
        live.view.setHidden(true);
        self.tabs.insert(tab_id.to_string(), live);
    }

    /// Runs `notify` on each page click in this window, from inside AppKit's event dispatch: it should only wake the UI.
    pub fn on_page_click(&mut self, notify: impl Fn() + Send + 'static) {
        with_window(self.window_no, |state| state.on_click = Some(Box::new(notify)));
    }

    /// Runs `notify` when a shortcut arrives or a page click ends, from inside AppKit's event dispatch: it should only wake the UI.
    pub fn on_wake(&mut self, notify: impl Fn() + Send + 'static) {
        with_window(self.window_no, |state| state.wake = Some(Box::new(notify)));
    }

    pub fn take_page_click(&mut self) -> Option<String> {
        with_window(self.window_no, |state| state.click.take()).flatten()
    }

    /// Makes the tab's page first responder, so keys and page shortcuts reach it without a click.
    pub fn focus_page(&mut self, tab_id: &str) {
        // A blank tab's hidden page would take the keys from its new tab page.
        if let Some(home) = self.homes.get(tab_id) {
            if let (Some(window), true) = (home.window(), home.isKindOfClass(crate::term::NxTermView::class())) {
                window.makeFirstResponder(Some(home));
                return;
            }
            return crate::popover::focus_embed(tab_id, false);
        }
        let Some(live) = self.tabs.get(tab_id) else {
            return;
        };
        if let Some(window) = live.view.window() {
            let view = live.view.clone();
            window.makeFirstResponder(Some(&view));
        }
    }

    pub fn set_zoom(&mut self, tab_id: &str, zoom: f64) {
        if let Some(live) = self.tabs.get(tab_id) {
            if (unsafe { live.view.pageZoom() } - zoom).abs() > f64::EPSILON {
                unsafe { live.view.setPageZoom(zoom) };
            }
        }
    }

    pub fn is_muted(&self, tab_id: &str) -> bool {
        tab_muted(tab_id)
    }

    pub fn set_muted(&mut self, tab_id: &str, mute: bool) {
        mute_tab(tab_id, self.tabs.get(tab_id).map(|live| &*live.view), mute);
        self.extensions.handle().changed(tab_id);
    }

    /// Pops up a native menu at `at`, in window coordinates (top-left origin): `None` is a separator,
    /// `Some((title, enabled))` an item. A pick comes back as `EngineEvent::MenuPick` with its index in `items`.
    pub fn show_menu(&self, items: &[Option<(&str, bool)>], at: (f64, f64)) {
        self.pop_up_menu(at, |menu, mtm| {
            for (index, item) in items.iter().enumerate() {
                let Some((title, enabled)) = item else {
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                    continue;
                };
                let entry = menu_item(mtm, title, sel!(pickContextItem:), "", false);
                entry.setTag(index as isize);
                entry.setEnabled(*enabled);
                MENU_TARGET.with(|target| unsafe { entry.setTarget(Some(target)) });
                menu.addItem(&entry);
            }
        });
    }

    /// Pops up an extension's own menu for its toolbar button at `at`, as `show_menu` places it; WebKit runs the
    /// picked item. Nothing when the extension adds none.
    pub fn show_action_menu(&self, id: &str, store_id: &str, tab_id: Option<&str>, at: (f64, f64)) {
        let items = self.extensions.action_menu(id, store_id, tab_id);
        if !items.is_empty() {
            self.pop_up_menu(at, |menu, _| items.iter().for_each(|item| menu.addItem(item)));
        }
    }

    fn pop_up_menu(&self, at: (f64, f64), fill: impl FnOnce(&NSMenu, MainThreadMarker)) {
        let Some(content) = self.content.clone() else {
            return;
        };
        let mtm = MainThreadMarker::new().expect("menus are shown on the main thread");
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!(""));
        // Items keep the enabled state they were given, extensions' disabled ones included.
        menu.setAutoenablesItems(false);
        // The 13pt the chrome uses, not AppKit's larger default menu font.
        unsafe { menu.setFont(Some(&NSFont::menuFontOfSize(13.0))) };
        fill(&menu, mtm);
        let y = if content.isFlipped() { at.1 } else { content.bounds().size.height - at.1 };
        let window_no = self.window_no;
        // Off the run loop: a menu's tracking loop inside an event handler would re-enter the UI.
        let show = RcBlock::new(move || {
            CONTEXT_MENU_WINDOW.set(window_no);
            menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(at.0, y), Some(&content));
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }

    /// Shows a native popover of `content` by `anchor` (window coordinates), or updates the one open under `key`.
    /// A `transient` one closes on any press outside it.
    pub fn present_popover(&self, key: u64, anchor: &LogicalRect, edge: crate::Edge, width: f64, transient: bool, content: &crate::Node) {
        if let Some(view) = &self.content {
            crate::popover::present(self.window_no, view, key, anchor, edge, width, transient, content);
        }
    }

    pub fn close_popover(&self) {
        crate::popover::close();
    }

    pub fn popover_shown(&self) -> bool {
        crate::popover::is_shown()
    }

    /// Whether the popover under `key` just closed, so the click that closed it doesn't reopen it.
    pub fn popover_just_closed(&self, key: u64) -> bool {
        crate::popover::just_closed(key)
    }

    /// Shows a native sheet of `content` on this window, or updates the one open under `key`.
    pub fn present_sheet(&self, key: u64, width: f64, content: &crate::Node) {
        // Over settings while it is open: that is where the button opening it was pressed.
        if let Some(window) = crate::popover::native_window().or_else(|| self.content.as_ref().and_then(|view| view.window())) {
            crate::popover::present_sheet(self.window_no, &window, key, width, content);
        }
    }

    pub fn close_sheet(&self) {
        crate::popover::close_sheet(Some(self.window_no));
    }

    /// Shows `content` in a native window titled `title`, or updates the one open under `key`.
    pub fn present_window(&self, key: u64, title: &str, width: f64, content: &crate::Node) {
        if let Some(window) = self.content.as_ref().and_then(|view| view.window()) {
            crate::popover::present_window(self.window_no, &window, key, title, width, content);
        }
    }

    pub fn close_window(&self) {
        crate::popover::close_window(Some(self.window_no));
    }

    /// Shows `content` on a floating glass panel centred `top` points below this window's top, or updates it.
    pub fn present_panel(&self, key: u64, width: f64, top: f64, content: &crate::Node) {
        self.float(crate::Float::Palette, key, width, crate::Place::Top { x: None, y: top }, false, content);
    }

    pub fn close_panel(&self) {
        crate::popover::close_float(crate::Float::Palette, Some(self.window_no), false);
    }

    /// Shows clickable rows on a glass panel whose top-left is `at` (window coordinates), never taking key from
    /// the field being typed in; or updates them.
    pub fn show_list(&self, key: u64, at: (f64, f64), width: f64, content: &crate::Node) {
        self.float(crate::Float::List, key, width, crate::Place::Top { x: Some(at.0), y: at.1 }, false, content);
    }

    pub fn close_list(&self) {
        crate::popover::close_float(crate::Float::List, Some(self.window_no), false);
    }

    /// Shows the find bar on a glass panel whose top-left is `at` (window coordinates), taking key when it opens;
    /// or updates and moves it.
    pub fn show_find(&self, at: (f64, f64), width: f64, content: &crate::Node) {
        self.float(crate::Float::Find, 1, width, crate::Place::Top { x: Some(at.0), y: at.1 }, false, content);
    }

    pub fn close_find(&self) {
        crate::popover::close_float(crate::Float::Find, Some(self.window_no), false);
    }

    /// Puts the caret back in the find bar's field.
    pub fn focus_find(&self) {
        crate::popover::focus_float(crate::Float::Find, self.window_no);
    }

    /// Shows `text` in a glass toast at the bottom of this window, fading in when `animate`.
    pub fn show_toast(&self, text: &str, animate: bool) {
        if let Some(window) = self.content.as_ref().and_then(|view| view.window()) {
            crate::popover::show_toast(self.window_no, &window, text, animate);
        }
    }

    pub fn hide_toast(&self, animate: bool) {
        crate::popover::close_float(crate::Float::Toast, Some(self.window_no), animate);
    }

    fn float(&self, kind: crate::Float, key: u64, width: f64, place: crate::Place, animate: bool, content: &crate::Node) {
        if let Some(window) = self.content.as_ref().and_then(|view| view.window()) {
            crate::popover::present_float(kind, self.window_no, &window, key, width, place, animate, content);
        }
    }

    /// A reopened closed tab (`tab_id`, now showing `url`) gets back the history it had when closed.
    pub fn restore_closed(&mut self, url: &str, tab_id: &str) {
        let Some(at) = self.closed_states.iter().rposition(|(closed, _)| closed == url) else {
            return;
        };
        let (_, state) = self.closed_states.remove(at);
        match self.tabs.get(tab_id) {
            Some(live) => unsafe { live.view.setInteractionState(Some(&state)) },
            None => {
                self.saved_states.insert(tab_id.to_string(), state);
            }
        }
    }

    /// Downloads `url` with tab `tab_id`'s cookies (or any open page's), as Retry does; false with no page to use.
    pub fn download(&self, tab_id: &str, url: &str) -> bool {
        let (Some(live), Some(address)) = (self.tabs.get(tab_id).or_else(|| self.tabs.values().next()), NSURL::URLWithString(&NSString::from_str(url))) else {
            return false;
        };
        let (events, tab) = (self.events_tx.clone(), tab_id.to_string());
        let block = RcBlock::new(move |download: NonNull<WKDownload>| {
            track_download(unsafe { download.as_ref() }, events.clone(), tab.clone(), None);
        });
        unsafe { live.view.startDownloadUsingRequest_completionHandler(&NSURLRequest::requestWithURL(&address), &block) };
        true
    }

    /// Asks tab `tab_id`'s page whether it may close (its `beforeunload`, via Safari's private `_tryClose`).
    /// `false`: the page is deciding, and sends `CloseTab` once it agrees (or after WebKit's timeout).
    pub fn try_close(&self, tab_id: &str) -> bool {
        self.tabs.get(tab_id).is_none_or(|live| unsafe { msg_send![&*live.view, _tryClose] })
    }

    /// Whether the user typed into tab `tab_id`'s current page, which suspending it would throw away.
    pub fn has_edits(&self, tab_id: &str) -> bool {
        self.tabs.get(tab_id).is_some_and(|live| EDITED.with_borrow(|edited| edited.contains(&(Retained::as_ptr(&live.view) as usize))))
    }

    /// Whether ⌘ is held now, for a click that opens in a new tab with it.
    pub fn command_held(&self) -> bool {
        NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command)
    }

    /// While on, every key press goes to this window as `EngineEvent::RecordedKey` instead of running anything.
    pub fn record_keys(&self, on: bool) {
        RECORDING.set(on.then_some(self.window_no));
    }

    /// Replaces the text in the open popover's or sheet's field `field`.
    pub fn set_popover_field(&self, field: u32, text: &str) {
        crate::popover::set_field(field, text);
    }

    /// Load progress in 0..=1 while the tab's page is loading.
    pub fn progress(&self, tab_id: &str) -> Option<f64> {
        let live = self.tabs.get(tab_id)?;
        unsafe { live.view.isLoading() }.then(|| unsafe { live.view.estimatedProgress() })
    }

    /// Fades the page view.
    pub fn set_alpha(&mut self, tab_id: &str, alpha: f64) {
        // Runs every frame for every page; most frames change nothing.
        if let Some(live) = self.tabs.get(tab_id).filter(|live| live.view.alphaValue() != alpha) {
            live.view.setAlphaValue(alpha);
        }
        if let Some(home) = self.homes.get(tab_id).filter(|home| home.alphaValue() != alpha && self.owns(home)) {
            home.setAlphaValue(alpha);
        }
    }

    /// Whether tab `tab_id` has a new tab page here (rather than a page or nothing).
    pub fn has_home(&self, tab_id: &str) -> bool {
        self.homes.contains_key(tab_id)
    }

    /// Whether tab `tab_id` shows a web page here (not a new tab page or a terminal).
    pub fn has_page(&self, tab_id: &str) -> bool {
        !self.homes.contains_key(tab_id) && self.tabs.contains_key(tab_id)
    }

    /// Shrinks window `tab_id` (its page, and frame `frame_key` over it) a little toward `chip` and fades it out
    /// (`into`), or the reverse; both rects in the content, top-left origin.
    /// Core Animation moves the views' layers, so nothing lays out again in flight, as when macOS minimizes a window.
    /// Flown in, it stays out of sight until hidden; showing it again drops that.
    pub fn morph_window(&mut self, tab_id: &str, frame_key: &str, shell: LogicalRect, chip: LogicalRect, into: bool) {
        let Some(content) = self.content.clone() else {
            return;
        };
        let page = match self.homes.get(tab_id).filter(|home| self.owns(home)) {
            Some(home) => Some(home.clone()),
            None => self.tabs.get(tab_id).filter(|live| !in_fullscreen(&live.view)).map(|live| Retained::into_super(live.view.clone())),
        };
        let frame = self.frames.get(frame_key).map(|view| Retained::into_super(view.clone()));
        let height = content.bounds().size.height;
        // Centres in the content's own coordinates (bottom-left origin), where the views' frames are.
        let centre = |rect: &LogicalRect| (rect.x + rect.width / 2., height - rect.y - rect.height / 2.);
        let (from, to) = (centre(&shell), centre(&chip));
        let scale = MORPH_SCALE;
        // Only a nudge toward the shelf, so it reads as going there without flying across the stage.
        let to = (from.0 + (to.0 - from.0) * MORPH_DRIFT, from.1 + (to.1 - from.1) * MORPH_DRIFT);
        for view in [page, frame].into_iter().flatten() {
            let Some(layer) = view.layer() else {
                continue;
            };
            // The layer turns about its anchor: shrink about the shell's centre, then carry that onto the chip's.
            let (origin, size, anchor) = (view.frame().origin, view.frame().size, layer.anchorPoint());
            let pivot = (origin.x + anchor.x * size.width, origin.y + anchor.y * size.height);
            let moved = CATransform3D {
                m11: scale, m12: 0., m13: 0., m14: 0.,
                m21: 0., m22: scale, m23: 0., m24: 0.,
                m31: 0., m32: 0., m33: 1., m34: 0.,
                m41: (1. - scale) * (from.0 - pivot.0) + (to.0 - from.0),
                m42: (1. - scale) * (from.1 - pivot.1) + (to.1 - from.1),
                m43: 0., m44: 1.,
            };
            let rest = CATransform3D { m11: 1., m22: 1., m41: 0., m42: 0., ..moved };
            let (start, end) = if into { (rest, moved) } else { (moved, rest) };
            let duration = if into { MORPH_IN } else { MORPH_OUT };
            let ease = CAMediaTimingFunction::functionWithName(unsafe { kCAMediaTimingFunctionEaseOut });
            let fly = CABasicAnimation::animationWithKeyPath(Some(ns_string!("transform")));
            fly.setDuration(duration);
            fly.setTimingFunction(Some(&ease));
            let fade = CABasicAnimation::animationWithKeyPath(Some(ns_string!("opacity")));
            fade.setDuration(duration);
            fade.setTimingFunction(Some(&ease));
            let full = NSNumber::new_f32(layer.opacity());
            let none = NSNumber::new_f32(0.);
            unsafe {
                fly.setFromValue(Some(&NSValue::valueWithCATransform3D(start)));
                fly.setToValue(Some(&NSValue::valueWithCATransform3D(end)));
                fade.setFromValue(Some(if into { &full } else { &none }));
                fade.setToValue(Some(if into { &none } else { &full }));
            }
            for animation in [&*fly, &**fade] {
                if into {
                    animation.setFillMode(unsafe { kCAFillModeForwards });
                    animation.setRemovedOnCompletion(false);
                } else {
                    animation.setFillMode(unsafe { kCAFillModeBackwards });
                }
            }
            layer.addAnimation_forKey(&fly, Some(ns_string!("morph")));
            layer.addAnimation_forKey(&fade, Some(ns_string!("morph-fade")));
        }
    }

    /// How far down tab `tab_id`'s page its title strip covers it, as Safari's toolbar does: the page lays out below
    /// it and scrolls up under it. 0 when the page starts below the strip. A new tab page leaves room for it itself.
    pub fn set_page_top(&mut self, tab_id: &str, top: f64) {
        if let Some(home) = self.homes.get(tab_id).filter(|home| self.owns(home)) {
            round_corners(home, top > 0.);
            return;
        }
        let Some(live) = self.tabs.get(tab_id).filter(|live| !in_fullscreen(&live.view)) else {
            return;
        };
        if unsafe { live.view.obscuredContentInsets() }.top != top {
            unsafe { live.view.setObscuredContentInsets(objc2_foundation::NSEdgeInsets { top, left: 0., bottom: 0., right: 0. }) };
        }
        round_corners(&live.view, top > 0.);
    }

    /// Opens WebKit's native Web Inspector for the tab (private `_inspector`; needs developer extras on).
    pub fn inspect(&mut self, tab_id: &str) {
        let Some(live) = self.tabs.get(tab_id) else {
            return;
        };
        if !live.view.respondsToSelector(sel!(_inspector)) {
            return;
        }
        unsafe {
            let inspector: *mut AnyObject = msg_send![&*live.view, _inspector];
            if let Some(inspector) = inspector.as_ref() {
                let _: () = msg_send![inspector, show];
            }
        }
    }

    pub fn print(&mut self, tab_id: &str) {
        let Some(live) = self.tabs.get(tab_id) else {
            return;
        };
        let Some(window) = live.view.window() else {
            return;
        };
        let operation = unsafe { live.view.printOperationWithPrintInfo(&NSPrintInfo::sharedPrintInfo()) };
        // WebKit's print view starts zero-sized and prints blank pages unless given the page's size.
        if let Some(view) = operation.view() {
            view.setFrame(live.view.bounds());
        }
        unsafe {
            operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(&window, None, None, std::ptr::null_mut())
        };
    }

    /// Writes `area` of the page to `path` as PNG; see `screenshot::capture`.
    pub fn screenshot(&mut self, tab_id: &str, area: ScreenshotArea, path: PathBuf) {
        if let Some(live) = self.tabs.get(tab_id) {
            crate::screenshot::capture(live.view.clone(), self.events_tx.clone(), area, path);
        }
    }

    pub fn load_html(&mut self, tab_id: &str, html: &str, base_url: Option<&str>) {
        let Some(live) = self.tabs.get(tab_id) else {
            return;
        };
        let base = base_url.and_then(|url| NSURL::URLWithString(&NSString::from_str(url)));
        unsafe {
            live.view.loadHTMLString_baseURL(&NSString::from_str(html), base.as_deref());
        }
    }

    /// Replaces the app shortcuts in every window; empty pauses them (while one is being recorded).
    pub fn set_shortcuts(&mut self, keys: Vec<(String, Shortcut)>) {
        KEYMAP.with_borrow_mut(|map| *map = keys.into_iter().collect());
        if let Some(mtm) = MainThreadMarker::new() {
            refresh_menu_keys(mtm);
        }
    }

    /// Zoom, user agent and inspector apply to open tabs; the rest to tabs created afterwards.
    pub fn set_settings(&mut self, settings: EngineSettings) {
        self.https_only.store(settings.https_only, Ordering::Relaxed);
        self.extensions.set_inspectable(settings.inspectable);
        for live in self.tabs.values() {
            apply_view_settings(&live.view, &settings);
        }
        self.settings = settings;
    }

    /// While a chrome modal is open, pages stay visible but dimmed and stop taking clicks.
    pub fn set_modal(&mut self, on: bool) {
        with_window(self.window_no, |state| state.modal = on);
        // Dim layers live inside each page view: sibling views do not reliably draw over WebKit's layers.
        self.dimmers.retain(|id, dimmer| {
            let keep = on && self.tabs.contains_key(id);
            if !keep {
                dimmer.removeFromSuperview();
            }
            keep
        });
        let Some(mtm) = MainThreadMarker::new().filter(|_| on) else {
            return;
        };
        for (id, live) in &self.tabs {
            if self.dimmers.contains_key(id) {
                continue;
            }
            let dimmer = NSView::initWithFrame(NSView::alloc(mtm), live.view.bounds());
            dimmer.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            dimmer.setWantsLayer(true);
            if let Some(layer) = dimmer.layer() {
                layer.setBackgroundColor(Some(&CGColor::new_generic_gray(0.0, 0.45)));
            }
            live.view.addSubview(&dimmer);
            self.dimmers.insert(id.clone(), dimmer);
        }
    }

    /// Removes cookies, caches and site storage from one profile's data store.
    pub fn clear_site_data(&mut self, data_store_id: &str) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Ok(store) = data_store(data_store_id, mtm) else {
            return;
        };
        let block = RcBlock::new(|| {});
        unsafe {
            store.removeDataOfTypes_modifiedSince_completionHandler(
                &WKWebsiteDataStore::allWebsiteDataTypes(mtm),
                &NSDate::distantPast(),
                &block,
            );
        }
    }

    /// Forces the app (and so every page's prefers-color-scheme) light or dark; None follows the system.
    pub fn set_appearance(&mut self, dark: Option<bool>) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let appearance = dark.and_then(|dark| {
            NSAppearance::appearanceNamed(unsafe { if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua } })
        });
        NSApplication::sharedApplication(mtm).setAppearance(appearance.as_deref());
    }

    /// Tells WebKit where to write a download it is holding (see `EngineEvent::Download`); `None` cancels it.
    pub fn save_download(&mut self, download: u64, path: Option<&Path>) {
        let Some(choose) = DOWNLOADS.with_borrow_mut(|downloads| downloads.get_mut(&download).and_then(|entry| entry.choose.take())) else {
            return;
        };
        match path {
            Some(path) => {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                choose.call((Retained::as_ptr(&url).cast_mut(),));
            }
            None => choose.call((std::ptr::null_mut(),)),
        }
    }

    /// Stops a running download; it ends as `DownloadDone` with "Cancelled".
    pub fn cancel_download(&mut self, download: u64) {
        // Removed first so WebKit's own failure callback finds nothing and isn't reported twice.
        let Some(entry) = DOWNLOADS.with_borrow_mut(|downloads| downloads.remove(&download)) else {
            return;
        };
        let bytes = download_progress(&entry.download).completedUnitCount().max(0) as u64;
        unsafe { entry.download.cancel(None) };
        let _ = entry.events.send(EngineEvent::DownloadDone { download, bytes, error: Some("Cancelled".into()) });
    }

    /// Bytes written so far and the expected total, while WebKit runs the download.
    pub fn download_bytes(&self, download: u64) -> Option<(u64, Option<u64>)> {
        let progress = DOWNLOADS.with_borrow(|downloads| downloads.get(&download).map(|entry| download_progress(&entry.download)))?;
        let total = progress.totalUnitCount();
        Some((progress.completedUnitCount().max(0) as u64, (total > 0).then_some(total as u64)))
    }

    /// Answers a waiting camera/microphone request; an unknown or already answered one is ignored.
    pub fn answer_permission(&mut self, request: u64, allow: bool) {
        if let Some(handler) = ASKS.with_borrow_mut(|asks| asks.remove(&request)) {
            handler.call((if allow { WKPermissionDecision::Grant } else { WKPermissionDecision::Deny },));
        }
    }

    /// Answers a page dialog: OK (with prompt's text) or cancel; an unknown or already answered one is ignored.
    pub fn answer_dialog(&mut self, request: u64, ok: bool, text: &str) {
        match DIALOGS.with_borrow_mut(|dialogs| dialogs.remove(&request)) {
            Some(DialogReply::Done(reply)) => reply.call(()),
            Some(DialogReply::Bool(reply)) => reply.call((Bool::new(ok),)),
            Some(DialogReply::Text(reply)) => {
                let text = ok.then(|| NSString::from_str(text));
                reply.call((text.as_ref().map_or(std::ptr::null_mut(), |text| Retained::as_ptr(text).cast_mut()),));
            }
            Some(DialogReply::Open(url)) if ok => {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
            Some(DialogReply::Open(_)) | None => {}
        }
    }

    /// Answers a password- or store-script message with JSON (`null` when there is nothing to say).
    pub fn answer_script(&mut self, request: u64, json: &str) {
        if let Some(reply) = SCRIPT_ASKS.with_borrow_mut(|asks| asks.remove(&request)) {
            reply_json(&reply, json);
        }
    }

    pub fn set_permissions(&mut self, entries: Vec<(String, String, String)>) {
        let mut map = self.permissions.lock().unwrap_or_else(PoisonError::into_inner);
        map.clear();
        for (origin, kind, decision) in entries {
            map.insert(format!("{origin}\n{kind}"), decision);
        }
    }

    /// `notches` are (outer corner, arc centre) points of rounded-corner slivers that also show the page.
    /// Areas (window coordinates, top-left origin) that hit-test to the chrome even over a page.
    pub fn set_grab_zones(&mut self, zones: &[LogicalRect]) {
        let Some(content) = &self.content else {
            return;
        };
        let height = content.bounds().size.height;
        let rects = zones
            .iter()
            .map(|zone| NSRect::new(NSPoint::new(zone.x, height - zone.y - zone.height), NSSize::new(zone.width, zone.height)))
            .collect();
        with_window(self.window_no, |state| state.grabs = rects);
    }

    pub fn set_page_holes(&mut self, holes: &[Hole], notches: &[Notch]) {
        let Some(chrome) = &self.chrome else {
            return;
        };
        let Some(content) = &self.content else {
            return;
        };
        let size = content.bounds().size;
        if self
            .placed_holes
            .as_ref()
            .is_some_and(|(old, old_notches, old_size)| old.as_slice() == holes && old_notches.as_slice() == notches && *old_size == size)
        {
            return;
        }
        chrome.setWantsLayer(true);
        let Some(host) = chrome.layer() else {
            return;
        };
        self.placed_holes = Some((holes.to_vec(), notches.to_vec(), size));
        let height = size.height;
        let mut placed = Vec::with_capacity(holes.len());
        for (tab_id, hole) in holes {
            let rect = NSRect::new(
                NSPoint::new(hole.x, height - hole.y - hole.height.max(1.0)),
                NSSize::new(hole.width.max(1.0), hole.height.max(1.0)),
            );
            placed.push(PageHole { tab_id: tab_id.clone(), rect });
        }
        let rects = placed.iter().map(|hole| hole.rect).collect::<Vec<_>>();
        with_window(self.window_no, |state| state.holes = placed);
        // Mask changes must land in the same frame as the layout, not animate in.
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        unsafe {
            let shape = CAShapeLayer::new();
            let path = CGMutablePath::new();
            let bounds = chrome.bounds();
            CGMutablePath::add_rect(Some(&path), std::ptr::null(), bounds);
            {
                for hole in rects {
                    let local = chrome.convertRect_fromView(hole, Some(content));
                    let rect = if chrome.isFlipped() == host.isGeometryFlipped() {
                        local
                    } else {
                        NSRect::new(
                            NSPoint::new(local.origin.x, bounds.size.height - local.origin.y - local.size.height),
                            local.size,
                        )
                    };
                    CGMutablePath::add_rect(Some(&path), std::ptr::null(), rect);
                }
            }
            let flip = chrome.isFlipped() != host.isGeometryFlipped();
            let point = |(x, y): (f64, f64)| {
                let local = chrome.convertPoint_fromView(NSPoint::new(x, height - y), Some(content));
                (local.x, if flip { bounds.size.height - local.y } else { local.y })
            };
            for &(corner, center) in notches {
                let (ox, oy) = point(corner);
                let (cx, cy) = point(center);
                let radius = (ox - cx).abs();
                CGMutablePath::move_to_point(Some(&path), std::ptr::null(), ox, cy);
                CGMutablePath::add_arc_to_point(Some(&path), std::ptr::null(), ox, oy, cx, oy, radius);
                CGMutablePath::add_line_to_point(Some(&path), std::ptr::null(), ox, oy);
                CGMutablePath::close_subpath(Some(&path));
            }
            shape.setPath(Some(&path));
            shape.setFillRule(kCAFillRuleEvenOdd);
            shape.setFrame(bounds);
            host.setMask(Some(&shape));
        }
        CATransaction::commit();
    }

    /// Orders windows back to front, directly below the root view: each one's page (by tab id), then its
    /// frame (by frame key) over it.
    pub fn stack_tabs(&mut self, windows: &[(String, String)]) {
        let ids = windows.iter().flat_map(|(page, frame)| [page.clone(), frame.clone()]).collect::<Vec<_>>();
        // Restacking re-adds views to our window, which would pull a fullscreen page out of WebKit's.
        if self.stacked == ids || self.tabs.values().any(|live| in_fullscreen(&live.view)) {
            return;
        }
        self.stacked = ids;
        for (page, frame) in windows {
            if let Some(home) = self.homes.get(page) {
                if self.owns(home) {
                    self.insert_below_chrome(home);
                }
            } else if let Some(live) = self.tabs.get(page) {
                self.insert_below_chrome(&live.view);
            }
            if let Some(view) = self.frames.get(frame) {
                self.insert_below_chrome(view);
            }
        }
    }

    /// Shows browser window frame `key` as `style` says, with `strip` in its title strip; `stack_tabs` orders it
    /// above its page.
    pub fn set_window_frame(&mut self, key: &str, style: crate::FrameStyle, strip: &crate::Node) {
        let (Some(mtm), Some(content)) = (MainThreadMarker::new(), self.content.clone()) else {
            return;
        };
        let view = match self.frames.get(key) {
            Some(view) => view.clone(),
            None => {
                let view = crate::frame::NxFrameView::new(mtm, key, self.window_no, style.clone());
                self.insert_below_chrome(&view);
                self.frames.insert(key.to_string(), view.clone());
                // Not yet in its place among the pages.
                self.stacked.clear();
                view
            }
        };
        view.apply(style, content.bounds().size.height);
        // Stretched, so resizing the window lays the strip out again rather than rebuilding it.
        crate::popover::embed(self.window_no, &self.frame_key(key), view.strip(), 0., true, strip);
    }

    /// Moves window frame `key` to `shell` as its page moves, in the same pass, so the two never part.
    pub fn place_window_frame(&self, key: &str, shell: LogicalRect) {
        if let (Some(view), Some(content)) = (self.frames.get(key), &self.content) {
            let style = crate::FrameStyle { shell, ..view.style() };
            view.apply(style, content.bounds().size.height);
        }
    }

    /// Shows where a dragged window would snap to, `rect` in the window (top-left origin), or nothing; a light tint
    /// over whatever is there rather than glass, which would blur away the window being dragged.
    pub fn set_snap(&mut self, rect: Option<LogicalRect>, radius: f64, accent: [f64; 4]) {
        let (Some(mtm), Some(content)) = (MainThreadMarker::new(), self.content.clone()) else {
            return;
        };
        let Some(rect) = rect else {
            if let Some(view) = self.snap.take() {
                view.removeFromSuperview();
            }
            return;
        };
        let frame = NSRect::new(NSPoint::new(rect.x, content.bounds().size.height - rect.y - rect.height), NSSize::new(rect.width, rect.height));
        let fresh = self.snap.is_none();
        let view = self.snap.get_or_insert_with(|| {
            let view = NSView::new(mtm);
            view.setWantsLayer(true);
            if let Some(layer) = view.layer() {
                let [r, g, b, _] = accent;
                layer.setCornerRadius(radius);
                layer.setBorderWidth(2.);
                layer.setBorderColor(Some(&CGColor::new_srgb(r, g, b, 0.9)));
                layer.setBackgroundColor(Some(&CGColor::new_srgb(r, g, b, 0.2)));
            }
            match &self.chrome {
                Some(chrome) => content.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, Some(chrome)),
                None => content.addSubview(&view),
            }
            view.setFrame(frame);
            view.setAlphaValue(0.);
            view
        });
        // Fades in where it first shows, then glides from target to target.
        if fresh || view.frame() != frame {
            let view = view.clone();
            let changes = RcBlock::new(move |context: std::ptr::NonNull<objc2_app_kit::NSAnimationContext>| {
                let context = unsafe { context.as_ref() };
                context.setDuration(0.16);
                context.setAllowsImplicitAnimation(true);
                view.setFrame(frame);
                view.setAlphaValue(1.);
            });
            objc2_app_kit::NSAnimationContext::runAnimationGroup_completionHandler(&changes, None);
        }
    }

    /// Drops the window frames not named in `keep`.
    pub fn keep_window_frames(&mut self, keep: &[String]) {
        // Not one being pressed (a window carried off mid-drag): it is still getting that drag, so it only goes clear.
        for (key, view) in &self.frames {
            if !keep.contains(key) && view.pressed() {
                view.setAlphaValue(0.);
            }
        }
        let gone = self.frames.iter().filter(|(key, view)| !keep.contains(key) && !view.pressed()).map(|(key, _)| key.clone()).collect::<Vec<_>>();
        for key in gone {
            if let Some(view) = self.frames.remove(&key) {
                view.removeFromSuperview();
            }
            crate::popover::unembed(&self.frame_key(&key));
        }
    }

    /// Where window frame `key`'s clickable items sit in the window (top-left origin), by their action.
    pub fn frame_items(&self, key: &str) -> Vec<(u32, LogicalRect)> {
        crate::popover::embed_items(&self.frame_key(key))
    }

    /// Puts the caret in window frame `key`'s text field (its address bar), all of it selected.
    pub fn focus_frame_field(&self, key: &str) {
        crate::popover::focus_embed(&self.frame_key(key), true);
    }

    /// Puts the caret in native chrome `key`'s text field (a space being renamed).
    pub fn focus_bar_field(&self, key: &str) {
        crate::popover::focus_embed(&self.bar_key(key), false);
    }

    /// How many clicks the last press released on a native item made: 2 for a double-click.
    pub fn last_clicks(&self) -> isize {
        crate::popover::last_clicks()
    }

    fn frame_key(&self, key: &str) -> String {
        format!("frame:{}:{key}", self.window_no)
    }

    /// Shows `content` as tab `tab_id`'s new tab page, laid out `width` wide on `background` (sRGB with alpha);
    /// it goes where `place_tab` puts the tab, like a page.
    pub fn set_home(&mut self, tab_id: &str, width: f64, content: &crate::Node) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let container = match self.homes.get(tab_id) {
            Some(container) => container.clone(),
            None => {
                let container = NSView::new(mtm);
                container.setWantsLayer(true);
                round_corners(&container, false);
                container.setHidden(true);
                // The title strips' material, as terminals have, under a view the page's controls fill.
                let material = NSVisualEffectView::new(mtm);
                material.setMaterial(NSVisualEffectMaterial::Sidebar);
                material.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
                for child in [Retained::into_super(material), NSView::new(mtm)] {
                    child.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
                    container.addSubview(&child);
                }
                self.homes.insert(tab_id.to_string(), container.clone());
                if let Some(Some(frame)) = self.home_frames.get(tab_id).copied() {
                    self.show_home(&container, frame);
                }
                container
            }
        };
        if let Some(page) = container.subviews().lastObject() {
            crate::popover::embed(self.window_no, tab_id, &page, width, true, content);
        }
    }

    /// Shows `screen` as terminal tab `tab_id`'s page; it goes where `place_tab` puts the tab, like a new tab page.
    /// A terminal outlives its window (a torn-off tab keeps its shell), so its screen moves into this one.
    pub fn set_screen(&mut self, tab_id: &str, screen: &crate::TermSurface) {
        let view = screen.view(tab_id);
        if self.homes.get(tab_id).is_some_and(|home| *home == view) && self.owns(&view) {
            return;
        }
        if !self.owns(&view) {
            view.removeFromSuperview();
        }
        round_corners(&view, false);
        view.setHidden(true);
        self.homes.insert(tab_id.to_string(), view.clone());
        if let Some(Some(frame)) = self.home_frames.get(tab_id).copied() {
            self.show_home(&view, frame);
        }
    }

    /// Whether `view` is in this window, or in none: a terminal's screen another window took over is that one's.
    fn owns(&self, view: &NSView) -> bool {
        view.window().is_none_or(|window| window.windowNumber() == self.window_no)
    }

    /// Drops the new tab pages of tabs not in `keep` (navigated away, closed, or in another space).
    pub fn keep_homes(&mut self, keep: &[String]) {
        let gone = self.homes.keys().filter(|id| !keep.contains(id)).cloned().collect::<Vec<_>>();
        for id in gone {
            if let Some(container) = self.homes.remove(&id).filter(|container| self.owns(container)) {
                container.removeFromSuperview();
            }
            self.home_frames.remove(&id);
            crate::popover::unembed(&id);
        }
    }

    /// Puts the caret in tab `tab_id`'s new tab page search field.
    pub fn focus_home(&self, tab_id: &str) {
        crate::popover::focus_embed(tab_id, false);
    }

    /// Where native text field `field` sits in the window (top-left origin), for a list to hang from it.
    pub fn field_frame(&self, field: u32) -> Option<LogicalRect> {
        crate::popover::field_frame(field)
    }

    fn show_home(&mut self, container: &NSView, frame: NSRect) {
        if container.frame() != frame {
            container.setFrame(frame);
        }
        if container.isHidden() {
            container.setHidden(false);
            unmorph(container);
        }
        if unsafe { container.superview() }.is_none() {
            self.insert_below_chrome(container);
            // Inserted over every window's frame: `stack_tabs` puts it back under its own.
            self.stacked.clear();
        }
    }

    /// Shows `content` as native chrome `key` at `frame` (top-left origin), over the root view; on Liquid Glass
    /// with corner `radius` when given. A `frame` 0 wide fits the content, ending at `frame.x`. Rebuilt only when the
    /// content or size changes; returns the width it took.
    /// Puts the window's close, minimize and zoom buttons in a row whose top-left is `at`, or in a column whose
    /// top centre is `at`; returns the y where they end. Each frame, as AppKit lays them out again on resizes and
    /// fullscreen. Left alone in fullscreen, where AppKit shows them in its own title bar.
    pub fn place_traffic_lights(&self, at: (f64, f64), column: bool) -> f64 {
        const GAP: f64 = 6.;
        const SIZE: f64 = 14.;
        let end = at.1 + if column { 3. * SIZE + 2. * GAP } else { SIZE };
        let Some(window) = self.content.as_ref().and_then(|view| view.window()) else {
            return end;
        };
        if window.styleMask().contains(NSWindowStyleMask::FullScreen) {
            return end;
        }
        let buttons = [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton].map(|kind| window.standardWindowButton(kind));
        let [Some(close), Some(minimize), Some(zoom)] = buttons else {
            return end;
        };
        // The buttons' own view, and the container AppKit sizes to the title bar; they only take clicks inside it.
        let Some(container) = (unsafe { close.superview() }).and_then(|row| unsafe { row.superview() }) else {
            return end;
        };
        let size = close.frame().size;
        let height = end + at.1;
        let window_h = window.frame().size.height;
        let frame = NSRect::new(NSPoint::new(0., window_h - height), NSSize::new(window.frame().size.width, height));
        let mut moved = container.frame() != frame;
        if moved {
            container.setFrame(frame);
        }
        // AppKit's title bar is not flipped: y runs up from the container's foot.
        let lights = [close, minimize, zoom];
        for (index, button) in lights.iter().enumerate() {
            let step = index as f64 * (if column { size.height } else { size.width } + GAP);
            let origin = if column {
                NSPoint::new(at.0 - size.width / 2., height - at.1 - size.height - step)
            } else {
                NSPoint::new(at.0 + step, height - at.1 - size.height)
            };
            if button.frame().origin != origin {
                button.setFrameOrigin(origin);
                moved = true;
            }
        }
        if moved {
            container.updateTrackingAreas();
            lights.iter().for_each(|button| button.updateTrackingAreas());
        }
        end
    }

    pub fn set_bar(&mut self, key: &str, frame: LogicalRect, radius: Option<f64>, content: &crate::Node) -> f64 {
        let (Some(mtm), Some(view)) = (MainThreadMarker::new(), self.content.clone()) else {
            return frame.width;
        };
        let (placed, holder) = match self.bars.get(key) {
            Some(bar) => bar.clone(),
            None => {
                let holder = NSView::new(mtm);
                // Presses on its empty space go on to the root view beneath (the title bar's drag area).
                let placed = crate::frame::NxPassView::new(mtm);
                let inner = match radius {
                    Some(radius) => {
                        let glass = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), NSRect::ZERO);
                        glass.setCornerRadius(radius);
                        glass.setContentView(Some(&holder));
                        Retained::into_super(glass)
                    }
                    None => holder.clone(),
                };
                inner.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
                placed.addSubview(&inner);
                let placed = Retained::into_super(placed);
                match &self.chrome {
                    Some(chrome) => view.addSubview_positioned_relativeTo(&placed, NSWindowOrderingMode::Above, Some(chrome)),
                    None => view.addSubview(&placed),
                }
                self.bars.insert(key.to_string(), (placed.clone(), holder.clone()));
                (placed, holder)
            }
        };
        let glass = placed.subviews().firstObject();
        if let (Some(radius), Some(glass)) = (radius, glass.as_deref().and_then(|view| view.downcast_ref::<NSGlassEffectView>())) {
            if glass.cornerRadius() != radius {
                glass.setCornerRadius(radius);
            }
        }
        let fit = frame.width <= 0.;
        // A sized bar stretches to its frame, so moving or resizing it (a dragged card) rebuilds nothing.
        let embedded = crate::popover::embed(self.window_no, &self.bar_key(key), &holder, frame.width.max(0.), !fit, content);
        if let (crate::popover::Embedded::Rebuilt, false, Some(inner)) = (embedded, fit, holder.subviews().firstObject()) {
            // Spacers fill the bar's height too (a dragged card centres its content), but content of a set height keeps it.
            let bottom = inner.bottomAnchor().constraintEqualToAnchor(&holder.bottomAnchor());
            bottom.setPriority(objc2_app_kit::NSLayoutPriorityDefaultHigh);
            bottom.setActive(true);
        }
        let width = match holder.subviews().firstObject() {
            Some(inner) if fit && embedded != crate::popover::Embedded::Same => inner.fittingSize().width,
            _ if fit => placed.frame().size.width,
            _ => frame.width,
        };
        let x = if fit { frame.x - width } else { frame.x };
        let height = view.bounds().size.height;
        let rect = NSRect::new(NSPoint::new(x, height - frame.y - frame.height), NSSize::new(width, frame.height));
        if placed.frame() != rect {
            placed.setFrame(rect);
            if let Some(inner) = placed.subviews().firstObject() {
                inner.setFrame(placed.bounds());
            }
        }
        width
    }

    /// `set_bar` without glass: flush with the window on the sidebar material, a hairline down its trailing edge,
    /// as a Mac sidebar sits.
    pub fn set_sidebar(&mut self, key: &str, frame: LogicalRect, content: &crate::Node) -> f64 {
        if let (false, Some(mtm), Some(view)) = (self.bars.contains_key(key), MainThreadMarker::new(), self.content.clone()) {
            let side = NSVisualEffectView::new(mtm);
            side.setMaterial(NSVisualEffectMaterial::Sidebar);
            side.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            let holder = NSView::new(mtm);
            holder.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            side.addSubview(&holder);
            let line = NSBox::new(mtm);
            line.setBoxType(NSBoxType::Separator);
            line.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewHeightSizable);
            side.addSubview(&line);
            side.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            side.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(frame.width, frame.height)));
            holder.setFrame(side.bounds());
            line.setFrame(NSRect::new(NSPoint::new(frame.width - 1., 0.), NSSize::new(1., frame.height)));
            // Presses on its empty space go on to the root view beneath, which moves the window.
            let placed = crate::frame::NxPassView::new(mtm);
            placed.addSubview(&side);
            let placed = Retained::into_super(placed);
            match &self.chrome {
                Some(chrome) => view.addSubview_positioned_relativeTo(&placed, NSWindowOrderingMode::Above, Some(chrome)),
                None => view.addSubview(&placed),
            }
            self.bars.insert(key.to_string(), (placed, holder));
        }
        self.set_bar(key, frame, None, content)
    }

    /// Arranges this window's reorder list `list` for a drag passing over it; see `popover::arrange_list`.
    pub fn arrange_list(&self, list: u32, widths: &[f64], hide: Option<usize>, clear: Option<usize>, gap: Option<(usize, f64)>) {
        if let Some(window) = self.content.as_ref().and_then(|view| view.window()) {
            crate::popover::arrange_list(&window, list, widths, hide, clear, gap);
        }
    }

    /// Fades native chrome `key` (placed with `set_bar`) to `alpha`.
    pub fn set_bar_alpha(&self, key: &str, alpha: f64) {
        if let Some((placed, _)) = self.bars.get(key).filter(|(placed, _)| placed.alphaValue() != alpha) {
            placed.setAlphaValue(alpha);
        }
    }

    /// Whether native chrome `key` is up.
    pub fn has_bar(&self, key: &str) -> bool {
        self.bars.contains_key(key)
    }

    /// Shows or hides native chrome `key` on a spring, growing out of its bottom centre (or shrinking back into it)
    /// as it fades, as a panel opening from a control does. Hidden, it stays clear until shown again.
    pub fn pop_bar(&self, key: &str, shown: bool) {
        let Some((placed, _)) = self.bars.get(key) else {
            return;
        };
        let Some(layer) = placed.layer() else {
            return;
        };
        let frame = placed.frame();
        // Its foot's centre, in the content's own coordinates (bottom-left origin), where its frame is.
        let hidden = scaled_about(POP_SCALE, (frame.origin.x + frame.size.width / 2., frame.origin.y), placed, &layer);
        let rest = scaled_about(1., (0., 0.), placed, &layer);
        let (to, opacity) = if shown { (rest, 1.) } else { (hidden, 0.) };
        // Turned around mid-flight, it goes on from where it is; shown from rest, it starts small and clear.
        let flying = unsafe { layer.animationForKey(ns_string!("pop")) }.is_some();
        let (from, from_opacity) = match unsafe { layer.presentationLayer() }.filter(|_| flying) {
            Some(shown) => (shown.transform(), f64::from(shown.opacity())),
            None if shown => (hidden, 0.),
            None => (layer.transform(), f64::from(layer.opacity())),
        };
        layer.setTransform(to);
        placed.setAlphaValue(opacity);
        let grow = CASpringAnimation::animationWithKeyPath(Some(ns_string!("transform")));
        grow.setStiffness(if shown { 320. } else { 420. });
        grow.setDamping(if shown { 22. } else { 34. });
        grow.setDuration(grow.settlingDuration());
        let fade = CABasicAnimation::animationWithKeyPath(Some(ns_string!("opacity")));
        fade.setDuration(if shown { 0.16 } else { 0.14 });
        fade.setTimingFunction(Some(&CAMediaTimingFunction::functionWithName(unsafe { kCAMediaTimingFunctionEaseOut })));
        unsafe {
            grow.setFromValue(Some(&NSValue::valueWithCATransform3D(from)));
            grow.setToValue(Some(&NSValue::valueWithCATransform3D(to)));
            fade.setFromValue(Some(&NSNumber::new_f64(from_opacity)));
            fade.setToValue(Some(&NSNumber::new_f64(opacity)));
        }
        layer.addAnimation_forKey(&grow, Some(ns_string!("pop")));
        layer.addAnimation_forKey(&fade, Some(ns_string!("pop-fade")));
    }

    /// Drops the native chrome not named in `keep`.
    pub fn keep_bars(&mut self, keep: &[&str]) {
        let gone = self.bars.keys().filter(|key| !keep.contains(&key.as_str())).cloned().collect::<Vec<_>>();
        for key in gone {
            if let Some((placed, _)) = self.bars.remove(&key) {
                placed.removeFromSuperview();
            }
            crate::popover::unembed(&self.bar_key(&key));
        }
    }

    /// Where native chrome `key`'s clickable items sit in the window (top-left origin), by their action.
    pub fn bar_items(&self, key: &str) -> Vec<(u32, LogicalRect)> {
        crate::popover::embed_items(&self.bar_key(key))
    }

    /// The pointer in this window's content (top-left origin), for a menu opened from native chrome.
    pub fn pointer(&self) -> Option<(f64, f64)> {
        let view = self.content.as_ref()?;
        let at = view.window()?.mouseLocationOutsideOfEventStream();
        let local = view.convertPoint_fromView(at, None);
        Some((local.x, if view.isFlipped() { local.y } else { view.bounds().size.height - local.y }))
    }

    /// Puts `wallpaper` (an image file) under the whole window, filling it; empty, or one that won't load, shows
    /// Liquid Glass over the desktop instead.
    pub fn set_backdrop(&mut self, wallpaper: &str) {
        let (Some(mtm), Some(content)) = (MainThreadMarker::new(), self.content.clone()) else {
            return;
        };
        if self.backdrop.as_ref().is_some_and(|(_, shown)| shown == wallpaper) {
            return;
        }
        if let Some((old, _)) = self.backdrop.take() {
            old.removeFromSuperview();
        }
        let image = Some(wallpaper).filter(|path| !path.is_empty()).and_then(|path| NSImage::initWithContentsOfFile(NSImage::alloc(), &NSString::from_str(path)));
        let view = match image {
            Some(image) => {
                let view = NSView::new(mtm);
                view.setWantsLayer(true);
                if let Some(layer) = view.layer() {
                    unsafe {
                        layer.setContents(Some(&image));
                        layer.setContentsGravity(kCAGravityResizeAspectFill);
                    }
                    layer.setMasksToBounds(true);
                }
                view
            }
            None => Retained::into_super(NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), NSRect::ZERO)),
        };
        view.setFrame(content.bounds());
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        content.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, None);
        self.backdrop = Some((view, wallpaper.to_string()));
    }

    /// Whether Shift is held now, for a native control whose click acts differently with it.
    pub fn shift_held(&self) -> bool {
        NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Shift)
    }

    /// Bars live among the new tab pages in the embedded surfaces, so their keys carry the window.
    fn bar_key(&self, key: &str) -> String {
        format!("bar:{}:{key}", self.window_no)
    }

    fn insert_below_chrome(&self, view: &NSView) {
        let Some(content) = &self.content else {
            return;
        };
        match &self.chrome {
            Some(chrome) => content.addSubview_positioned_relativeTo(view, NSWindowOrderingMode::Below, Some(chrome)),
            None => content.addSubview(view),
        }
    }
}

impl Default for MacEngine {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Drop for MacEngine {
    fn drop(&mut self) {
        // A closed window's pages stop; their tabs stay in the model and load again wherever they are shown next.
        for id in self.tabs.keys().cloned().collect::<Vec<_>>() {
            self.extensions.suspended(&id);
            self.drop_view(&id);
        }
        if let Some(windows) = WINDOWS.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            windows.remove(&self.window_no);
        }
    }
}

impl WebEngine for MacEngine {
    fn attach(&mut self, ns_view: *mut c_void) -> anyhow::Result<()> {
        let chrome = unsafe { Retained::retain(ns_view as *mut NSView) }
            .ok_or_else(|| anyhow::anyhow!("root view pointer was null"))?;
        let window = chrome.window().ok_or_else(|| anyhow::anyhow!("root view has no window"))?;
        self.window_no = window.windowNumber();
        let events = self.events_tx.clone();
        with_window(self.window_no, |state| state.events = Some(events));
        let content = window
            .contentView()
            .ok_or_else(|| anyhow::anyhow!("window has no content view"))?;
        install_hit_proxy(&chrome);
        if let Some(mtm) = MainThreadMarker::new() {
            install_menu_bar(mtm);
        }
        self.chrome = Some(chrome);
        self.content = Some(content);
        self.apply_frame();
        Ok(())
    }

    fn set_bounds(&mut self, bounds: LogicalRect) {
        self.bounds = bounds;
        self.apply_frame();
    }

    fn ensure_tab(&mut self, tab_id: &str, data_store_id: &str, url: &str) -> anyhow::Result<()> {
        if self.tabs.contains_key(tab_id) {
            return Ok(());
        }
        let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("WebKit must be created on the main thread"))?;
        let store = data_store(data_store_id, mtm)?;
        let popup = POPUPS.with_borrow_mut(|popups| popups.remove(url));
        let adopted = popup.is_some();
        let view = match popup {
            Some(view) => view,
            None => self.new_view(tab_id, data_store_id, url, &store, mtm)?,
        };
        apply_view_settings(&view, &self.settings);
        if self.is_muted(tab_id) {
            apply_muted(&view, true);
        }
        detach_inspector(&view, mtm);
        let delegate = self.page_delegate(tab_id, mtm);
        unsafe {
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            view.setUIDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            // A popup shares its opener's content controller, which already has the handler and script.
            if !adopted {
                view.configuration().userContentController().addScriptMessageHandler_contentWorld_name(
                    ProtocolObject::from_ref(&*delegate),
                    &key_world(mtm),
                    ns_string!("nxShortcut"),
                );
                view.configuration().userContentController().addScriptMessageHandlerWithReply_contentWorld_name(
                    ProtocolObject::from_ref(&*delegate),
                    &key_world(mtm),
                    ns_string!("nxPasswords"),
                );
                view.configuration().userContentController().addScriptMessageHandlerWithReply_contentWorld_name(
                    ProtocolObject::from_ref(&*delegate),
                    &key_world(mtm),
                    ns_string!("nxStore"),
                );
                add_key_script(&view.configuration().userContentController(), mtm);
                // Extensions that load later add theirs to open pages themselves (`Extensions::load`).
                add_connectable_script(&view, &self.extensions.connectable_patterns(), mtm);
            }
        }
        observe(&view, &delegate);
        self.extensions.opened(tab_id, data_store_id, url, &view, mtm);
        self.tabs.insert(tab_id.to_string(), LiveTab { view: view.clone(), delegate });
        self.cookie_used.insert(data_store_id.to_string());
        if self.cookie_restore.remove(data_store_id) {
            self.begin_cookie_restore(data_store_id, &store);
        }
        // A woken tab picks up its history and scroll position where it was suspended.
        let restored = !adopted && self.saved_states.remove(tab_id).is_some_and(|state| {
            unsafe { view.setInteractionState(Some(&state)) };
            true
        });
        // An adopted popup is already loading its page.
        let held = restored || adopted || self.held_loads.borrow_mut().get_mut(data_store_id).map(|loads| loads.push((view.clone(), url.to_string()))).is_some();
        if !held {
            self.navigate(tab_id, url)?;
        }
        view.setHidden(true);
        Ok(())
    }

    fn close_tab(&mut self, tab_id: &str) {
        MUTED.with_borrow_mut(|muted| muted.remove(tab_id));
        let state = self.saved_states.remove(tab_id).or_else(|| self.tabs.get(tab_id).and_then(|live| unsafe { live.view.interactionState() }));
        let url = self.tabs.get(tab_id).and_then(|live| unsafe { live.view.URL() }).and_then(|url| url.absoluteString()).map(|url| ns_string(&url));
        if let (Some(state), Some(url)) = (state, url) {
            self.closed_states.push((url, state));
            if self.closed_states.len() > 20 {
                self.closed_states.remove(0);
            }
        }
        self.hold_media.remove(tab_id);
        self.extensions.closed(tab_id);
        self.drop_view(tab_id);
    }

    fn suspend_tab(&mut self, tab_id: &str) {
        if let Some(state) = self.tabs.get(tab_id).and_then(|live| unsafe { live.view.interactionState() }) {
            self.saved_states.insert(tab_id.to_string(), state);
        }
        self.hold_media.insert(tab_id.to_string());
        self.extensions.suspended(tab_id);
        self.drop_view(tab_id);
    }

    fn show_tab(&mut self, tab_id: Option<&str>) {
        let mut inserted = false;
        for (id, live) in self.tabs.iter().filter(|(_, live)| !in_fullscreen(&live.view)) {
            let visible = Some(id.as_str()) == tab_id;
            live.view.setHidden(!visible);
            if visible && unsafe { live.view.superview() }.is_none() {
                self.insert_below_chrome(&live.view);
                inserted = true;
            }
        }
        if inserted {
            self.stacked.clear();
        }
        self.visible = tab_id.map(str::to_string);
        self.apply_frame();
    }

    fn place_tab(&mut self, tab_id: &str, bounds: Option<LogicalRect>) {
        if self.homes.contains_key(tab_id) || !self.tabs.contains_key(tab_id) {
            // A blank tab may still have a page behind its new tab page.
            if let Some(live) = self.tabs.get(tab_id).filter(|live| !live.view.isHidden()) {
                live.view.setHidden(true);
            }
            let height = self.content.as_ref().map_or(0., |content| content.bounds().size.height);
            let frame = bounds.map(|bounds| {
                NSRect::new(NSPoint::new(bounds.x, height - bounds.y - bounds.height.max(1.0)), NSSize::new(bounds.width.max(1.0), bounds.height.max(1.0)))
            });
            self.home_frames.insert(tab_id.to_string(), frame);
            if let Some(container) = self.homes.get(tab_id).cloned().filter(|container| self.owns(container)) {
                match frame {
                    Some(frame) => self.show_home(&container, frame),
                    None if !container.isHidden() => container.setHidden(true),
                    None => {}
                }
            }
            return;
        }
        let Some(live) = self.tabs.get(tab_id).filter(|live| !in_fullscreen(&live.view)) else {
            return;
        };
        let Some(bounds) = bounds else {
            // Render hides every background tab each frame; most already are.
            if !live.view.isHidden() {
                live.view.setHidden(true);
            }
            return;
        };
        let Some(content) = self.content.clone() else {
            return;
        };
        let height = content.bounds().size.height;
        let frame = NSRect::new(
            NSPoint::new(bounds.x, height - bounds.y - bounds.height.max(1.0)),
            NSSize::new(bounds.width.max(1.0), bounds.height.max(1.0)),
        );
        let inserted = unsafe {
            if live.view.isHidden() {
                live.view.setHidden(false);
                unmorph(&live.view);
            }
            if live.view.frame() != frame {
                live.view.setFrame(frame);
            }
            let detached = live.view.superview().is_none();
            if detached {
                round_corners(&live.view, false);
                self.insert_below_chrome(&live.view);
            }
            detached
        };
        if inserted {
            self.stacked.clear();
        }
        self.visible = Some(tab_id.to_string());
    }

    fn navigate(&mut self, tab_id: &str, url: &str) -> anyhow::Result<()> {
        let Some(live) = self.tabs.get(tab_id) else {
            return Ok(());
        };
        load_url(&live.view, url);
        Ok(())
    }

    fn back(&mut self, tab_id: &str) {
        if let Some(live) = self.tabs.get(tab_id) {
            unsafe { live.view.goBack() };
        }
    }

    fn forward(&mut self, tab_id: &str) {
        if let Some(live) = self.tabs.get(tab_id) {
            unsafe { live.view.goForward() };
        }
    }

    fn reload(&mut self, tab_id: &str) {
        if let Some(live) = self.tabs.get(tab_id) {
            unsafe { live.view.reload() };
        }
    }

    fn stop(&mut self, tab_id: &str) {
        if let Some(live) = self.tabs.get(tab_id) {
            unsafe { live.view.stopLoading() };
        }
    }

    fn hard_reload(&mut self, tab_id: &str) {
        if let Some(live) = self.tabs.get(tab_id) {
            unsafe { live.view.reloadFromOrigin() };
        }
    }

    fn find(&mut self, tab_id: &str, query: &str, backwards: bool) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(live) = self.tabs.get(tab_id) else {
            return;
        };
        if query.is_empty() {
            return;
        }
        let config = unsafe { WKFindConfiguration::new(mtm) };
        unsafe { config.setBackwards(backwards) };
        let block = RcBlock::new(|_result: std::ptr::NonNull<objc2_web_kit::WKFindResult>| {});
        unsafe {
            live.view.findString_withConfiguration_completionHandler(
                &NSString::from_str(query),
                Some(&config),
                &block,
            );
        }
    }

    fn eval(&mut self, tab_id: &str, token: &str, javascript: &str) {
        let Some(live) = self.tabs.get(tab_id) else {
            return;
        };
        let tx = self.events_tx.clone();
        let tab_id = tab_id.to_string();
        let token = token.to_string();
        let block = RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
            let text = if !error.is_null() {
                let description = unsafe { &*error }.localizedDescription();
                ns_string(&description)
            } else if value.is_null() {
                "null".into()
            } else {
                let description: Retained<NSString> = unsafe { msg_send![&*value, description] };
                ns_string(&description)
            };
            let _ = tx.send(EngineEvent::Eval {
                tab_id: tab_id.clone(),
                token: token.clone(),
                value: text,
            });
        });
        unsafe {
            live.view.evaluateJavaScript_completionHandler(&NSString::from_str(javascript), Some(&block));
        }
    }

    fn focus_chrome(&mut self) {
        let Some(chrome) = &self.chrome else {
            return;
        };
        if let Some(window) = chrome.window() {
            window.makeFirstResponder(Some(chrome));
        }
    }

    fn remove_data_store(&mut self, data_store_id: &str) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        PRIVATE_STORES.with_borrow_mut(|stores| stores.remove(data_store_id));
        self.cookie_used.remove(data_store_id);
        if let Some(dir) = &self.cookie_dir {
            let _ = std::fs::remove_file(dir.join(format!("{data_store_id}.plist")));
        }
        let Ok(uuid) = parse_uuid(data_store_id) else {
            return;
        };
        let block = RcBlock::new(|_error: *mut NSError| {});
        unsafe {
            WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&uuid, &block, mtm);
        }
    }

    fn events(&self) -> &Receiver<EngineEvent> {
        &self.events_rx
    }

    fn frame(&self, tab_id: &str) -> Option<(f64, f64)> {
        let live = self.tabs.get(tab_id)?;
        let size = live.view.frame().size;
        Some((size.width, size.height))
    }
}

impl MacEngine {
    fn drop_view(&mut self, tab_id: &str) {
        if let Some(live) = self.tabs.remove(tab_id) {
            EDITED.with_borrow_mut(|edited| edited.remove(&(Retained::as_ptr(&live.view) as usize)));
            for key in OBSERVED_KEYS {
                unsafe { NSObject::removeObserver_forKeyPath(&live.view, &live.delegate, &NSString::from_str(key)) };
            }
            live.view.removeFromSuperview();
            self.stacked.clear();
        }
        // A view rebuilt under the same id needs a fresh dimmer; a stale entry would leave it undimmed.
        if let Some(dimmer) = self.dimmers.remove(tab_id) {
            dimmer.removeFromSuperview();
        }
        if self.visible.as_deref() == Some(tab_id) {
            self.visible = None;
        }
    }

    fn new_view(&mut self, tab_id: &str, data_store_id: &str, url: &str, store: &WKWebsiteDataStore, mtm: MainThreadMarker) -> anyhow::Result<Retained<WKWebView>> {
        let configuration = if url.starts_with(SCHEME) {
            // Retried every tick by the caller until the extension has loaded.
            self.extensions.page_configuration(url, data_store_id).context("extension not loaded yet")?
        } else {
            let configuration = unsafe { WKWebViewConfiguration::new(mtm) };
            let controller = self.extensions.controller(store, data_store_id, mtm);
            unsafe { configuration.setWebExtensionController(controller.as_deref()) };
            configuration
        };
        // Sites like YouTube Music sniff for the Safari suffix that bare WKWebView omits.
        unsafe { configuration.setApplicationNameForUserAgent(Some(&NSString::from_str(&safari_ua_suffix()))) };
        unsafe {
            configuration.setWebsiteDataStore(store);
            let preferences = configuration.preferences();
            preferences.setJavaScriptCanOpenWindowsAutomatically(!self.settings.block_popups);
            preferences.setFraudulentWebsiteWarningEnabled(self.settings.fraud_warnings);
            preferences.setElementFullscreenEnabled(true);
            configuration.defaultWebpagePreferences().setAllowsContentJavaScript(self.settings.javascript);
            if self.hold_media.remove(tab_id) {
                configuration.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::All);
            }
        }
        let frame = objc2_core_foundation::CGRect {
            origin: objc2_core_foundation::CGPoint { x: 0.0, y: 0.0 },
            size: objc2_core_foundation::CGSize { width: 100.0, height: 100.0 },
        };
        let view: Retained<NxWebView> = unsafe { msg_send![NxWebView::alloc(mtm), initWithFrame: frame, configuration: &*configuration] };
        Ok(Retained::into_super(view))
    }

    fn page_delegate(&self, tab_id: &str, mtm: MainThreadMarker) -> Retained<NxWebDelegate> {
        NxWebDelegate::new(
            mtm,
            DelegateIvars {
                events: RefCell::new(self.events_tx.clone()),
                tab_id: tab_id.to_string(),
                permissions: self.permissions.clone(),
                https_only: self.https_only.clone(),
                extensions: self.extensions.handle(),
                proceed: RefCell::new(None),
            },
        )
    }

    /// Shows an extension popup WebKit already built and loaded; its own delegates stay in place.
    fn apply_frame(&self) {
        let Some(content) = &self.content else {
            return;
        };
        let Some(tab_id) = &self.visible else {
            return;
        };
        let Some(live) = self.tabs.get(tab_id).filter(|live| !in_fullscreen(&live.view)) else {
            return;
        };
        let height = content.bounds().size.height;
        let width = self.bounds.width.max(1.0);
        let view_height = self.bounds.height.max(1.0);
        let frame = NSRect::new(
            NSPoint::new(self.bounds.x, height - self.bounds.y - view_height),
            NSSize::new(width, view_height),
        );
        live.view.setFrame(frame);
    }
}

pub(crate) fn tab_muted(tab_id: &str) -> bool {
    MUTED.with_borrow(|muted| muted.contains(tab_id))
}

/// Remembers the choice for when the tab's page loads again; `view` is its live page, if any.
pub(crate) fn mute_tab(tab_id: &str, view: Option<&WKWebView>, mute: bool) {
    MUTED.with_borrow_mut(|muted| if mute { muted.insert(tab_id.to_string()) } else { muted.remove(tab_id) });
    if let Some(view) = view {
        apply_muted(view, mute);
    }
}

/// Private `_setPageMuted:`; 1 is `_WKMediaAudioMuted`.
fn apply_muted(view: &WKWebView, mute: bool) {
    if view.respondsToSelector(sel!(_setPageMuted:)) {
        let _: () = unsafe { msg_send![view, _setPageMuted: if mute { 1usize } else { 0usize }] };
    }
}

/// KVO on `URL` and `title`, so in-page navigations reach the address bar.
fn observe(view: &WKWebView, delegate: &NxWebDelegate) {
    for key in OBSERVED_KEYS {
        unsafe { NSObject::addObserver_forKeyPath_options_context(view, delegate, &NSString::from_str(key), NSKeyValueObservingOptions::New, std::ptr::null_mut()) };
    }
}

/// WebKit docks the inspector into the web view's superview (our shared tab container), resizing
/// views our layout owns. A hidden zero-size attachment view makes it unable to dock, so it opens
/// in its own window. WebKit holds the view weakly; as our subview it lives as long as the page.
fn detach_inspector(view: &WKWebView, mtm: MainThreadMarker) {
    if !view.respondsToSelector(sel!(_setInspectorAttachmentView:)) {
        return;
    }
    let anchor = NSView::new(mtm);
    anchor.setHidden(true);
    view.addSubview(&anchor);
    let _: () = unsafe { msg_send![view, _setInspectorAttachmentView: &*anchor] };
}

fn apply_view_settings(view: &WKWebView, settings: &EngineSettings) {
    set_blocking(view, settings.block_ads);
    let agent = (!settings.user_agent.trim().is_empty()).then(|| NSString::from_str(settings.user_agent.trim()));
    unsafe {
        view.setInspectable(settings.inspectable);
        // Private key: adds Inspect Element to the page's context menu (isInspectable only covers Safari's Develop menu).
        let _: () = msg_send![&*view.configuration().preferences(), setValue: &*NSNumber::new_bool(settings.inspectable), forKey: ns_string!("developerExtrasEnabled")];
        view.setCustomUserAgent(agent.as_deref());
        view.setPageZoom(settings.page_zoom);
        // Private setter: the font for page text that sets none. "Times" is WebKit's own default on macOS.
        let preferences = view.configuration().preferences();
        if preferences.respondsToSelector(sel!(_setStandardFontFamily:)) {
            let font = NSString::from_str(if settings.page_font.trim().is_empty() { "Times" } else { settings.page_font.trim() });
            let _: () = msg_send![&*preferences, _setStandardFontFamily: &*font];
        }
    }
}

static NEXT_ASK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

const BLOCKLIST_JSON: &str = include_str!("blocklist.json");

#[derive(Default)]
struct Blocklist {
    list: Option<Retained<WKContentRuleList>>,
    started: bool,
    /// Views asked for before compiling finished, applied when it does.
    waiting: Vec<(Retained<WKWebView>, bool)>,
}

/// Adds or removes the built-in block list on a page; the first call compiles it (cached by WebKit across launches).
fn set_blocking(view: &WKWebView, on: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let list = BLOCKLIST.with_borrow_mut(|state| {
        if state.list.is_none() {
            state.waiting.retain(|(waiting, _)| !std::ptr::eq(&**waiting, view));
            state.waiting.push((objc2::Message::retain(view), on));
        }
        let start = !state.started;
        state.started = true;
        (state.list.clone(), start)
    });
    match list {
        (Some(list), _) => unsafe {
            let controller = view.configuration().userContentController();
            controller.removeContentRuleList(&list);
            if on {
                controller.addContentRuleList(&list);
            }
        },
        (None, true) => compile_blocklist(mtm),
        (None, false) => {}
    }
}

fn compile_blocklist(mtm: MainThreadMarker) {
    let Some(store) = (unsafe { WKContentRuleListStore::defaultStore(mtm) }) else { return };
    // The id changes with the list, so an updated list compiles instead of reusing the stale cache.
    let id = NSString::from_str(&format!("nx-blocklist-{}", BLOCKLIST_JSON.len()));
    let done = RcBlock::new(|list: *mut WKContentRuleList, error: *mut NSError| {
        let Some(list) = (unsafe { Retained::retain(list) }) else {
            if let Some(error) = unsafe { error.as_ref() } {
                eprintln!("block list failed to compile: {}", error.localizedDescription());
            }
            // Drop the queued pages (or they live forever) and let the next page retry the compile.
            BLOCKLIST.with_borrow_mut(|state| {
                state.waiting.clear();
                state.started = false;
            });
            return;
        };
        let waiting = BLOCKLIST.with_borrow_mut(|state| {
            state.list = Some(list);
            std::mem::take(&mut state.waiting)
        });
        for (view, on) in waiting {
            set_blocking(&view, on);
        }
    });
    let compile_store = store.clone();
    let compile_id = id.clone();
    let compile_done = done.clone();
    let lookup = RcBlock::new(move |list: *mut WKContentRuleList, _error: *mut NSError| {
        if list.is_null() {
            unsafe {
                compile_store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                    Some(&compile_id),
                    Some(&NSString::from_str(BLOCKLIST_JSON)),
                    Some(&compile_done),
                );
            }
        } else {
            compile_done.call((list, std::ptr::null_mut()));
        }
    });
    unsafe { store.lookUpContentRuleListForIdentifier_completionHandler(Some(&id), Some(&lookup)) };
}

pub(crate) fn safari_ua_suffix() -> String {
    let version = NSBundle::bundleWithPath(ns_string!("/Applications/Safari.app"))
        .and_then(|bundle| bundle.objectForInfoDictionaryKey(ns_string!("CFBundleShortVersionString")))
        .and_then(|value| value.downcast::<NSString>().ok())
        .map(|value| value.to_string())
        .unwrap_or_else(|| "26.0".to_string());
    format!("Version/{version} Safari/605.1.15")
}

fn load_url(view: &WKWebView, url: &str) {
    unsafe {
        // The new-tab page is drawn by the UI over a blank view.
        let url = if url == "nxbrowser://home" || url.is_empty() { "about:blank" } else { url };
        if let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(url)) {
            let request = NSURLRequest::requestWithURL(&nsurl);
            view.loadRequest(&request);
        }
    }
}

/// Writes the session-only cookies as a binary plist of their property dictionaries, readable only by the user.
fn write_session_cookies(path: &Path, cookies: &NSArray<NSHTTPCookie>) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let props = cookies.iter().filter(|cookie| cookie.isSessionOnly()).filter_map(|cookie| cookie.properties()).collect::<Vec<_>>();
    if props.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let array = NSArray::from_retained_slice(&props);
    let Ok(data) = (unsafe { NSPropertyListSerialization::dataWithPropertyList_format_options_error(&array, NSPropertyListFormat::BinaryFormat_v1_0, 0) }) else {
        return;
    };
    let bytes = data.to_vec();
    // Saved every few seconds; most snapshots match what is already on disk.
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return;
    }
    let Some(dir) = path.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(dir);
    let temp = path.with_extension("tmp");
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| file.write_all(&bytes));
    if written.is_ok() {
        let _ = std::fs::rename(&temp, path);
    }
}

fn read_session_cookies(path: &Path) -> Option<Retained<NSArray<NSHTTPCookie>>> {
    let data = NSData::with_bytes(&std::fs::read(path).ok()?);
    let plist = unsafe { NSPropertyListSerialization::propertyListWithData_options_format_error(&data, NSPropertyListMutabilityOptions::Immutable, std::ptr::null_mut()) }.ok()?;
    let list = plist.downcast::<NSArray>().ok()?;
    let cookies = list
        .iter()
        .filter_map(|item| item.downcast::<NSDictionary>().ok())
        .filter_map(|props| unsafe { NSHTTPCookie::cookieWithProperties(&*(Retained::as_ptr(&props) as *const NSDictionary<NSString, AnyObject>)) })
        .collect::<Vec<_>>();
    Some(NSArray::from_retained_slice(&cookies))
}

/// WebKit keys profile data by bundle id (`dev.nxbrowser.app`) when bundled and by process name
/// (`nxbrowser`) under `cargo run`, so logins made in one vanished in the other. Merges the
/// unbundled root into the bundled one and leaves a symlink so both launch modes share it.
fn unify_data_root(webkit: &std::path::Path) -> std::io::Result<()> {
    use std::fs;
    let canonical = webkit.join("dev.nxbrowser.app/WebsiteDataStore");
    let legacy = webkit.join("nxbrowser/WebsiteDataStore");
    match fs::symlink_metadata(&legacy) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(_) => {
            fs::create_dir_all(&canonical)?;
            fs::create_dir_all(webkit.join("nxbrowser"))?;
            return std::os::unix::fs::symlink(&canonical, &legacy);
        }
    }
    fs::create_dir_all(&canonical)?;
    let cookies = |dir: &std::path::Path| fs::metadata(dir.join("Cookies/Cookies.binarycookies")).and_then(|m| m.modified()).ok();
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // The losing copy of a store is kept here, never deleted.
    let old = webkit.join(format!("nxbrowser/WebsiteDataStore.old-{stamp}"));
    for entry in fs::read_dir(&legacy)? {
        let entry = entry?;
        let name = entry.file_name();
        let target = canonical.join(&name);
        if target.exists() {
            fs::create_dir_all(&old)?;
            if cookies(&target) >= cookies(&entry.path()) {
                fs::rename(entry.path(), old.join(&name))?;
                continue;
            }
            fs::rename(&target, old.join(&name))?;
        }
        fs::rename(entry.path(), &target)?;
    }
    fs::remove_dir(&legacy)?;
    std::os::unix::fs::symlink(&canonical, &legacy)
}

/// The window's corner radius less the page inset in browser-ui, so the page's corners follow the window's.
const PAGE_RADIUS: f64 = 15.0;

/// Rounds a page's bottom corners, and its top ones too when it reaches up under the title strip (`all`); otherwise
/// they meet the strip and stay square.
fn round_corners(view: &NSView, all: bool) {
    view.setWantsLayer(true);
    let Some(layer) = view.layer() else {
        return;
    };
    // In a flipped layer (WKWebView draws top-down) the bottom is max Y.
    let (bottom, top) = if layer.contentsAreFlipped() {
        (CACornerMask::LayerMinXMaxYCorner | CACornerMask::LayerMaxXMaxYCorner, CACornerMask::LayerMinXMinYCorner | CACornerMask::LayerMaxXMinYCorner)
    } else {
        (CACornerMask::LayerMinXMinYCorner | CACornerMask::LayerMaxXMinYCorner, CACornerMask::LayerMinXMaxYCorner | CACornerMask::LayerMaxXMaxYCorner)
    };
    let corners = if all { bottom | top } else { bottom };
    // Runs every frame for every page; most frames change nothing.
    if layer.maskedCorners() == corners && layer.masksToBounds() {
        return;
    }
    layer.setCornerRadius(PAGE_RADIUS);
    layer.setMaskedCorners(corners);
    layer.setMasksToBounds(true);
}

/// Drops what `MacEngine::morph_window` left on `view`'s layer: a window flown into the shelf is shown again.
fn unmorph(view: &NSView) {
    if let Some(layer) = view.layer() {
        layer.removeAnimationForKey(ns_string!("morph"));
        layer.removeAnimationForKey(ns_string!("morph-fade"));
    }
}

/// How small a popped bar is when hidden.
const POP_SCALE: f64 = 0.82;

/// A scale of `view`'s `layer` about `point` (in its superview's coordinates): the layer turns about its anchor.
fn scaled_about(scale: f64, point: (f64, f64), view: &NSView, layer: &CALayer) -> CATransform3D {
    let (frame, anchor) = (view.frame(), layer.anchorPoint());
    let pivot = (frame.origin.x + anchor.x * frame.size.width, frame.origin.y + anchor.y * frame.size.height);
    CATransform3D {
        m11: scale, m12: 0., m13: 0., m14: 0.,
        m21: 0., m22: scale, m23: 0., m24: 0.,
        m31: 0., m32: 0., m33: 1., m34: 0.,
        m41: (1. - scale) * (point.0 - pivot.0),
        m42: (1. - scale) * (point.1 - pivot.1),
        m43: 0., m44: 1.,
    }
}

/// How long a window takes to fly into the shelf, in seconds.
const MORPH_IN: f64 = 0.2;
const MORPH_OUT: f64 = 0.22;
/// How small a minimized window gets as it fades, and how far of the way toward the shelf it drifts.
const MORPH_SCALE: f64 = 0.92;
const MORPH_DRIFT: f64 = 0.06;

/// While WebKit runs element fullscreen it owns the view (in its own window); our layout must not move, hide or reparent it.
fn in_fullscreen(view: &WKWebView) -> bool {
    (unsafe { view.fullscreenState() }) != WKFullscreenState::NotInFullscreen
}

/// Must match `browser_core::PRIVATE_STORE_PREFIX`; this crate does not depend on browser-core.
const PRIVATE_PREFIX: &str = "private-";

/// Stores with a session-cookie snapshot in `dir`; snapshots of private stores (left by older builds) are deleted.
fn cookie_snapshots(dir: &Path) -> HashSet<String> {
    let stems = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "plist"))
        .filter_map(|path| Some((path.file_stem()?.to_str()?.to_string(), path)));
    let mut kept = HashSet::new();
    for (stem, path) in stems {
        if stem.starts_with(PRIVATE_PREFIX) {
            let _ = std::fs::remove_file(path);
        } else {
            kept.insert(stem);
        }
    }
    kept
}

fn data_store(id: &str, mtm: MainThreadMarker) -> anyhow::Result<Retained<WKWebsiteDataStore>> {
    if id.starts_with(PRIVATE_PREFIX) {
        // One in-memory store per private profile, so its tabs share cookies; dropped with the profile.
        return Ok(PRIVATE_STORES.with_borrow_mut(|stores| {
            stores.entry(id.to_string()).or_insert_with(|| unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) }).clone()
        }));
    }
    let uuid = parse_uuid(id)?;
    Ok(unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&uuid, mtm) })
}

fn parse_uuid(id: &str) -> anyhow::Result<Retained<NSUUID>> {
    Uuid::parse_str(id)?;
    NSUUID::from_string(&NSString::from_str(id)).context("invalid WebKit data store UUID")
}

fn install_shortcuts() -> Option<Retained<AnyObject>> {
    let block = RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
        let event_ref = unsafe { event.as_ref() };
        let window = MainThreadMarker::new().and_then(|mtm| event_ref.window(mtm));
        const ESCAPE: u16 = 53;
        if let Some(window_no) = RECORDING.get() {
            let flags = event_ref.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
            let keys = match event_ref.keyCode() {
                ESCAPE => "escape".to_string(),
                51 | 117 if !flags.intersects(NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option | NSEventModifierFlags::Shift) => "backspace".into(),
                _ => combo(event_ref).unwrap_or_default(),
            };
            send_event(window_no, EngineEvent::RecordedKey(keys));
            return std::ptr::null_mut();
        }
        // The settings window closes on Esc or ⌘W, like any macOS settings window.
        if window.as_ref().is_some_and(|window| crate::popover::is_native_window(window))
            && (event_ref.keyCode() == ESCAPE || combo(event_ref).as_deref() == Some("cmd-w"))
        {
            crate::popover::dismiss_window();
            return std::ptr::null_mut();
        }
        // Keys in the command palette run its browser window's shortcuts, as they did when it was drawn inside it.
        let in_panel = window.as_ref().and_then(|window| crate::popover::panel_owner(window));
        let Some(window_no) = in_panel.or_else(|| window.map(|window| window.windowNumber())).filter(|&no| with_window(no, |state| state.events.is_some()) == Some(true)) else {
            return event.as_ptr();
        };
        // The palette's own field takes Esc.
        if event_ref.keyCode() == ESCAPE && in_panel.is_none() {
            send_event(window_no, EngineEvent::Shortcut(Shortcut::Dismiss));
        }
        let shortcut = bound(event_ref);
        // A focused page gets these first; the key script reports them back if it ignores them.
        let to_page = shortcut.filter(|shortcut| shortcut.page_first() && page_has_focus(event_ref));
        PENDING_PAGE_FIRST.set(to_page.map(|shortcut| (window_no, shortcut)));
        if let Some(shortcut) = shortcut.filter(|_| to_page.is_none()) {
            send_event(window_no, EngineEvent::Shortcut(shortcut));
            return std::ptr::null_mut();
        }
        event.as_ptr()
    });
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
    };
    std::mem::forget(block);
    monitor
}

type PermissionReply = RcBlock<dyn Fn(WKPermissionDecision)>;
type ScriptReply = RcBlock<dyn Fn(*mut AnyObject, *mut NSString)>;
enum DialogReply {
    Done(RcBlock<dyn Fn()>),
    Bool(RcBlock<dyn Fn(Bool)>),
    Text(RcBlock<dyn Fn(*mut NSString)>),
    /// Not WebKit's: the link to hand to its app once the user agrees.
    Open(Retained<NSURL>),
}

/// The app macOS opens `url` with, when it's a link WebKit can't load (`slack:`, `mailto:`) and not one of ours.
/// None when no app takes it either: WebKit then shows that it can't open the page.
fn external_app(url: &NSURL, mtm: MainThreadMarker) -> Option<Retained<NSURL>> {
    let scheme = url.scheme()?;
    if unsafe { WKWebView::handlesURLScheme(&scheme, mtm) } || SCHEME.starts_with(&format!("{}:", ns_string(&scheme))) {
        return None;
    }
    let own = NSBundle::mainBundle().bundleURL();
    NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(url).filter(|app| *app != own)
}
/// Pages and the URL each will load, per data store.
type HeldLoads = Rc<RefCell<HashMap<String, Vec<(Retained<WKWebView>, String)>>>>;

struct PageHole {
    tab_id: String,
    rect: NSRect,
}

/// What the app-wide event monitors and hit-test need to know about one browser window.
#[derive(Default)]
struct WindowState {
    holes: Vec<PageHole>,
    /// Window resize rims (content coordinates); they belong to the chrome even where a page lies beneath.
    grabs: Vec<NSRect>,
    /// A chrome modal is open; pages take no clicks.
    modal: bool,
    /// Tab whose page was clicked since the engine last asked.
    click: Option<String>,
    /// Tells the UI a page was clicked, so it needn't wait for its next poll.
    on_click: Option<Box<dyn Fn() + Send>>,
    /// Where this window's shortcuts go.
    events: Option<Sender<EngineEvent>>,
    /// Tells the UI a shortcut arrived or a page click ended, so it needn't wait for its next poll.
    wake: Option<Box<dyn Fn() + Send>>,
}

/// Queues `event` for window `window_no`'s UI and wakes it.
pub(crate) fn send_event(window_no: isize, event: EngineEvent) {
    with_window(window_no, |state| {
        if let Some(events) = &state.events {
            let _ = events.send(event);
        }
        if let Some(wake) = &state.wake {
            wake();
        }
    });
}

/// Whether `window_no` is a browser window (not a panel, sheet or settings window of ours).
pub(crate) fn is_browser_window(window_no: isize) -> bool {
    WINDOWS.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|windows| windows.get(&window_no).is_some_and(|state| state.events.is_some()))
}

/// Per browser window, by `windowNumber`.
static WINDOWS: Mutex<Option<HashMap<isize, WindowState>>> = Mutex::new(None);

fn with_window<T>(window_no: isize, f: impl FnOnce(&mut WindowState) -> T) -> Option<T> {
    let mut windows = WINDOWS.lock().unwrap_or_else(PoisonError::into_inner);
    Some(f(windows.get_or_insert_with(HashMap::new).entry(window_no).or_default()))
}

/// Whether `point` (content coordinates) is over a page and outside the chrome's grab rims.
fn over_page(state: &WindowState, point: NSPoint) -> Option<&PageHole> {
    if state.modal || state.grabs.iter().any(|rect| hole_contains(*rect, point)) {
        return None;
    }
    state.holes.iter().rev().find(|hole| hole_contains(hole.rect, point))
}

/// Whether `point` (in `content`'s coordinates) lands on a browser window's native frame: its title strip or rims.
fn on_frame(content: &NSView, point: NSPoint) -> bool {
    let Some(parent) = (unsafe { content.superview() }) else {
        return false;
    };
    let mut view = content.hitTest(content.convertPoint_toView(point, Some(&parent)));
    while let Some(current) = view {
        if current.downcast_ref::<crate::frame::NxFrameView>().is_some() {
            return true;
        }
        view = unsafe { current.superview() };
    }
    false
}

fn hole_contains(rect: NSRect, point: NSPoint) -> bool {
    point.x >= rect.origin.x
        && point.y >= rect.origin.y
        && point.x < rect.origin.x + rect.size.width
        && point.y < rect.origin.y + rect.size.height
}

fn install_page_clicks() -> Option<Retained<AnyObject>> {
    let block = RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
        let event_ref = unsafe { event.as_ref() };
        let Some(mtm) = MainThreadMarker::new() else {
            return event.as_ptr();
        };
        let Some(window) = event_ref.window(mtm) else {
            return event.as_ptr();
        };
        let Some(content) = window.contentView() else {
            return event.as_ptr();
        };
        if event_ref.r#type() == NSEventType::LeftMouseUp {
            // Refocusing a window waits for the press to end; then it needn't wait for the UI tick.
            with_window(window.windowNumber(), |state| {
                if let Some(wake) = state.wake.as_ref().filter(|_| state.click.is_some()) {
                    wake();
                }
            });
            return event.as_ptr();
        }
        let point = content.convertPoint_fromView(event_ref.locationInWindow(), None);
        // A press on a window's native frame (its title strip, its rims) is the frame's, not the page's.
        let on_frame = on_frame(&content, point);
        with_window(window.windowNumber(), |state| {
            // The latest click wins: a page click still waiting for the UI tick would blur an address field opened since.
            state.click = over_page(state, point).filter(|_| !on_frame).map(|hit| hit.tab_id.clone());
            if let Some(notify) = state.on_click.as_ref().filter(|_| state.click.is_some()) {
                notify();
            }
        });
        event.as_ptr()
    });
    let monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::LeftMouseDown | NSEventMask::LeftMouseUp, &block) };
    std::mem::forget(block);
    monitor
}

static CHROME_CLASS: OnceLock<&'static AnyClass> = OnceLock::new();

fn install_hit_proxy(chrome: &NSView) {
    static PROXY: OnceLock<&'static AnyClass> = OnceLock::new();
    let class = PROXY.get_or_init(|| {
        let original = *CHROME_CLASS.get_or_init(|| chrome.class());
        let name = c"NxPageHitProxy";
        let mut builder = ClassBuilder::new(name, original).expect("NxPageHitProxy");
        unsafe {
            builder.add_method(sel!(hitTest:), hit_test as extern "C-unwind" fn(_, _, _) -> _);
            builder.add_method(sel!(performKeyEquivalent:), key_equivalent as extern "C-unwind" fn(_, _, _) -> _);
            // AppKit picks a drop target with `_hitTest:dragTypes:`, not `hitTest:`, so pages beneath the chrome
            // took every file drop. Without that private selector drops just fall back to the window as before.
            builder.add_method(sel!(_hitTest:dragTypes:), drag_hit_test as extern "C-unwind" fn(_, _, _, _) -> _);
            builder.add_method(sel!(draggingEntered:), drag_entered as extern "C-unwind" fn(_, _, _) -> _);
            builder.add_method(sel!(draggingUpdated:), drag_updated as extern "C-unwind" fn(_, _, _) -> _);
            builder.add_method(sel!(draggingExited:), drag_exited as extern "C-unwind" fn(_, _, _));
            builder.add_method(sel!(performDragOperation:), drag_perform as extern "C-unwind" fn(_, _, _) -> _);
            builder.add_method(sel!(concludeDragOperation:), drag_conclude as extern "C-unwind" fn(_, _, _));
        }
        builder.register()
    });
    unsafe {
        objc2::ffi::object_setClass(std::ptr::from_ref(chrome).cast_mut().cast(), *class);
        let types = NSArray::from_slice(&[ns_string!("public.file-url"), ns_string!("public.url")]);
        let _: () = msg_send![chrome, registerForDraggedTypes: &*types];
    }
}

/// The chrome takes link drags except over a page showing through it.
extern "C-unwind" fn drag_hit_test(this: &AnyObject, _cmd: Sel, point: *mut NSPoint, _types: *mut AnyObject) -> *mut AnyObject {
    let view = unsafe { &*std::ptr::from_ref(this).cast::<NSView>() };
    let (Some(window), Some(point)) = (view.window(), unsafe { point.as_ref() }) else {
        return std::ptr::null_mut();
    };
    if !hole_contains(view.frame(), *point) {
        return std::ptr::null_mut();
    }
    // Over a window's title strip a link drag is the chrome's (it opens a gap in the tab row), page or not.
    let strip = unsafe { view.superview() }.is_some_and(|content| on_frame(&content, *point));
    if !strip && with_window(window.windowNumber(), |state| over_page(state, *point).is_some()) == Some(true) {
        return std::ptr::null_mut();
    }
    std::ptr::from_ref(this).cast_mut()
}

fn drag_window(this: &AnyObject) -> Option<Retained<objc2_app_kit::NSWindow>> {
    unsafe { &*std::ptr::from_ref(this).cast::<NSView>() }.window()
}

/// The http(s) link (not a file) dragged over the chrome, and where (window coordinates, top-left origin).
fn dragged_link(this: &AnyObject, info: *mut AnyObject) -> Option<(isize, String, (f64, f64))> {
    let info = unsafe { info.as_ref() }?;
    let window = drag_window(this)?;
    let content = window.contentView()?;
    let pasteboard: Retained<NSPasteboard> = unsafe { msg_send![info, draggingPasteboard] };
    // Files go to whatever takes them beneath (a page or a terminal).
    if pasteboard.types().is_some_and(|types| types.containsObject(ns_string!("public.file-url"))) {
        return None;
    }
    let url = pasteboard.stringForType(ns_string!("public.url"))?.to_string();
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return None;
    }
    let location = content.convertPoint_fromView(unsafe { msg_send![info, draggingLocation] }, None);
    Some((window.windowNumber(), url, (location.x, content.bounds().size.height - location.y)))
}

/// Tells the UI where a dragged link is, so the tab row under it opens a gap.
fn hover_link(this: &AnyObject, info: *mut AnyObject) -> Option<usize> {
    let (window_no, _, at) = dragged_link(this, info)?;
    send_event(window_no, EngineEvent::LinkDrag { at: Some(at) });
    Some(NSDragOperation::Copy.0)
}

extern "C-unwind" fn drag_entered(this: &AnyObject, _cmd: Sel, info: *mut AnyObject) -> usize {
    if let Some(operation) = hover_link(this, info) {
        return operation;
    }
    drag_window(this).map_or(0, |window| unsafe { msg_send![&*window, draggingEntered: info] })
}

extern "C-unwind" fn drag_updated(this: &AnyObject, _cmd: Sel, info: *mut AnyObject) -> usize {
    if let Some(operation) = hover_link(this, info) {
        return operation;
    }
    drag_window(this).map_or(0, |window| unsafe { msg_send![&*window, draggingUpdated: info] })
}

extern "C-unwind" fn drag_exited(this: &AnyObject, _cmd: Sel, info: *mut AnyObject) {
    if let Some((window_no, _, _)) = dragged_link(this, info) {
        send_event(window_no, EngineEvent::LinkDrag { at: None });
        return;
    }
    if let Some(window) = drag_window(this) {
        let _: () = unsafe { msg_send![&*window, draggingExited: info] };
    }
}

extern "C-unwind" fn drag_perform(this: &AnyObject, _cmd: Sel, info: *mut AnyObject) -> Bool {
    if let Some((window_no, url, at)) = dragged_link(this, info) {
        send_event(window_no, EngineEvent::LinkDrop { url, at });
        return Bool::YES;
    }
    drag_window(this).map_or(Bool::NO, |window| unsafe { msg_send![&*window, performDragOperation: info] })
}

extern "C-unwind" fn drag_conclude(this: &AnyObject, _cmd: Sel, info: *mut AnyObject) {
    if dragged_link(this, info).is_some() {
        return;
    }
    if let Some(window) = drag_window(this) {
        let _: () = unsafe { msg_send![&*window, concludeDragOperation: info] };
    }
}

extern "C-unwind" fn hit_test(this: &AnyObject, _cmd: Sel, point: NSPoint) -> *mut AnyObject {
    let view = unsafe { &*std::ptr::from_ref(this).cast::<NSView>() };
    if let Some(window) = view.window() {
        // Over a window (page and frame) or its resize rims, the native views beneath take the press.
        let beneath = |state: &mut WindowState| !state.modal && (over_page(state, point).is_some() || state.grabs.iter().any(|rect| hole_contains(*rect, point)));
        if with_window(window.windowNumber(), beneath) == Some(true) {
            return std::ptr::null_mut();
        }
    }
    let result: *mut AnyObject = unsafe { msg_send![super(this, NSView::class()), hitTest: point] };
    result
}

/// AppKit offers Cmd-key combos to every view, so the chrome took Cmd+Z/C/V/D… even while a page had focus.
/// While a page is focused they go to the page (and the Edit menu) instead.
extern "C-unwind" fn key_equivalent(this: &AnyObject, _cmd: Sel, event: &NSEvent) -> Bool {
    if crate::extensions::perform_command(event) {
        return Bool::YES;
    }
    if page_has_focus(event) {
        return Bool::NO;
    }
    let original = *CHROME_CLASS.get().expect("chrome class");
    unsafe { msg_send![super(this, original), performKeyEquivalent: event] }
}

/// Whether the event's window has a web page (or a view inside one) as first responder.
fn page_has_focus(event: &NSEvent) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Some(responder) = event.window(mtm).and_then(|window| window.firstResponder()) else {
        return false;
    };
    let mut view = responder.downcast::<NSView>().ok();
    while let Some(current) = view {
        if current.isKindOfClass(WKWebView::class()) {
            return true;
        }
        view = unsafe { current.superview() };
    }
    false
}

/// The event's keys in keystroke form (`ctrl-alt-cmd-shift-key`); None without Cmd or Ctrl,
/// so plain typing never reaches the keymap.
fn combo(event: &NSEvent) -> Option<String> {
    let flags = event.modifierFlags();
    let (ctrl, cmd) = (flags.contains(NSEventModifierFlags::Control), flags.contains(NSEventModifierFlags::Command));
    if !ctrl && !cmd {
        return None;
    }
    let key = match event.keyCode() {
        123 => "left".to_string(),
        124 => "right".into(),
        125 => "down".into(),
        126 => "up".into(),
        48 => "tab".into(),
        36 => "enter".into(),
        49 => "space".into(),
        51 => "backspace".into(),
        // Unshifted: Shift+[ is `shift-[`, not `{`.
        _ => ns_string(&*event.charactersByApplyingModifiers(NSEventModifierFlags::empty())?).to_lowercase(),
    };
    let mut out = String::new();
    for (flag, name) in [
        (NSEventModifierFlags::Control, "ctrl-"),
        (NSEventModifierFlags::Option, "alt-"),
        (NSEventModifierFlags::Command, "cmd-"),
        (NSEventModifierFlags::Shift, "shift-"),
    ] {
        if flags.contains(flag) {
            out.push_str(name);
        }
    }
    out.push_str(&key);
    Some(out)
}

fn bound(event: &NSEvent) -> Option<Shortcut> {
    let combo = combo(event)?;
    KEYMAP.with_borrow(|map| map.get(&combo).copied())
}

/// Runs in its own world; tells the app a modified key went unhandled, so a page-first shortcut still fires.
const KEY_FALLBACK_JS: &str = r#"addEventListener('keydown', (e) => {
  if (!e.metaKey && !e.ctrlKey) return;
  setTimeout(() => { if (!e.defaultPrevented) webkit.messageHandlers.nxShortcut.postMessage(''); }, 0);
}, true);"#;

/// Reports the first typing in a frame, so the tab isn't suspended with the text in it.
const EDIT_WATCH_JS: &str = r#"addEventListener('input', (e) => {
  if (!e.isTrusted || window.__nxEdited) return;
  window.__nxEdited = true;
  webkit.messageHandlers.nxShortcut.postMessage('edited');
}, true);"#;

fn key_world(mtm: MainThreadMarker) -> Retained<WKContentWorld> {
    unsafe { WKContentWorld::worldWithName(ns_string!("nxbrowser-keys"), mtm) }
}

/// `chrome.runtime` on pages that `patterns` let message an extension, from the page's next load on and in the
/// page showing now; see `connectable.js`.
pub(crate) fn add_connectable_script(view: &WKWebView, patterns: &[String], mtm: MainThreadMarker) {
    if patterns.is_empty() {
        return;
    }
    let source = include_str!("connectable.js").replace("__PATTERNS__", &serde_json::to_string(patterns).unwrap_or_else(|_| "[]".into()));
    let script = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(&source),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
            &WKContentWorld::pageWorld(mtm),
        )
    };
    unsafe {
        view.configuration().userContentController().addUserScript(&script);
        view.evaluateJavaScript_completionHandler(&NSString::from_str(&source), None);
    }
}

fn add_key_script(controller: &WKUserContentController, mtm: MainThreadMarker) {
    let script = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(KEY_FALLBACK_JS),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
            &key_world(mtm),
        )
    };
    // Every frame, for typing in embedded editors.
    let edits = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(EDIT_WATCH_JS),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
            &key_world(mtm),
        )
    };
    // Every frame: sign-in forms often live in iframes. Fills stay per frame, as replies go back to the asker.
    let passwords = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(include_str!("passwords.js")),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
            &key_world(mtm),
        )
    };
    let store = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(include_str!("store.js")),
            WKUserScriptInjectionTime::AtDocumentEnd,
            true,
            &key_world(mtm),
        )
    };
    unsafe {
        controller.addUserScript(&script);
        controller.addUserScript(&edits);
        controller.addUserScript(&passwords);
        controller.addUserScript(&store);
    }
}

fn reply_json(reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSString)>, json: &str) {
    let value = NSString::from_str(json);
    reply.call((Retained::as_ptr(&value).cast::<AnyObject>().cast_mut(), std::ptr::null_mut()));
}

/// The menu bar's shortcut menus, as `SHORTCUTS` ids; "-" is a separator.
const MENUS: &[(&str, &[&str])] = &[
    ("File", &["new_tab", "new_terminal", "new_space", "-", "close_tab", "close_window", "reopen_tab", "-", "screenshot_page", "screenshot_element", "print"]),
    ("View", &["reload", "hard_reload", "-", "zoom_in", "zoom_out", "zoom_reset", "-", "find", "clear_terminal", "command_palette", "-", "inspect"]),
    ("History", &["back", "forward", "-", "history", "downloads"]),
    ("Bookmarks", &["bookmark", "bookmarks"]),
    ("Window", &[
        "next_tab", "prev_tab", "-", "focus_left", "focus_right", "focus_up", "focus_down", "move_left", "move_right", "-",
        "maximize_window", "minimize_window", "tile_windows", "-", "next_space", "prev_space",
    ]),
];

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "NxShortcutMenuTarget"]
    struct NxShortcutMenuTarget;

    unsafe impl NSObjectProtocol for NxShortcutMenuTarget {}

    impl NxShortcutMenuTarget {
        /// A menu-bar item, whose tag is its index in `SHORTCUTS`, sends that shortcut to the key window.
        #[unsafe(method(runShortcut:))]
        fn run_shortcut(&self, item: &NSMenuItem) {
            let app = NSApplication::sharedApplication(self.mtm());
            // Keys already went to the key monitor (or the page first); the menu only shows them.
            if app.currentEvent().is_some_and(|event| event.r#type() == NSEventType::KeyDown) {
                return;
            }
            let Some(binding) = usize::try_from(item.tag()).ok().and_then(|tag| SHORTCUTS.get(tag)) else {
                return;
            };
            let window_no = [app.keyWindow(), app.mainWindow()]
                .into_iter()
                .flatten()
                .map(|window| window.windowNumber())
                .find(|&no| with_window(no, |state| state.events.is_some()) == Some(true));
            if let Some(window_no) = window_no {
                send_event(window_no, EngineEvent::Shortcut(binding.action));
            }
        }

        /// A `show_menu` item, whose tag is its index there.
        #[unsafe(method(pickContextItem:))]
        fn pick_context_item(&self, item: &NSMenuItem) {
            if let Ok(index) = usize::try_from(item.tag()) {
                send_event(CONTEXT_MENU_WINDOW.get(), EngineEvent::MenuPick(index));
            }
        }
    }
);

thread_local! {
    /// The window recording a shortcut (`MacEngine::record_keys`), which gets every key press meanwhile.
    static RECORDING: Cell<Option<isize>> = const { Cell::new(None) };
    /// The window whose `show_menu` menu is up.
    static CONTEXT_MENU_WINDOW: Cell<isize> = const { Cell::new(0) };
    /// Menu items hold their target weakly.
    static MENU_TARGET: Retained<NxShortcutMenuTarget> = {
        let this = NxShortcutMenuTarget::alloc(MainThreadMarker::new().expect("menus are built on the main thread")).set_ivars(());
        unsafe { msg_send![super(this), init] }
    };
}

/// The menu bar. WebKit's copy/paste/undo/select-all only run as Edit menu actions; Edit items have no target, so
/// they go to whatever has focus.
fn install_menu_bar(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let main = app.mainMenu().unwrap_or_else(|| {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!(""));
        app.setMainMenu(Some(&menu));
        menu
    });
    if main.itemWithTitle(ns_string!("Edit")).is_some() {
        return;
    }
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("NxBrowser"));
    if let Some(updates) = crate::updates::menu_item(mtm) {
        app_menu.addItem(&updates);
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    }
    app_menu.insertItem_atIndex(&menu_item(mtm, "About NxBrowser", sel!(orderFrontStandardAboutPanel:), "", false), 0);
    app_menu.insertItem_atIndex(&NSMenuItem::separatorItem(mtm), 1);
    if let Some(settings) = shortcut_item(mtm, "settings") {
        settings.setTitle(ns_string!("Settings…"));
        app_menu.addItem(&settings);
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    }
    app_menu.addItem(&menu_item(mtm, "Hide NxBrowser", sel!(hide:), "h", false));
    let others = menu_item(mtm, "Hide Others", sel!(hideOtherApplications:), "h", false);
    others.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    app_menu.addItem(&others);
    app_menu.addItem(&menu_item(mtm, "Show All", sel!(unhideAllApplications:), "", false));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&menu_item(mtm, "Quit NxBrowser", sel!(terminate:), "q", false));
    // AppKit may already have a main menu whose app item has an empty submenu; fill that item instead of skipping it.
    let app_item = if main.numberOfItems() > 0 { main.itemAtIndex(0) } else { None }.unwrap_or_else(|| {
        let item = NSMenuItem::new(mtm);
        main.insertItem_atIndex(&item, 0);
        item
    });
    app_item.setSubmenu(Some(&app_menu));
    let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Edit"));
    edit.addItem(&menu_item(mtm, "Undo", sel!(undo:), "z", false));
    edit.addItem(&menu_item(mtm, "Redo", sel!(redo:), "z", true));
    edit.addItem(&NSMenuItem::separatorItem(mtm));
    edit.addItem(&menu_item(mtm, "Cut", sel!(cut:), "x", false));
    edit.addItem(&menu_item(mtm, "Copy", sel!(copy:), "c", false));
    edit.addItem(&menu_item(mtm, "Paste", sel!(paste:), "v", false));
    edit.addItem(&menu_item(mtm, "Select All", sel!(selectAll:), "a", false));
    if let Some(copy_url) = shortcut_item(mtm, "copy_url") {
        edit.addItem(&NSMenuItem::separatorItem(mtm));
        edit.addItem(&copy_url);
    }
    let item = NSMenuItem::new(mtm);
    item.setTitle(ns_string!("Edit"));
    item.setSubmenu(Some(&edit));
    main.addItem(&item);
    for (title, ids) in MENUS {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
        for id in *ids {
            if let Some(item) = if *id == "-" { Some(NSMenuItem::separatorItem(mtm)) } else { shortcut_item(mtm, id) } {
                menu.addItem(&item);
            }
        }
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(title));
        item.setSubmenu(Some(&menu));
        main.addItem(&item);
    }
    refresh_menu_keys(mtm);
}

/// A menu-bar item running the `SHORTCUTS` entry `id`; its keys are filled in by `refresh_menu_keys`.
fn shortcut_item(mtm: MainThreadMarker, id: &str) -> Option<Retained<NSMenuItem>> {
    let index = SHORTCUTS.iter().position(|binding| binding.id == id)?;
    let item = menu_item(mtm, SHORTCUTS[index].label, sel!(runShortcut:), "", false);
    item.setTag(index as isize);
    MENU_TARGET.with(|target| unsafe { item.setTarget(Some(target)) });
    Some(item)
}

/// Shows each menu-bar shortcut's current keys, so rebinding one in Settings shows up there too.
fn refresh_menu_keys(mtm: MainThreadMarker) {
    let Some(main) = NSApplication::sharedApplication(mtm).mainMenu() else {
        return;
    };
    for menu in main.itemArray().iter().filter_map(|item| item.submenu()) {
        for item in menu.itemArray().iter().filter(|item| item.action() == Some(sel!(runShortcut:))) {
            let Some(binding) = SHORTCUTS.get(item.tag() as usize) else {
                continue;
            };
            let keys = KEYMAP.with_borrow(|map| map.iter().find(|(_, action)| **action == binding.action).map(|(keys, _)| keys.clone()));
            let (key, mask) = menu_keys(keys.as_deref().unwrap_or(""));
            item.setKeyEquivalent(&NSString::from_str(&key));
            item.setKeyEquivalentModifierMask(mask);
        }
    }
}

/// A keystroke (`ctrl-cmd-shift-left`) as an AppKit key equivalent; empty for keys a menu can't show.
fn menu_keys(keys: &str) -> (String, NSEventModifierFlags) {
    let (mut rest, mut mask) = (keys, NSEventModifierFlags::empty());
    let prefixes = [
        ("ctrl-", NSEventModifierFlags::Control),
        ("alt-", NSEventModifierFlags::Option),
        ("cmd-", NSEventModifierFlags::Command),
        ("shift-", NSEventModifierFlags::Shift),
    ];
    while let Some((tail, flag)) = prefixes.iter().find_map(|(prefix, flag)| Some((rest.strip_prefix(prefix)?, *flag))) {
        rest = tail;
        mask |= flag;
    }
    let key = match rest {
        "left" => "\u{F702}",
        "right" => "\u{F703}",
        "up" => "\u{F700}",
        "down" => "\u{F701}",
        "tab" => "\t",
        "enter" => "\r",
        "space" => " ",
        "backspace" => "\u{8}",
        key if key.chars().count() == 1 => key,
        _ => return (String::new(), NSEventModifierFlags::empty()),
    };
    (key.to_string(), mask)
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Sel, key: &str, shift: bool) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::from_str(key))
    };
    if shift {
        item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    }
    item
}

fn ns_string(value: &NSString) -> String {
    objc2::rc::autoreleasepool(|pool| unsafe { value.to_str(pool).to_string() })
}

#[cfg(test)]
mod tests {
    use super::{error_page, menu_keys, unify_data_root};
    use objc2_app_kit::NSEventModifierFlags as Flags;

    #[test]
    fn error_page_escapes_its_text() {
        let page = error_page("Can't <Open>", "a & \"b\"", Some(("Go <on>", "x:\"y")));
        assert!(page.contains("<h1>Can't &lt;Open&gt;</h1>"));
        assert!(page.contains("<p>a &amp; &quot;b&quot;</p>"));
        assert!(page.contains("<a href=\"x:&quot;y\">Go &lt;on&gt;</a>"));
        assert!(!error_page("t", "d", None).contains("<a "));
    }

    #[test]
    fn keystrokes_become_menu_key_equivalents() {
        assert_eq!(menu_keys("cmd--"), ("-".to_string(), Flags::Command));
        assert_eq!(menu_keys("ctrl-cmd-shift-left"), ("\u{F702}".to_string(), Flags::Control | Flags::Command | Flags::Shift));
        assert_eq!(menu_keys("alt-cmd-t"), ("t".to_string(), Flags::Option | Flags::Command));
        assert_eq!(menu_keys("f5"), (String::new(), Flags::empty()));
        assert_eq!(menu_keys(""), (String::new(), Flags::empty()));
    }
    use std::fs;

    #[test]
    fn unbundled_stores_merge_into_bundled_root() {
        let root = std::env::temp_dir().join(format!("nx-webkit-{}", uuid::Uuid::new_v4()));
        let legacy = root.join("nxbrowser/WebsiteDataStore");
        let canonical = root.join("dev.nxbrowser.app/WebsiteDataStore");
        let write = |dir: &std::path::Path, store: &str, body: &str| {
            fs::create_dir_all(dir.join(store).join("Cookies")).unwrap();
            fs::write(dir.join(store).join("Cookies/Cookies.binarycookies"), body).unwrap();
        };
        write(&canonical, "shared", "bundled-older");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&legacy, "shared", "unbundled-newer");
        write(&legacy, "only-legacy", "legacy");

        unify_data_root(&root).unwrap();
        unify_data_root(&root).unwrap();

        let read = |store: &str| fs::read_to_string(canonical.join(store).join("Cookies/Cookies.binarycookies")).unwrap();
        assert_eq!(read("shared"), "unbundled-newer");
        assert_eq!(read("only-legacy"), "legacy");
        assert!(fs::symlink_metadata(&legacy).unwrap().file_type().is_symlink());
        assert_eq!(read_via(&legacy, "shared"), "unbundled-newer");
        let kept = fs::read_dir(root.join("nxbrowser")).unwrap().filter_map(Result::ok).any(|e| e.file_name().to_string_lossy().starts_with("WebsiteDataStore.old-"));
        assert!(kept, "replaced store must be kept, not deleted");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn session_cookies_round_trip_and_persistent_ones_are_skipped() {
        use objc2_foundation::{NSDictionary, NSHTTPCookie, NSString, NSURL};
        let url = NSURL::URLWithString(&NSString::from_str("https://example.com/")).unwrap();
        let cookies = |header: &str| {
            let fields = NSDictionary::from_slices(&[&*NSString::from_str("Set-Cookie")], &[&*NSString::from_str(header)]);
            NSHTTPCookie::cookiesWithResponseHeaderFields_forURL(&fields, &url)
        };
        let path = std::env::temp_dir().join(format!("nx-cookies-{}/store.plist", uuid::Uuid::new_v4()));
        super::write_session_cookies(&path, &cookies("sid=abc; Path=/; Secure; HttpOnly"));
        let back = super::read_session_cookies(&path).unwrap();
        assert_eq!(back.len(), 1);
        let cookie = back.objectAtIndex(0);
        assert_eq!((cookie.name().to_string(), cookie.value().to_string()), ("sid".into(), "abc".into()));
        assert!(cookie.isSessionOnly() && cookie.isSecure() && cookie.isHTTPOnly());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // Only persistent cookies left: WebKit keeps those itself, so the snapshot goes away.
        super::write_session_cookies(&path, &cookies("keep=1; Path=/; Max-Age=3600"));
        assert!(!path.exists());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn private_cookie_snapshots_are_deleted_not_restored() {
        let dir = std::env::temp_dir().join(format!("nx-snapshots-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let store = uuid::Uuid::new_v4().to_string();
        let private = format!("{}{}", super::PRIVATE_PREFIX, uuid::Uuid::new_v4());
        for name in [&store, &private] {
            fs::write(dir.join(format!("{name}.plist")), "x").unwrap();
        }
        assert_eq!(super::cookie_snapshots(&dir), std::collections::HashSet::from([store.clone()]));
        assert!(dir.join(format!("{store}.plist")).exists());
        assert!(!dir.join(format!("{private}.plist")).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    fn read_via(dir: &std::path::Path, store: &str) -> String {
        fs::read_to_string(dir.join(store).join("Cookies/Cookies.binarycookies")).unwrap()
    }
}
