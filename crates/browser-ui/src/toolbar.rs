//! A torn-off window's tools, which the main window keeps in its rail: pinned extensions, page actions, find,
//! windows, history, bookmarks and extensions, in one Liquid Glass capsule at the title bar's right end.

use crate::native::{text, Ink, Key, Node, Pop, Style, Weight};
use crate::window::{BrowserWindow, Popover};
use browser_engine::LogicalRect;
use crate::geom::{point, size, Bounds};

const BUTTON: f64 = 28.;
const HEIGHT: f64 = 26.;

impl BrowserWindow {
    pub(crate) fn sync_toolbar(&mut self, pop: &mut Pop, bars: &mut Vec<&'static str>) {
        if self.model.detached.is_none() {
            return;
        }
        let mut tools = Vec::new();
        if self.store_page_id().is_some() {
            tools.push(Node::Button { title: "Add to NxBrowser".into(), action: self.add_from_store(pop), style: Style::Primary, key: Key::None, enabled: true });
        }
        tools.extend(self.pinned_extensions(pop, button));
        // The visible way back, besides dropping the title bar on the main window's rail.
        let merge = pop.act(|this| {
            this.merge_requested = true;
            this.notify();
        });
        tools.push(button(merge, glyph("rectangle.portrait.and.arrow.right")));
        if matches!(crate::update::status(), crate::update::Status::Ready { .. }) {
            let restart = pop.act(|_| crate::update::restart());
            tools.push(Node::Button { title: "Restart to Update".into(), action: restart, style: Style::Primary, key: Key::None, enabled: true });
        }
        let mut anchors = Vec::new();
        let find = pop.act(Self::toggle_find);
        tools.push(selected(self.find_here(), button(find, glyph("magnifyingglass"))));
        if !self.tab_window {
            let windows = pop.act(|this| this.open_windows_menu());
            tools.push(button(windows, glyph("square.on.square")));
        }
        for (kind, icon, on) in [
            (Popover::History, glyph("clock"), self.popover == Some(Popover::History) || self.history_modal),
            (Popover::Bookmarks, glyph("bookmark"), self.popover == Some(Popover::Bookmarks)),
            (Popover::Extensions, Node::Svg { data: crate::native::asset(crate::PUZZLE_ICON).unwrap_or_default(), size: 14., ink: Ink::Secondary }, self.popover == Some(Popover::Extensions)),
        ] {
            let toggle = pop.act(move |this| this.toggle_popover(kind));
            anchors.push((toggle, kind));
            tools.push(selected(on, button(toggle, icon)));
        }
        let content = Node::Column { gap: 0., pad: (4., (HEIGHT - 22.) / 2.), children: vec![Node::Row { gap: 2., children: tools }] };
        let (right, top) = (f64::from(self.viewport().width) - 8., (f64::from(self.titlebar_h()) - HEIGHT) / 2.);
        self.engine.set_bar("toolbar", LogicalRect { x: right, y: top, width: 0., height: HEIGHT }, Some(HEIGHT / 2.), &content);
        bars.push("toolbar");
        for (action, frame) in self.engine.bar_items("toolbar") {
            if let Some((_, kind)) = anchors.iter().find(|(toggle, _)| *toggle == action) {
                let bounds = Bounds::new(point(frame.x as f32, frame.y as f32), size(frame.width as f32, frame.height as f32));
                self.popover_anchors.insert(*kind, bounds);
            }
        }
    }

    /// Installs the Chrome Web Store listing the active page shows.
    pub(crate) fn add_from_store(&self, pop: &mut Pop) -> u32 {
        pop.act(|this| {
            if let Some(id) = this.store_page_id() {
                this.install_from_store(id);
            }
            this.notify();
        })
    }

    /// A button per enabled, pinned extension (`wrap` making its icon one), badged as the extension sets it; a click
    /// runs its action at the pointer.
    pub(crate) fn pinned_extensions(&mut self, pop: &mut Pop, wrap: fn(u32, Node) -> Node) -> Vec<Node> {
        let (store, tab) = (self.active_store(), self.active_tab_id());
        let pinned = self.model.lock().extensions.iter().filter(|extension| extension.enabled && extension.pinned).cloned().collect::<Vec<_>>();
        pinned
            .into_iter()
            .map(|extension| {
                let id = extension.id.clone();
                // WebKit's icon follows `action.setIcon`; the manifest's stands in until the extension has loaded.
                let icon = self.engine.extensions().action_icon(&id, &store, tab.as_deref()).or_else(|| self.ext_meta.get(&id).and_then(|meta| meta.icon.clone()));
                let badge = self.engine.extensions().badge(&id, &store, tab.as_deref());
                let enabled = self.engine.extensions().action_enabled(&id, &store, tab.as_deref());
                let tip = Some(self.engine.extensions().action_label(&id, &store, tab.as_deref())).filter(|label| !label.is_empty()).unwrap_or_else(|| extension.name.clone());
                let open = pop.act({
                    let id = id.clone();
                    move |this| {
                        let (x, y) = this.engine.pointer().unwrap_or_default();
                        this.open_extension(&id, point(x as f32, y as f32));
                    }
                });
                let menu = pop.act(move |this| {
                    let at = this.engine.pointer().unwrap_or_default();
                    let (store, tab) = (this.active_store(), this.active_tab_id());
                    this.engine.show_action_menu(&id, &store, tab.as_deref(), at);
                });
                let image = crate::extensions::extension_image(&extension.name, icon, 16.);
                let item = Node::Tip { tip, child: Box::new(wrap(open, if enabled { image } else { Node::Faded(Box::new(image)) })) };
                let item = Node::Menu { action: menu, child: Box::new(item) };
                if badge.is_empty() { item } else { Node::Overlay { child: Box::new(item), corner: Box::new(text(badge, 8., Weight::Semibold, Ink::Accent)) } }
            })
            .collect()
    }
}

impl BrowserWindow {
    /// This space's windows, as Safari's tab overview button lists tabs: picking one brings it forward (back from
    /// minimized too); then tiling on or off.
    pub(crate) fn open_windows_menu(&mut self) {
        let tabs = self.model.lock().session_tabs().into_iter().cloned().collect::<Vec<_>>();
        let mut rows = Vec::new();
        let mut seen = Vec::new();
        for tab in tabs.iter().filter(|tab| self.is_front(&tab.id)) {
            let group = self.group_id(&tab.id);
            if seen.contains(&group) {
                continue;
            }
            seen.push(group);
            let minimized = self.chrome.get(&tab.id).is_some_and(|chrome| chrome.minimized);
            let label = crate::tabs::tab_label(&tab.title, &tab.url);
            let label = if minimized { format!("{label} (Minimized)") } else { label };
            let id = tab.id.clone();
            rows.push(crate::settings::menu_item(label, true, move |this| this.focus_window(&id)));
        }
        rows.push(None);
        let session = self.model.lock().active_session_id.clone();
        let label = if self.free_space() { "Tile Windows" } else { "Float Windows" };
        rows.push(crate::settings::menu_item(label, true, move |this| this.toggle_free(&session)));
        let (x, y) = self.engine.pointer().unwrap_or_default();
        self.show_menu(rows, point(x as f32, y as f32));
    }
}

impl BrowserWindow {
    /// Opens the find bar, or closes it when it is open here.
    pub(crate) fn toggle_find(&mut self) {
        if self.find_here() {
            self.close_find();
        } else {
            self.open_find();
        }
        self.notify();
    }
}

fn glyph(name: &'static str) -> Node {
    Node::Glyph { name, size: 13., ink: Ink::Secondary }
}

/// A square tool button showing `icon`.
fn button(action: u32, icon: Node) -> Node {
    Node::Width(BUTTON, Box::new(Node::Round { radius: HEIGHT / 2. - 2., tint: None, child: Box::new(Node::Item { height: 22., click: Some(action), drag: None, children: vec![Node::Center(Box::new(icon))] }) }))
}

/// `tool`, marked with an accent wash while what it opens is open.
fn selected(on: bool, tool: Node) -> Node {
    // Concentric with the 26pt capsule, 2pt in, as the window strips' tabs are.
    let radius = HEIGHT / 2. - 2.;
    Node::Round { radius, tint: on.then_some(Ink::Accent), child: Box::new(tool) }
}
