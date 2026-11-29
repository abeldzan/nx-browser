//! The rail down the main window's left side, a native sidebar: profiles, then the active profile's spaces, then
//! the tools and pinned extensions. Always in view, so nothing in it waits on the window's edge, where a full-screen
//! window has the Dock and the menu bar.

use crate::native::{Ink, Node, Pop};
use crate::window::{paint, profile_badge_node, BrowserWindow, Popover};
use browser_engine::LogicalRect;
use crate::geom::{point, size, Bounds};

/// The sidebar's width, flush with the window's left edge, top and foot.
pub(crate) const RAIL_W: f32 = 50.;
const BADGE: f64 = 30.;
/// The rail's `Reorder` list, in `EngineEvent::ListReorder`.
pub(crate) const RAIL_LIST: u32 = 1;

impl BrowserWindow {
    /// Builds the rail for this frame, and records where its badges and popover buttons landed.
    pub(crate) fn sync_rail(&mut self, pop: &mut Pop, bars: &mut Vec<&'static str>) {
        // A space or window torn off into its own OS window has no rail.
        if self.model.detached.is_some() {
            return;
        }
        let paint = paint();
        let (profiles, active) = {
            let model = self.model.lock();
            (model.profiles.clone(), model.active_profile_id.clone())
        };
        let activity = self.profile_activity();
        let width = f64::from(RAIL_W);
        // The window's close, minimize and zoom buttons, stacked at the sidebar's head.
        let lights = self.engine.place_traffic_lights((width / 2., 14.), true) + 10.;
        let mut switches = Vec::new();
        let badges = profiles
            .iter()
            .enumerate()
            .map(|(index, profile)| {
                let id = profile.id.clone();
                let switch = pop.act(move |this| {
                    this.with_model(|model| {
                        let _ = model.switch_profile(&id);
                    });
                    this.refresh_url();
                });
                switches.push((switch, profile.id.clone()));
                let mut badge = profile_badge_node(profile, profile.id == active, BADGE, paint);
                if let Node::Swatch { action, .. } = &mut badge {
                    *action = Some(switch);
                }
                // Privacy dots in the corner: green camera, orange microphone, grey sound.
                let state = activity.get(&profile.id).copied().unwrap_or_default();
                let dot = |rgb: [f64; 3]| Node::Image { path: None, letter: String::new(), rgb, size: 5., radius: 2.5 };
                let dots = [(state.camera, [0.19, 0.82, 0.35]), (state.microphone, [1., 0.62, 0.04]), (state.sound, [0.56, 0.56, 0.58])]
                    .into_iter()
                    .filter(|(on, _)| *on)
                    .map(|(_, rgb)| dot(rgb))
                    .collect::<Vec<_>>();
                let id = profile.id.clone();
                let menu = pop.act(move |this| {
                    let (x, y) = this.engine.pointer().unwrap_or_default();
                    this.open_rail_menu(id.clone(), index, point(x as f32, y as f32));
                });
                let child = if dots.is_empty() { badge } else { Node::Overlay { child: Box::new(badge), corner: Box::new(Node::Row { gap: 2., children: dots }) } };
                Node::Menu { action: menu, child: Box::new(child) }
            })
            .collect();
        let tool = |pop: &mut Pop, symbol: &'static str, tip: &'static str, on: bool, run: fn(&mut Self)| -> (u32, Node) {
            let action = pop.act(run);
            (action, Node::SymbolButton { symbol, tip, action, on, size: BADGE })
        };
        let (_, new_profile) = tool(pop, "plus", "New Profile", false, |this| this.open_new_profile());
        let mut tools = Vec::new();
        if !self.tab_window {
            tools.push(tool(pop, "square.on.square", "Windows", false, |this| this.open_windows_menu()).1);
        }
        let (history, history_tool) = tool(pop, "clock", "History", self.popover == Some(Popover::History) || self.history_modal, |this| this.toggle_popover(Popover::History));
        let (bookmarks, bookmarks_tool) = tool(pop, "bookmark", "Bookmarks", self.popover == Some(Popover::Bookmarks), |this| this.toggle_popover(Popover::Bookmarks));
        let (extensions, extensions_tool) = tool(pop, "puzzlepiece.extension", "Extensions", self.popover == Some(Popover::Extensions), |this| this.toggle_popover(Popover::Extensions));
        tools.extend([history_tool, bookmarks_tool, extensions_tool]);
        tools.extend(self.pinned_extensions(pop, rail_button));
        if matches!(crate::update::status(), crate::update::Status::Ready { .. }) {
            let restart = pop.act(|_| crate::update::restart());
            tools.push(Node::SymbolButton { symbol: "arrow.triangle.2.circlepath", tip: "Restart to Update", action: restart, on: true, size: BADGE });
        }
        let (downloads, mut downloads_tool) = tool(pop, "arrow.down.circle", "Downloads", self.popover == Some(Popover::Downloads), |this| this.toggle_popover(Popover::Downloads));
        // `web_downloads` holds exactly the downloads still being written.
        if !self.web_downloads.is_empty() {
            let [r, g, b] = crate::native::rgb(paint.accent);
            let dot = Node::Image { path: None, letter: String::new(), rgb: [r, g, b], size: 6., radius: 3. };
            downloads_tool = Node::Overlay { child: Box::new(downloads_tool), corner: Box::new(dot) };
        }
        let (_, settings) = tool(pop, "gearshape", "Settings", self.settings_open, |this| this.toggle_settings());
        // No height in the content: the sidebar stretches it, so resizing the window rebuilds nothing.
        let (spaces, space_switches) = self.space_tiles(pop, BADGE);
        let profiles = Node::Column {
            gap: 8.,
            pad: (0., 0.),
            children: vec![Node::Reorder { list: RAIL_LIST, gap: 8., horizontal: false, children: badges }, Node::Center(Box::new(new_profile)), Node::Separator, spaces],
        };
        let mut children = vec![
            // Room for the lights: the column's padding and gap come on top.
            Node::Height(lights - 12., Box::new(Node::Spacer)),
            Node::Scroll { max: f64::INFINITY, child: Box::new(profiles) },
            Node::Spacer,
        ];
        let centred = |tool: Node| Node::Center(Box::new(tool));
        let rows = tools.len() + 2;
        children.extend(tools.into_iter().map(centred));
        children.extend([Node::Separator, centred(downloads_tool), centred(settings)]);
        // Room for the tools and a badge: the profiles and spaces scroll in what is left.
        let height = f64::from(self.viewport().height).max((rows + 1) as f64 * (BADGE + 6.) + 7.);
        let content = Node::Column { gap: 6., pad: ((width - BADGE) / 2., 6.), children };
        let frame = LogicalRect { x: 0., y: 0., width, height };
        self.engine.set_sidebar("rail", frame, &content);
        bars.push("rail");
        // Where the badges and space tiles are, for a window dragged over the rail, and the tools, for their popovers.
        let rect = |frame: &LogicalRect| Bounds::new(point(frame.x as f32, frame.y as f32), size(frame.width as f32, frame.height as f32));
        let mut renamed = None;
        for (action, frame) in self.engine.bar_items("rail") {
            let anchored = [(downloads, Popover::Downloads), (history, Popover::History), (bookmarks, Popover::Bookmarks), (extensions, Popover::Extensions)];
            if let Some((_, kind)) = anchored.iter().find(|(tool, _)| *tool == action) {
                self.popover_anchors.insert(*kind, rect(&frame));
            } else if let Some((_, id)) = switches.iter().find(|(switch, _)| *switch == action) {
                self.rail_badges.push((id.clone(), rect(&frame)));
            } else if let Some((_, id)) = space_switches.iter().find(|(switch, _)| *switch == action) {
                self.space_chips.push((id.clone(), rect(&frame)));
                if self.space_rename.as_ref() == Some(id) {
                    renamed = Some(frame);
                }
            }
        }
        if let Some(tile) = renamed {
            self.sync_space_rename(tile, pop, bars);
        }
    }

    /// A profile badge dragged from slot `from` to `to`.
    pub(crate) fn reorder_rail(&mut self, from: usize, to: usize) {
        let id = self.model.lock().profiles.get(from).map(|profile| profile.id.clone());
        if let Some(id) = id {
            self.with_model(|model| {
                let _ = model.move_profile(&id, to);
            });
            self.notify();
        }
    }
}

/// A rail tool showing `icon`, as the symbol buttons around it: a badge-sized tile that highlights under the pointer.
fn rail_button(action: u32, icon: Node) -> Node {
    let item = Node::Item { height: BADGE, click: Some(action), drag: None, children: vec![Node::Center(Box::new(icon))] };
    Node::Width(BADGE, Box::new(Node::Round { radius: BADGE * 0.27, tint: None::<Ink>, child: Box::new(item) }))
}
