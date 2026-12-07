//! Minimized windows: a small Liquid Glass squircle along the stage's foot, which the user can drag aside. With the
//! pointer on it, a list of the windows springs up above it; a click on one brings it back, growing out of its row.

use super::{BrowserWindow, Tween};
use super::frames::DragItem;
use crate::geom::Point;
use crate::native::{text, title, Ink, Node, Pop, Weight};
use crate::settings::menu_item;
use crate::tabs::tab_label;
use crate::window::{site_host, site_image};
use browser_engine::{LogicalRect, Phase};
use std::time::{Duration, Instant};

/// The squircle's side and corners.
const SQUIRCLE: f64 = 48.;
const RADIUS: f64 = 14.;
/// The list: its width, a row's height, its inset (concentric corners: the list's are the rows' plus it), and its gap
/// above the squircle.
const LIST_W: f64 = 264.;
const ROW_H: f64 = 44.;
const ROW_R: f64 = 12.;
const INSET: f64 = 6.;
const HEADER_H: f64 = 26.;
const GAP: f64 = 8.;
/// Rows shown before the list scrolls.
const ROWS: usize = 8;
/// The squircle's foot above the stage's.
const LIFT: f64 = 14.;
/// About how long the list's spring takes to settle, and the squircle to shrink away.
const POP: Duration = Duration::from_millis(380);
const GONE: Duration = Duration::from_millis(220);

impl BrowserWindow {
    pub(super) fn sync_shelf(&mut self, pop: &mut Pop, bars: &mut Vec<&'static str>, tabs: &[browser_core::Tab]) {
        let shelved = tabs.iter().filter(|tab| self.is_front(&tab.id) && self.chrome.get(&tab.id).is_some_and(|chrome| chrome.minimized)).collect::<Vec<_>>();
        // A row a window is flying back out of stays known until it lands.
        self.shelf_rects.retain(|id, _| self.shelving.contains_key(id) || shelved.iter().any(|tab| tab.id == *id));
        if self.model.detached.is_some() || self.stage_bounds.is_none() {
            return;
        }
        if shelved.is_empty() {
            self.shelf_hovered = false;
            self.shelf_pop = Tween::new(false);
            // The last one back: the squircle shrinks away rather than vanishing.
            if self.engine.has_bar("shelf") {
                let motion = !self.reduce_motion;
                let gone = *self.shelf_gone.get_or_insert_with(|| {
                    if motion {
                        self.engine.pop_bar("shelf", false);
                    }
                    Instant::now()
                });
                if motion && gone.elapsed() < GONE {
                    bars.push("shelf");
                    return;
                }
            }
            self.shelf_gone = None;
            return;
        }
        // First minimized, or minimized again while it shrank away: the squircle springs up.
        let appear = !self.engine.has_bar("shelf") || self.shelf_gone.take().is_some();
        let centre = self.shelf_centre();
        let height = f64::from(self.viewport().height);
        let squircle = LogicalRect { x: centre - SQUIRCLE / 2., y: height - LIFT - SQUIRCLE, width: SQUIRCLE, height: SQUIRCLE };

        // The window's icon, or the newest four in a grid, as a folder shows what it holds.
        let icon = match shelved.as_slice() {
            [only] => site_image(&only.url, 22.),
            _ => {
                let icons = shelved.iter().rev().take(4).map(|tab| site_image(&tab.url, 13.)).collect::<Vec<_>>();
                let rows = icons.chunks(2).map(|pair| Node::Center(Box::new(Node::Row { gap: 2., children: pair.to_vec() }))).collect();
                Node::Column { gap: 2., pad: (0., 0.), children: rows }
            }
        };
        // One window comes straight back; several open the list (as hovering does).
        let open = match shelved.as_slice() {
            [only] => {
                let id = only.id.clone();
                pop.act(move |this| this.focus_window(&id))
            }
            _ => pop.act(|this| {
                this.shelf_hovered = true;
                this.notify();
            }),
        };
        let drag = pop.act(|_| {});
        self.drag_items.push((drag, DragItem::Shelf));
        let tip = match shelved.as_slice() {
            [only] => tab_label(&only.title, &only.url),
            _ => format!("{} minimized windows", shelved.len()),
        };
        let tile = Node::Round { radius: RADIUS - 4., tint: None, child: Box::new(Node::Item { height: SQUIRCLE - 8., click: Some(open), drag: None, children: vec![Node::Center(Box::new(icon))] }) };
        let tile = Node::Column { gap: 0., pad: (4., 4.), children: vec![Node::Drag { id: drag, child: Box::new(Node::Tip { tip, child: Box::new(tile) }) }] };
        self.engine.set_bar("shelf", squircle.clone(), Some(RADIUS), &tile);
        if appear && !self.reduce_motion {
            self.engine.pop_bar("shelf", true);
        }

        // The list, while the pointer is on the squircle or on it, and while it springs shut.
        let opened = self.shelf_hovered && self.shelf_drag.is_none() && shelved.len() > 1;
        let flipped = self.shelf_pop.set(opened, self.anim(POP));
        let shown = self.shelf_pop.open || self.shelf_pop.running();
        let rows_h = shelved.len().min(ROWS) as f64 * ROW_H;
        let list_h = INSET * 2. + HEADER_H + rows_h;
        let (sx, sw) = self.stage_span();
        let list = LogicalRect { x: (centre - LIST_W / 2.).clamp(sx + 8., (sx + sw - LIST_W - 8.).max(sx + 8.)), y: squircle.y - GAP - list_h, width: LIST_W, height: list_h };
        let mut shows = Vec::new();
        if shown {
            let rows = shelved
                .iter()
                .rev()
                .map(|tab| {
                    let id = tab.id.clone();
                    let show = pop.act(move |this| this.focus_window(&id));
                    shows.push((show, tab.id.clone()));
                    let id = tab.id.clone();
                    let close = pop.act(move |this| this.close_window(&id));
                    let id = tab.id.clone();
                    let menu = pop.act(move |this| {
                        let (shown, closed) = (id.clone(), id.clone());
                        let rows = vec![menu_item("Show Window", true, move |this| this.focus_window(&shown)), None, menu_item("Close Window", true, move |this| this.close_window(&closed))];
                        let (x, y) = this.engine.pointer().unwrap_or_default();
                        this.show_menu(rows, crate::geom::point(x as f32, y as f32));
                    });
                    // The site's icon, its title over its host, and a close button on hover.
                    let label = Node::Column {
                        gap: 1.,
                        pad: (0., 0.),
                        children: vec![title(tab_label(&tab.title, &tab.url), 13., Weight::Medium, Ink::Primary), title(site_host(&tab.url), 11., Weight::Regular, Ink::Secondary)],
                    };
                    let row = Node::Item {
                        height: ROW_H,
                        click: Some(show),
                        drag: None,
                        children: vec![site_image(&tab.url, 22.), label, Node::Hover(true, Box::new(Node::Tool { symbol: "xmark", tip: "Close Window", action: close, on: false }))],
                    };
                    Node::Menu { action: menu, child: Box::new(Node::Round { radius: ROW_R, tint: None, child: Box::new(row) }) }
                })
                .collect::<Vec<_>>();
            let rows = Node::Column { gap: 0., pad: (0., 0.), children: rows };
            let rows = if shelved.len() > ROWS { Node::Scroll { max: rows_h, child: Box::new(rows) } } else { rows };
            let all = shelved.iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
            let show_all = pop.act(move |this| {
                for id in &all {
                    this.focus_window(id);
                }
            });
            let show_all = Node::Round { radius: 9., tint: None, child: Box::new(Node::Item { height: 18., click: Some(show_all), drag: None, children: vec![text("Show All", 11., Weight::Medium, Ink::Accent)] }) };
            let header = Node::Height(
                HEADER_H,
                Box::new(Node::Row { gap: 0., children: vec![Node::Width(8., Box::new(Node::Spacer)), text(format!("{} Minimized", shelved.len()), 11., Weight::Semibold, Ink::Secondary), Node::Spacer, show_all] }),
            );
            self.engine.set_bar("shelf-list", list.clone(), Some(ROW_R + INSET), &Node::Column { gap: 0., pad: (INSET, INSET), children: vec![header, rows] });
            bars.push("shelf-list");
            if flipped && !self.reduce_motion {
                self.engine.pop_bar("shelf-list", opened);
            }
        }

        // The pointer on the squircle or the list (and the gap between) keeps the list up.
        let enter = pop.act(|this| {
            this.shelf_hovered = true;
            this.notify();
        });
        let leave = pop.act(|this| {
            this.shelf_hovered = false;
            this.notify();
        });
        let zone = if self.shelf_pop.open {
            let (left, right) = (list.x.min(squircle.x), (list.x + list.width).max(squircle.x + squircle.width));
            LogicalRect { x: left - 4., y: list.y - 4., width: right - left + 8., height: squircle.y + squircle.height - list.y + 8. }
        } else {
            LogicalRect { x: squircle.x - 4., y: squircle.y - 4., width: squircle.width + 8., height: squircle.height + 8. }
        };
        self.engine.set_bar("shelf-zone", zone, None, &Node::Watch { enter, leave, child: Box::new(Node::Spacer) });
        bars.extend(["shelf-zone", "shelf"]);

        // Where each window flies into and out of: its row while the list is up, else the squircle.
        let items = if self.shelf_pop.open { self.engine.bar_items("shelf-list") } else { Vec::new() };
        for tab in &shelved {
            let row = shows.iter().find(|(_, id)| *id == tab.id).and_then(|(show, _)| items.iter().find(|(action, _)| action == show)).map(|(_, rect)| rect.clone());
            self.shelf_rects.insert(tab.id.clone(), row.unwrap_or_else(|| squircle.clone()));
        }
    }

    /// The squircle's centre: where the user left it along the stage's foot, or under the pointer while dragged.
    fn shelf_centre(&self) -> f64 {
        let (sx, sw) = self.stage_span();
        let half = SQUIRCLE / 2. + 8.;
        let centre = match self.shelf_drag {
            Some((centre, _)) => centre,
            None => sx + sw * self.model.lock().settings.shelf_at,
        };
        centre.clamp(sx + half, (sx + sw - half).max(sx + half))
    }

    /// The stage's left edge and width, in window coordinates.
    fn stage_span(&self) -> (f64, f64) {
        self.stage_bounds.map_or((0., f64::from(self.viewport().width)), |stage| (f64::from(stage.origin.x), f64::from(stage.size.width)))
    }

    /// Moves the squircle along the stage's foot with the pointer; let go, it stays there from then on.
    pub(super) fn drag_shelf(&mut self, phase: Phase, at: Point) {
        let x = f64::from(at.x);
        match phase {
            Phase::Begin => {
                let grab = x - self.shelf_centre();
                self.shelf_drag = Some((x - grab, grab));
                self.shelf_hovered = false;
            }
            Phase::Move => {
                if let Some((_, grab)) = self.shelf_drag {
                    self.shelf_drag = Some((x - grab, grab));
                }
            }
            Phase::End => {
                if let Some((_, grab)) = self.shelf_drag {
                    self.shelf_drag = Some((x - grab, grab));
                    let (sx, sw) = self.stage_span();
                    let at = ((self.shelf_centre() - sx) / sw.max(1.)).clamp(0., 1.);
                    self.shelf_drag = None;
                    let _ = self.model.lock().update_settings(|settings| settings.shelf_at = at);
                }
            }
            Phase::Enter => {}
        }
        self.notify();
    }
}
