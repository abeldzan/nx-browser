//! The new tab page: native views the engine puts where a blank tab's page would go.

use crate::native::{text, title, Initial, Ink, Node, Pop, Weight, HOME_QUERY};
use crate::settings::menu_item;
use crate::window::{site_host, site_image, BrowserWindow, Popover};
use browser_core::Bookmark;
use browser_engine::WebEngine;
use std::collections::HashSet;
use std::rc::Rc;

/// A row a tile's menu adds after the common ones; shared, as the menu is built again on each right-click.
type Extra = Rc<dyn Fn(&mut BrowserWindow)>;

/// Bookmarks along the top before the rest collapse into "N more".
const BAR_MARKS: usize = 12;
/// The search capsule's height.
const FIELD_H: f64 = 48.;
/// A tile's width, and the side of the card its icon sits on.
const TILE_W: f64 = 92.;
const TILE_CARD: f64 = 64.;

impl BrowserWindow {
    /// Builds the new tab page of every blank tab in this space, and drops the ones no longer blank.
    pub(crate) fn sync_homes(&mut self) {
        let blank = self.model.lock().session_tabs().into_iter().filter(|tab| crate::window::is_blank(&tab.url)).map(|tab| tab.id.clone()).collect::<Vec<_>>();
        // Terminal screens go where pages would, as new tab pages do.
        let terminals = self.model.lock().session_tabs().into_iter().filter(|tab| crate::terminal::is_terminal(&tab.url)).map(|tab| (tab.id.clone(), tab.url.clone())).collect::<Vec<_>>();
        self.engine.keep_homes(&blank.iter().cloned().chain(terminals.iter().map(|(id, _)| id.clone())).collect::<Vec<_>>());
        for (id, url) in &terminals {
            if let Some(screen) = crate::terminal::screen_for(id, url) {
                self.engine.set_screen(id, &screen);
            }
        }
        if blank.is_empty() {
            self.home_actions.clear();
            return;
        }
        let (bookmarks, recent) = {
            let model = self.model.lock();
            let bookmarks = model.bookmarks().unwrap_or_default();
            // Pinned sites already have a tile; recent skips them too.
            let mut hosts = bookmarks.iter().filter(|b| b.pinned).map(|b| site_host(&b.url)).collect::<HashSet<_>>();
            let recent = model.history().unwrap_or_default().into_iter().filter(|entry| hosts.insert(site_host(&entry.url))).take(8).map(|entry| (entry.url, entry.title)).collect::<Vec<_>>();
            (bookmarks, recent)
        };
        let (pinned, saved): (Vec<_>, Vec<_>) = bookmarks.into_iter().partition(|b| b.pinned);
        let mut pop = Pop::home();
        // The page reaches up under its title strip; its content starts below.
        let cover = self.strip_cover();
        for id in blank {
            let (width, height) = self.page_sizes.get(&id).copied().unwrap_or((800., 600.));
            // The page stretches with its tab; it is rebuilt only every 32pt, to flow the tiles and bookmarks again.
            let width = ((width / 32.).floor() * 32.).max(32.);
            let page = home_page(&id, width, height, cover, &pinned, &saved, &recent, &mut pop);
            self.engine.set_home(&id, width, &page);
        }
        self.home_actions = pop.actions;
    }

    /// Arrows, Return, Tab and Esc in a new tab page's search field.
    pub(crate) fn home_key(&mut self, key: &str) {
        let count = self.suggestions.len();
        match key {
            "down" if count > 0 => self.suggestion = Some(self.suggestion.map_or(0, |at| (at + 1) % count)),
            "up" if count > 0 => self.suggestion = Some(self.suggestion.map_or(count - 1, |at| (at + count - 1) % count)),
            "enter" => {
                let picked = self.suggestion.and_then(|at| self.suggestions.get(at)).map(|(url, _, _)| url.clone());
                let typed = self.typed(HOME_QUERY);
                if let Some(target) = picked.or_else(|| (!typed.trim().is_empty()).then_some(typed)) {
                    self.set_typed(HOME_QUERY, String::new());
                    self.commit_navigation(&target);
                }
            }
            // Tab fills the picked suggestion, or the first, into the field to edit before going.
            "tab" if count > 0 => {
                let text = self.suggestions[self.suggestion.unwrap_or(0).min(count - 1)].0.clone();
                self.set_typed(HOME_QUERY, text.clone());
                self.update_suggestions(text);
            }
            "escape" if count > 0 => self.suggestions.clear(),
            "escape" => self.engine.focus_chrome(),
            _ => return,
        }
        self.notify();
    }
}

/// Tab `id`'s new tab page for a page area `width` × `height`.
#[allow(clippy::too_many_arguments)]
fn home_page(id: &str, width: f64, height: f64, cover: f64, pinned: &[Bookmark], saved: &[Bookmark], recent: &[(String, String)], pop: &mut Pop) -> Node {
    let open = |pop: &mut Pop, url: &str| {
        let (id, url) = (id.to_string(), url.to_string());
        pop.act(move |this| {
            this.focus_window(&id);
            this.commit_navigation(&url);
        })
    };
    // A click anywhere on the pill, not just on the line of text, starts typing.
    let start = {
        let id = id.to_string();
        pop.act(move |this| this.engine.focus_home(&id))
    };
    // A Liquid Glass capsule, as the toolbar's controls are. Its hover highlight takes the capsule's ends (a bare item's is a rectangle that showed past them).
    let field = Node::Glass {
        radius: FIELD_H / 2.,
        child: Box::new(Node::Round {
            radius: FIELD_H / 2.,
            tint: None,
            child: Box::new(Node::Item {
                height: FIELD_H,
                click: Some(start),
                drag: None,
                children: vec![
                    Node::Width(6., Box::new(Node::Spacer)),
                    Node::Glyph { name: "magnifyingglass", size: 16., ink: Ink::Secondary },
                    Node::Search { field: HOME_QUERY, value: Initial(String::new()), placeholder: "Search or enter website name".into(), size: 17. },
                ],
            }),
        }),
    };
    // A tile's right-click menu: open it here or in a new tab, copy its link, then `extra` rows.
    let menu = |pop: &mut Pop, url: &str, extra: Vec<(&'static str, Extra)>| {
        let (id, url) = (id.to_string(), url.to_string());
        pop.act(move |this| {
            let (here, new, copy) = ((id.clone(), url.clone()), (id.clone(), url.clone()), url.clone());
            let mut rows = vec![
                menu_item("Open", true, move |this| {
                    this.focus_window(&here.0);
                    this.commit_navigation(&here.1);
                }),
                menu_item("Open in New Tab", true, move |this| this.new_tab_in(&new.0, Some(&new.1))),
                menu_item("Copy Link", true, move |_| browser_engine_macos::set_clipboard_text(&copy)),
                None,
            ];
            rows.extend(extra.iter().map(|(label, run)| {
                let run = run.clone();
                menu_item(*label, true, move |this| run(this))
            }));
            let (x, y) = this.engine.pointer().unwrap_or_default();
            this.show_menu(rows, crate::geom::point(x as f32, y as f32));
        })
    };
    let mut tiles = Vec::new();
    for bookmark in pinned.iter().rev() {
        let (edit, unpin) = (bookmark.clone(), bookmark.clone());
        let extra: Vec<(&'static str, Extra)> = vec![
            ("Edit…", Rc::new(move |this: &mut BrowserWindow| this.open_bookmark_editor(Some(&edit)))),
            (
                "Remove from Favorites",
                Rc::new(move |this: &mut BrowserWindow| {
                    let _ = this.model.lock().save_bookmark(Some(&unpin.id), &unpin.url, &unpin.title, false);
                    this.notify();
                }),
            ),
        ];
        let menu = menu(pop, &bookmark.url, extra);
        tiles.push(tile(open(pop, &bookmark.url), Some(menu), &bookmark.url, &bookmark.title));
    }
    let add = pop.act(|this| this.open_bookmark_editor(None));
    tiles.push(tile_box(add, None, Node::Glyph { name: "plus", size: 22., ink: Ink::Secondary }, text("Add", 11., Weight::Regular, Ink::Secondary)));
    let mut column = vec![field, Node::Height(8., Box::new(Node::Spacer)), grid("Favorites", tiles)];
    if !recent.is_empty() {
        let tiles = recent
            .iter()
            .map(|(url, name)| {
                let (pin_url, pin_title) = (url.clone(), name.clone());
                let pin: Extra = Rc::new(move |this: &mut BrowserWindow| {
                    let _ = this.model.lock().save_bookmark(None, &pin_url, &pin_title, true);
                    this.notify();
                });
                let site = site_host(url);
                let forget: Extra = Rc::new(move |this: &mut BrowserWindow| {
                    let _ = this.model.lock().delete_history_site(&site);
                    this.notify();
                });
                let menu = menu(pop, url, vec![("Add to Favorites", pin), ("Remove from History", forget)]);
                tile(open(pop, url), Some(menu), url, name)
            })
            .collect();
        column.push(grid("Recently Visited", tiles));
    }
    // Bookmarks as a bar of chips along the top, like a bookmarks bar.
    let mut chips = saved
        .iter()
        .take(BAR_MARKS)
        .map(|bookmark| {
            let name = if bookmark.title.is_empty() { site_host(&bookmark.url) } else { bookmark.title.clone() };
            let name = if name.chars().count() > 24 { format!("{}…", name.chars().take(23).collect::<String>()) } else { name };
            chip(open(pop, &bookmark.url), vec![site_image(&bookmark.url, 14.), text(name, 12., Weight::Regular, Ink::Primary)])
        })
        .collect::<Vec<_>>();
    if saved.len() > BAR_MARKS {
        let more = pop.act(|this| {
            this.popover = Some(Popover::Bookmarks);
            this.notify();
        });
        chips.push(chip(more, vec![text(format!("{} more", saved.len() - BAR_MARKS), 12., Weight::Regular, Ink::Secondary)]));
    }
    let content = (width - 48.).clamp(200., 680.);
    let top = (height * 0.18).round().max(16.);
    let mut page = vec![Node::Height(cover, Box::new(Node::Spacer))];
    if !chips.is_empty() {
        page.push(Node::Flow { gap: 6., center: true, children: chips });
    }
    // A `Height`, which a resize sets on the page in place.
    page.push(Node::Height(top, Box::new(Node::Spacer)));
    page.push(Node::Center(Box::new(Node::Width(content, Box::new(Node::Column { gap: 24., pad: (0., 0.), children: column })))));
    Node::Column { gap: 0., pad: (24., 12.), children: page }
}

/// A site tile: its icon on a card over its name, opening `open` on click and `menu` on a right-click.
fn tile(open: u32, menu: Option<u32>, url: &str, name: &str) -> Node {
    let name = if name.is_empty() { site_host(url) } else { name.to_string() };
    tile_box(open, menu, site_image(url, 36.), title(name, 11., Weight::Regular, Ink::Primary))
}

/// `icon` centred on a rounded card over `label`, as Safari's Favorites are. The card is the button, so its hover
/// highlight takes the card's corners.
fn tile_box(open: u32, menu: Option<u32>, icon: Node, label: Node) -> Node {
    let card = Node::Round { radius: 16., tint: Some(Ink::Tertiary), child: Box::new(Node::Item { height: TILE_CARD, click: Some(open), drag: None, children: vec![Node::Center(Box::new(icon))] }) };
    let tile = Node::Column { gap: 7., pad: (0., 0.), children: vec![Node::Center(Box::new(Node::Width(TILE_CARD, Box::new(card)))), Node::Center(Box::new(label))] };
    let tile = match menu {
        Some(action) => Node::Menu { action, child: Box::new(tile) },
        None => tile,
    };
    Node::Width(TILE_W, Box::new(tile))
}

/// A bookmarks-bar capsule.
fn chip(open: u32, children: Vec<Node>) -> Node {
    Node::Round { radius: 13., tint: None, child: Box::new(Node::Item { height: 26., click: Some(open), drag: None, children }) }
}

/// A section: its title over a wrapping grid of tiles.
fn grid(label: &str, tiles: Vec<Node>) -> Node {
    Node::Column { gap: 10., pad: (0., 0.), children: vec![text(label, 15., Weight::Semibold, Ink::Primary), Node::Flow { gap: 6., center: false, children: tiles }] }
}
