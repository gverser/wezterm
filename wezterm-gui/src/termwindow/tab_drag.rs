//! Dragging a tab: a top tab off the window tab bar, or a strip tab off the
//! one-row strip of a split.
//!
//! While the button is down nothing moves: the pointer only picks a place,
//! which is shown (an insertion line on a bar or strip, a wash over the part
//! of a split the tab would take), and the move happens once, on release.
//! Connected to a mux server every step would otherwise be a PDU and a
//! resync of the whole tree, and a resync that lands late would pull the
//! layout back to an older state. What a release does is decided by
//! `crate::tab_drop::plan` from plain facts gathered here.
//!
//! A press on a top tab does not switch to it; a release that did not drag
//! does. That way a tab in the background can be dropped beside the one in
//! front. Resting on another top tab for `HOVER_SWITCH` switches to it, so
//! that a tab can be dropped into one that was not in front either.
use crate::pane_strip::{drawn_tabs, drop_gap};
use crate::tab_drop::{
    plan, stack_target, zone_at, zone_rect, Dragged, DropAction, Over, TargetTab, What,
};
use crate::tabbar::TabBarItem;
use crate::termwindow::theme::{lin, palette, px};
use crate::termwindow::{TermWindowNotif, UIItem, UIItemType};
use ::window::{MouseEvent, RectF, WindowOps};
use config::keyassignment::SpawnTabDomain;
use mux::domain::{DomainId, SplitSource};
use mux::pane::PaneId;
use mux::tab::{Tab, TabId};
use mux::Mux;
use std::time::Duration;

/// How far the pointer must travel from the press, in cells, before a press
/// on a tab becomes a drag; less is a click with an unsteady hand.
pub const DRAG_THRESHOLD_CELLS: f32 = 0.5;

/// How long the pointer has to rest on a top tab, mid-drag, to switch to it.
pub const HOVER_SWITCH: Duration = Duration::from_millis(600);

/// Above the panes, the strips, the fancy tab bar (10, its tabs and their
/// text one or two above that), the status bar and the sidebar (up to 12),
/// so that the veil over the source tab dims its text too; below the
/// dialogs and the palette (100).
const DROP_LAYER: i8 = 20;

/// Compared squared so that a distance of exactly the threshold passes
/// whatever `hypot` rounds it to.
fn passes_drag_threshold(dx: f32, dy: f32, cell_width: f32) -> bool {
    let threshold = DRAG_THRESHOLD_CELLS * cell_width;
    dx * dx + dy * dy >= threshold * threshold
}

/// What a press picked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragSource {
    /// A tab of the window tab bar: the whole tab moves.
    TopTab { tab_id: TabId },
    /// A tab of a split's strip: the one pane it shows moves.
    StripTab { tab_id: TabId, pane_id: PaneId },
}

impl DragSource {
    fn pane_id(&self) -> Option<PaneId> {
        match self {
            DragSource::TopTab { .. } => None,
            DragSource::StripTab { pane_id, .. } => Some(*pane_id),
        }
    }
}

/// What shows where a release would put the tab.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Feedback {
    /// An insertion line, `x` being its middle.
    Line { x: f32, top: f32, height: f32 },
    /// A wash over the part of a split the tab would take.
    Area {
        left: f32,
        top: f32,
        width: f32,
        height: f32,
    },
}

/// A place a release would do something at.
#[derive(Debug, Clone, PartialEq)]
pub struct DragTarget {
    pub action: DropAction,
    pub feedback: Feedback,
}

/// A left press on a tab, from the press until the release.
#[derive(Debug, Clone, PartialEq)]
pub struct TabDrag {
    pub source: DragSource,
    /// False until the pointer passes the threshold. Until then the press is
    /// a click.
    pub dragging: bool,
    /// Pixel position of the last move past the threshold. Kept so that a
    /// frame can resolve the drop again when things re-lay out under a
    /// pointer that is not moving.
    pub pointer: Option<(isize, isize)>,
    /// Where a release would put the tab, if it would do anything; resolved
    /// on every move past the threshold, and again by every frame.
    pub target: Option<DragTarget>,
    /// The top tab the pointer is on, timing a switch to it.
    hover: Option<TabId>,
    /// Bumped whenever `hover` changes, so that a timer started for an
    /// earlier hover does nothing.
    hover_cookie: u64,
}

impl TabDrag {
    /// Where a frame should resolve the drop again, if anywhere. Only a drag
    /// past the threshold shows where it would land, and before the first
    /// move there is no pointer to resolve at.
    fn pointer_to_reresolve(&self) -> Option<(isize, isize)> {
        if self.dragging {
            self.pointer
        } else {
            None
        }
    }
}

/// Where the pointer is, and what a release there would do.
#[derive(Debug, Default)]
struct Resolved {
    target: Option<DragTarget>,
    /// The top tab under the pointer, whether or not a release there would
    /// do anything.
    hovered: Option<TabId>,
}

fn is_tmux(domain_id: DomainId) -> bool {
    Mux::get().get_domain(domain_id).map_or(false, |domain| {
        domain.downcast_ref::<mux::tmux::TmuxDomain>().is_some()
    })
}

fn target_tab(tab: &Tab) -> Option<TargetTab> {
    let domain = tab.iter_all_panes().first()?.domain_id();
    Some(TargetTab {
        tab_id: tab.tab_id(),
        header_rows: tab.header_rows(),
        domain,
        tmux: is_tmux(domain),
    })
}

impl crate::TermWindow {
    /// Called for a left press on a tab. `self.dragging` routes the moves
    /// and the release back here.
    pub(super) fn start_tab_drag(&mut self, source: DragSource, item: UIItem, event: MouseEvent) {
        self.tab_drag = Some(TabDrag {
            source,
            dragging: false,
            pointer: None,
            target: None,
            hover: None,
            hover_cookie: 0,
        });
        self.dragging = Some((item, event));
    }

    /// Whether a tab is being dragged past the threshold, which is when Esc
    /// cancels it.
    pub(super) fn tab_drag_in_progress(&self) -> bool {
        self.tab_drag.as_ref().map_or(false, |drag| drag.dragging)
    }

    /// Forgets a tab press: on Esc, or when its release will never arrive
    /// (Windows does not deliver WM_LBUTTONUP when another window takes the
    /// foreground mid-drag). Returns true if there was one, in which case
    /// drag feedback may be on screen.
    pub(super) fn cancel_tab_drag(&mut self) -> bool {
        if matches!(
            self.dragging,
            Some((
                UIItem {
                    item_type: UIItemType::PaneTab { .. }
                        | UIItemType::TabBar(TabBarItem::Tab { .. }),
                    ..
                },
                _
            ))
        ) {
            self.dragging = None;
        }
        self.tab_drag.take().is_some()
    }

    /// Follows the pointer while the button is down. Nothing moves; only the
    /// feedback does, and the window repaints only when it changes.
    pub(super) fn drag_tab(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        let (source, was_dragging) = match &self.tab_drag {
            Some(drag) => (drag.source, drag.dragging),
            // Cancelled; drop the routing too.
            None => return,
        };

        if !was_dragging {
            let dx = (event.coords.x - start_event.coords.x) as f32;
            let dy = (event.coords.y - start_event.coords.y) as f32;
            let cell_width = self.render_metrics.cell_size.width as f32;
            if !passes_drag_threshold(dx, dy, cell_width) {
                self.dragging.replace((item, start_event));
                return;
            }
        }

        let resolved = self.resolve_tab_drop(source, event.coords.x, event.coords.y);
        let mut hover_timer = None;
        if let Some(drag) = self.tab_drag.as_mut() {
            if !drag.dragging || drag.target != resolved.target {
                // The first move past the threshold dims the source.
                context.invalidate();
            }
            drag.dragging = true;
            drag.pointer = Some((event.coords.x, event.coords.y));
            drag.target = resolved.target;
            if drag.hover != resolved.hovered {
                drag.hover = resolved.hovered;
                drag.hover_cookie += 1;
                if drag.hover.is_some() {
                    hover_timer = Some(drag.hover_cookie);
                }
            }
        }
        if let Some(cookie) = hover_timer {
            self.schedule_hover_switch(cookie);
        }
        self.dragging.replace((item, start_event));
    }

    fn schedule_hover_switch(&self, cookie: u64) {
        let window = match self.window.clone() {
            Some(window) => window,
            None => return,
        };
        promise::spawn::spawn(async move {
            smol::Timer::after(HOVER_SWITCH).await;
            window.notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                term_window.hover_switch(cookie);
            })));
        })
        .detach();
    }

    /// The pointer has rested on a top tab for `HOVER_SWITCH`: switch to it,
    /// as a click would, unless the drag has moved on or ended since.
    fn hover_switch(&mut self, cookie: u64) {
        let (source, tab_id) = match &self.tab_drag {
            Some(drag) if drag.dragging && drag.hover_cookie == cookie => match drag.hover {
                Some(tab_id) => (drag.source, tab_id),
                None => return,
            },
            _ => return,
        };
        if source == (DragSource::TopTab { tab_id }) {
            return;
        }
        let idx = {
            let mux = Mux::get();
            let window = match mux.get_window(self.mux_window_id) {
                Some(window) => window,
                None => return,
            };
            match window.idx_by_id(tab_id) {
                Some(idx) if idx != window.get_active_idx() => idx,
                _ => return,
            }
        };
        log::trace!("hovered on tab {} mid-drag: switching to it", tab_id);
        self.activate_tab(idx as isize).ok();
        if let Some(window) = &self.window {
            window.invalidate();
        }
    }

    /// Called by every paint once this frame's hit regions are registered
    /// and before the feedback is drawn: things can re-lay out under a
    /// pointer that is resting (a strip gains an unseen marker, a hover
    /// switches the tab in front), and the release resolves against the new
    /// layout, so the feedback has to as well.
    ///
    /// Does not invalidate: the re-layout already asked for this frame, and
    /// this frame draws the feedback from the fresh target.
    pub(super) fn reresolve_tab_drop(&mut self) {
        let (source, (x, y)) = match &self.tab_drag {
            Some(drag) => match drag.pointer_to_reresolve() {
                Some(pointer) => (drag.source, pointer),
                None => return,
            },
            None => return,
        };
        let resolved = self.resolve_tab_drop(source, x, y);
        if let Some(drag) = self.tab_drag.as_mut() {
            drag.target = resolved.target;
        }
    }

    /// The facts about the dragged tab that the drop table needs, or None if
    /// it is gone.
    fn dragged(&self, source: DragSource) -> Option<Dragged> {
        let mux = Mux::get();
        let (tab_id, pane_id) = match source {
            DragSource::TopTab { tab_id } => (tab_id, None),
            DragSource::StripTab { tab_id, pane_id } => (tab_id, Some(pane_id)),
        };
        let tab = mux.get_tab(tab_id)?;
        let window_id = mux.window_containing_tab(tab_id)?;
        let tab_index = mux.get_window(window_id)?.idx_by_id(tab_id)?;
        let panes = tab.iter_all_panes();
        let domain = panes.first()?.domain_id();
        let what = match pane_id {
            None => What::TopTab,
            Some(pane_id) => {
                if !panes.iter().any(|pane| pane.pane_id() == pane_id) {
                    return None;
                }
                let stack_len = tab
                    .iter_stacks()
                    .iter()
                    .find(|stack| stack.panes.iter().any(|pane| pane.pane_id() == pane_id))
                    .map_or(1, |stack| stack.panes.len());
                What::StripTab { pane_id, stack_len }
            }
        };
        Some(Dragged {
            what,
            tab_id,
            tab_index,
            tab_pane_count: panes.len(),
            // One visible pane per leaf: any more and some stack holds several.
            tab_has_stacks: panes.len() > tab.iter_panes_ignoring_zoom().len(),
            domain,
            tmux: is_tmux(domain),
        })
    }

    /// Where the tab of `source` would land if dropped at pixel (x, y).
    ///
    /// Measured against the hit regions registered by the latest paint: on a
    /// move, the frame the user is looking at and aiming into; when a frame
    /// resolves the drop again, what that frame just laid out.
    fn resolve_tab_drop(&self, source: DragSource, x: isize, y: isize) -> Resolved {
        let dragged = match self.dragged(source) {
            Some(dragged) => dragged,
            None => return Resolved::default(),
        };
        // Searched from the back like resolve_ui_item, so where two items
        // overlap the one painted last wins.
        let hit = self
            .ui_items
            .iter()
            .rev()
            .find(|item| item.hit_test(x, y))
            .map(|item| item.item_type.clone());
        let found = match hit {
            Some(UIItemType::TabBar(TabBarItem::WindowButton(_))) => None,
            Some(UIItemType::TabBar(_)) | Some(UIItemType::CloseTab(_)) => {
                return self.top_bar_drop(&dragged, x);
            }
            Some(UIItemType::PaneTab { .. })
            | Some(UIItemType::PaneTabClose { .. })
            | Some(UIItemType::PaneTabBar { .. }) => self.strip_over(source.pane_id(), x, y),
            // Not on anything drawn over the panes: maybe on a split.
            None => self.split_over(source.pane_id(), x, y),
            // A split divider, a scrollbar, the sidebar, a dialog...
            Some(_) => None,
        };
        match found {
            Some((over, feedback)) => {
                let action = plan(&dragged, &over);
                Resolved {
                    target: (!action.is_nothing()).then(|| DragTarget { action, feedback }),
                    hovered: None,
                }
            }
            None => Resolved::default(),
        }
    }

    /// A drop on the window tab bar of this window.
    fn top_bar_drop(&self, dragged: &Dragged, x: isize) -> Resolved {
        let tab_ids: Vec<TabId> = match Mux::get().get_window(self.mux_window_id) {
            Some(window) => window.iter().map(|tab| tab.tab_id()).collect(),
            None => return Resolved::default(),
        };
        // (index, left, width) of every tab drawn on the bar, and where.
        let mut drawn: Vec<(usize, f32, f32)> = vec![];
        let mut bar_top_height = None;
        let mut hovered = None;
        for item in &self.ui_items {
            if let UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. }) = item.item_type {
                drawn.push((tab_idx, item.x as f32, item.width as f32));
                bar_top_height.get_or_insert((item.y as f32, item.height as f32));
                if item.hit_test(x, item.y as isize) {
                    hovered = tab_ids.get(tab_idx).copied();
                }
            }
        }
        // A frame drawn before tabs came or went shows indices that are not
        // this window's any more.
        drawn.retain(|(tab_idx, _, _)| *tab_idx < tab_ids.len());
        let (top, height) = match bar_top_height {
            Some(top_height) if !drawn.is_empty() => top_height,
            _ => return Resolved::default(),
        };
        drawn.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (gap, line_x) = drop_gap(&drawn, drawn[0].1, x as f32);
        let action = plan(dragged, &Over::TopBar { gap });
        Resolved {
            target: (!action.is_nothing()).then(|| DragTarget {
                action,
                feedback: Feedback::Line {
                    x: line_x,
                    top,
                    height,
                },
            }),
            hovered,
        }
    }

    /// A drop on the strip of a split of the tab in front.
    fn strip_over(
        &self,
        dragged_pane: Option<PaneId>,
        x: isize,
        y: isize,
    ) -> Option<(Over, Feedback)> {
        let tab = self.tab_with_pane_strips()?;
        let tab_id = tab.tab_id();
        let bar = self.ui_items.iter().rev().find(|item| {
            matches!(item.item_type, UIItemType::PaneTabBar { tab_id: t, .. } if t == tab_id)
                && item.hit_test(x, y)
        })?;
        let leaf = match bar.item_type {
            UIItemType::PaneTabBar { leaf, .. } => leaf,
            _ => return None,
        };

        let items: Vec<(PaneId, f32, f32)> = self
            .ui_items
            .iter()
            .filter_map(|item| match item.item_type {
                UIItemType::PaneTab { tab_id: t, pane_id }
                    if t == tab_id
                        && item.x >= bar.x
                        && item.x < bar.x + bar.width
                        && item.y >= bar.y
                        && item.y < bar.y + bar.height =>
                {
                    Some((pane_id, item.x as f32, item.width as f32))
                }
                _ => None,
            })
            .collect();

        // While zoomed only the zoomed stack is returned, so the leaf index
        // is matched rather than used as a position in the list.
        let stack: Vec<PaneId> = tab
            .iter_stacks()
            .into_iter()
            .find(|stack| stack.index == leaf)?
            .panes
            .iter()
            .map(|pane| pane.pane_id())
            .collect();
        let target_pane_id = stack_target(&stack, dragged_pane)?;

        let (gap, line_x) = drop_gap(&drawn_tabs(&items, &stack)?, bar.x as f32, x as f32);
        Some((
            Over::Strip {
                tab: target_tab(&tab)?,
                target_pane_id,
                gap,
                from: dragged_pane.and_then(|pane| stack.iter().position(|&id| id == pane)),
            },
            Feedback::Line {
                x: line_x,
                top: bar.y as f32,
                height: bar.height as f32,
            },
        ))
    }

    /// A drop on a split of the tab in front, outside its strip.
    fn split_over(
        &self,
        dragged_pane: Option<PaneId>,
        x: isize,
        y: isize,
    ) -> Option<(Over, Feedback)> {
        let tab = Mux::get().get_active_tab_for_window(self.mux_window_id)?;
        // A tab overlay (copy mode, a launcher...) covers the splits.
        if self.tab_state(tab.tab_id()).overlay.is_some() {
            return None;
        }
        let (origin_x, origin_y) = self.content_origin_pixels().ok()?;
        let cell_width = self.render_metrics.cell_size.width as f32;
        let cell_height = self.render_metrics.cell_size.height as f32;
        let (x, y) = (x as f32, y as f32);
        for stack in tab.iter_stacks() {
            // The slot, strip included.
            let left = origin_x + stack.left as f32 * cell_width;
            let top = origin_y + stack.top as f32 * cell_height;
            let width = stack.width as f32 * cell_width;
            let height = stack.height as f32 * cell_height;
            if x < left || x >= left + width || y < top || y >= top + height {
                continue;
            }
            let ids: Vec<PaneId> = stack.panes.iter().map(|pane| pane.pane_id()).collect();
            let zone = zone_at(left, top, width, height, x, y);
            let (left, top, width, height) = zone_rect(left, top, width, height, zone);
            return Some((
                Over::Split {
                    tab: target_tab(&tab)?,
                    target_pane_id: stack_target(&ids, dragged_pane)?,
                    stack_len: ids.len(),
                    holds_dragged: dragged_pane.map_or(false, |pane| ids.contains(&pane)),
                    zone,
                },
                Feedback::Area {
                    left,
                    top,
                    width,
                    height,
                },
            ));
        }
        None
    }

    /// The button came up on a press that began on a tab.
    pub(super) fn finish_tab_drag(&mut self, event: &MouseEvent, context: &dyn WindowOps) {
        // Takes the feedback off, whatever happens below.
        context.invalidate();

        let drag = match self.tab_drag.take() {
            Some(drag) => drag,
            None => return,
        };
        if !drag.dragging {
            // A click. A strip tab switched on the press already; a top tab
            // switches now.
            if let DragSource::TopTab { tab_id } = drag.source {
                let idx = Mux::get()
                    .get_window(self.mux_window_id)
                    .and_then(|window| window.idx_by_id(tab_id));
                if let Some(idx) = idx {
                    self.activate_tab(idx as isize).ok();
                }
            }
            return;
        }
        // From the release itself rather than the last move, which may be
        // a while and a fair distance back. Released outside the window
        // (SetCapture still delivers it), this finds nothing.
        let resolved = self.resolve_tab_drop(drag.source, event.coords.x, event.coords.y);
        if let Some(target) = resolved.target {
            self.perform_tab_drop(target.action);
        }
    }

    fn perform_tab_drop(&mut self, action: DropAction) {
        log::debug!("tab drop: {:?}", action);
        let mux = Mux::get();
        match action {
            DropAction::Nothing => {}
            DropAction::Reorder { tab_id, to } => {
                let from = mux
                    .get_window(self.mux_window_id)
                    .and_then(|window| window.idx_by_id(tab_id));
                if let Some(from) = from {
                    // move_tab moves the tab in front, as MoveTab does.
                    self.activate_tab(from as isize).ok();
                    if let Err(err) = self.move_tab(to) {
                        log::error!("moving tab {} to {}: {:#}", tab_id, to, err);
                    }
                }
            }
            DropAction::MoveTab { tab_id, dest } => {
                let focus = mux
                    .get_tab(tab_id)
                    .and_then(|tab| tab.get_active_pane())
                    .map(|pane| pane.pane_id());
                self.spawn_tab_drop(
                    format!("moving tab {} to {:?}", tab_id, dest),
                    focus,
                    async move { Mux::get().move_tab(tab_id, dest).await.map(|_| ()) },
                );
            }
            DropAction::PaneToStack {
                pane_id,
                target_pane_id,
                index,
            } => {
                self.spawn_tab_drop(
                    format!(
                        "moving pane {} to index {} of the stack of pane {}",
                        pane_id, index, target_pane_id
                    ),
                    Some(pane_id),
                    async move {
                        Mux::get()
                            .move_pane_to_stack(pane_id, target_pane_id, index)
                            .await
                    },
                );
            }
            DropAction::PaneBeside {
                pane_id,
                target_pane_id,
                request,
            } => {
                self.spawn_tab_drop(
                    format!("moving pane {} beside pane {}", pane_id, target_pane_id),
                    Some(pane_id),
                    async move {
                        Mux::get()
                            .split_pane(
                                target_pane_id,
                                request,
                                SplitSource::MovePane(pane_id),
                                SpawnTabDomain::CurrentPaneDomain,
                            )
                            .await
                            .map(|_| ())
                    },
                );
            }
            DropAction::PaneToNewTab { pane_id, index } => {
                let window_id = self.mux_window_id;
                self.spawn_tab_drop(
                    format!("moving pane {} to a new tab at {}", pane_id, index),
                    Some(pane_id),
                    async move {
                        Mux::get()
                            .move_pane_to_new_tab(pane_id, Some(window_id), None, Some(index))
                            .await
                            .map(|_| ())
                    },
                );
            }
        }
    }

    /// Runs a move, then shows `focus` (the moved pane, or the active pane
    /// of the moved tab) and repaints: connected to a mux server, the local
    /// copy only takes the new layout in the resync at the end of the move,
    /// and a resync does not repaint.
    fn spawn_tab_drop(
        &self,
        what: String,
        focus: Option<PaneId>,
        moving: impl std::future::Future<Output = anyhow::Result<()>> + 'static,
    ) {
        let window = self.window.clone();
        promise::spawn::spawn(async move {
            match moving.await {
                Ok(()) => {
                    if let Some(pane_id) = focus {
                        if let Err(err) = Mux::get().focus_pane_and_containing_tab(pane_id) {
                            log::error!("{}: showing pane {}: {:#}", what, pane_id, err);
                        }
                    }
                }
                Err(err) => log::error!("{}: {:#}", what, err),
            }
            if let Some(window) = window {
                window.invalidate();
            }
        })
        .detach();
    }

    /// Draws the drag feedback over everything but the dialogs: the source
    /// dimmed, and an insertion line or a wash where a release would put it.
    pub(super) fn paint_tab_drag_feedback(&mut self) -> anyhow::Result<()> {
        self.reresolve_tab_drop();
        let drag = match &self.tab_drag {
            Some(drag) if drag.dragging => drag.clone(),
            _ => return Ok(()),
        };
        let accent = lin(palette::ACCENT);
        // Fades the source toward the background it sits on.
        let veil = self.palette().background.to_linear().mul_alpha(0.55);
        let gl_state = self.render_state.as_ref().unwrap();

        let source_rect = self.drag_source_rect(drag.source);
        let target = drag.target.as_ref().map(|target| target.feedback);
        {
            let layer = gl_state.layer_for_zindex(DROP_LAYER)?;
            let mut layers = layer.quad_allocator();
            if let Some(rect) = source_rect {
                self.filled_rectangle(&mut layers, 0, rect, veil)?;
            }
            if let Some(Feedback::Line { x, top, height }) = target {
                let thickness = self.render_metrics.underline_height.max(2) as f32;
                self.filled_rectangle(
                    &mut layers,
                    2,
                    euclid::rect(x - thickness / 2., top, thickness, height),
                    accent,
                )?;
            }
        }
        if let Some(Feedback::Area {
            left,
            top,
            width,
            height,
        }) = target
        {
            let dpi = self.dimensions.dpi as f32;
            let inset = px(dpi, 2.);
            let block = self.theme_block(
                euclid::rect(
                    left + inset,
                    top + inset,
                    (width - 2. * inset).max(0.),
                    (height - 2. * inset).max(0.),
                ),
                px(dpi, 6.),
                accent.mul_alpha(0.25),
                DROP_LAYER,
            )?;
            self.render_element(&block, gl_state, None)?;
        }
        Ok(())
    }

    /// Where the dragged tab is drawn in this frame, if it is.
    fn drag_source_rect(&self, source: DragSource) -> Option<RectF> {
        let rect = |item: &UIItem| {
            euclid::rect(
                item.x as f32,
                item.y as f32,
                item.width as f32,
                item.height as f32,
            )
        };
        match source {
            DragSource::TopTab { tab_id } => {
                let idx = Mux::get()
                    .get_window(self.mux_window_id)?
                    .idx_by_id(tab_id)?;
                self.ui_items.iter().find_map(|item| match item.item_type {
                    UIItemType::TabBar(TabBarItem::Tab { tab_idx, .. }) if tab_idx == idx => {
                        Some(rect(item))
                    }
                    _ => None,
                })
            }
            DragSource::StripTab { pane_id, .. } => {
                self.ui_items.iter().find_map(|item| match item.item_type {
                    UIItemType::PaneTab { pane_id: p, .. } if p == pane_id => Some(rect(item)),
                    _ => None,
                })
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn drag_threshold_is_half_a_cell() {
        assert!(!passes_drag_threshold(4.9, 0.0, 10.0));
        assert!(passes_drag_threshold(5.0, 0.0, 10.0));
        // Measured along the diagonal: (3, 4) is 5 pixels away.
        assert!(passes_drag_threshold(3.0, 4.0, 10.0));
    }

    #[test]
    fn only_a_drag_with_a_pointer_is_resolved_again_by_a_frame() {
        let drag = |dragging, pointer| TabDrag {
            source: DragSource::StripTab {
                tab_id: 1,
                pane_id: 2,
            },
            dragging,
            pointer,
            target: None,
            hover: None,
            hover_cookie: 0,
        };
        assert_eq!(
            drag(true, Some((260, 40))).pointer_to_reresolve(),
            Some((260, 40))
        );
        // A press that has not passed the threshold shows nothing.
        assert_eq!(drag(false, Some((260, 40))).pointer_to_reresolve(), None);
        assert_eq!(drag(false, None).pointer_to_reresolve(), None);
        assert_eq!(drag(true, None).pointer_to_reresolve(), None);
    }
}
