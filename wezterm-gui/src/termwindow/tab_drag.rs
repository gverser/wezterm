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
//!
//! On Windows a tab can also leave its window. The window a drag starts in
//! keeps getting the mouse while the button is down, wherever the pointer
//! goes, and asks the system which window is under it. Over another window
//! of this GUI, that window works out and shows where a release would land
//! (`host_tab_drag`), as it knows what it has drawn where; outside every
//! window, a release opens a new one there. A see-through copy of the tab
//! follows the pointer all along (`tab_drag_os::TabGhost`). Whatever the
//! release does is done by the window the drag started in (`drop_tab`),
//! which asks first if it would close that window while a file transfer
//! runs in it.
use crate::frontend::front_end;
use crate::pane_strip::{drawn_tabs, drop_gap};
use crate::tab_drag_os::{self, NativeWindow, TabGhost};
use crate::tab_drop::{
    clamp_client_origin, empties_source_window, plan, stack_target, zone_at, zone_rect, Dragged,
    DropAction, Edges, Over, TargetTab, What,
};
use crate::tabbar::TabBarItem;
use crate::termwindow::theme::{lin, palette, px};
use crate::termwindow::{TermWindowNotif, UIItem, UIItemType};
use ::window::{MouseEvent, RectF, ScreenPoint, WindowOps, WindowState};
use config::keyassignment::SpawnTabDomain;
use mux::domain::{DomainId, SplitSource};
use mux::pane::PaneId;
use mux::tab::{Tab, TabId};
use mux::window::WindowId as MuxWindowId;
use mux::Mux;
use std::cell::RefCell;
use std::time::{Duration, Instant};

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
    /// Nothing in this window: a release opens a new one, and the ghost
    /// under the pointer is all there is to show for it.
    NewWindow,
}

/// A place a release would do something at.
#[derive(Debug, Clone, PartialEq)]
pub struct DragTarget {
    pub action: DropAction,
    pub feedback: Feedback,
}

/// The parts of a drag outside the window it started in.
#[derive(Debug, Default)]
struct Abroad {
    /// The see-through copy of the tab that follows the pointer.
    ghost: Option<TabGhost>,
    /// Whether making the ghost was tried, so that a failure is not
    /// retried, and logged, on every move.
    ghost_tried: bool,
    /// Another window the pointer is over, which shows where a release
    /// there would put the tab.
    host: Option<::window::Window>,
}

impl Abroad {
    /// Makes `host` the window that shows the drop, telling the one that
    /// did to stop.
    fn set_host(&mut self, host: Option<::window::Window>) {
        if self.host != host {
            if let Some(old) = self.host.take() {
                stop_hosting(&old);
            }
            self.host = host;
        }
    }
}

impl Drop for Abroad {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            stop_hosting(&host);
        }
    }
}

fn stop_hosting(window: &::window::Window) {
    window.notify(TermWindowNotif::Apply(Box::new(|term_window| {
        term_window.end_hosted_tab_drag();
    })));
}

/// The window a release landed in, when that is not the one the drag
/// started in: brought to the front and repainted once the move is done.
#[derive(Debug, Clone)]
struct Landing {
    window: ::window::Window,
    native: Option<NativeWindow>,
}

/// A left press on a tab, from the press until the release.
#[derive(Debug)]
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
    /// Where the press was, from the top left of the tab pressed, and the
    /// size of that tab: the ghost is held that way under the pointer, and
    /// a window opened by a release is placed so.
    grab: (isize, isize),
    size: (isize, isize),
    /// Set in a window the drag is passing over but did not start in. That
    /// window only shows where a release over it would put the tab; the one
    /// the drag started in does everything else.
    hosted: bool,
    abroad: Abroad,
}

impl TabDrag {
    fn new(source: DragSource, grab: (isize, isize), size: (isize, isize), hosted: bool) -> Self {
        Self {
            source,
            dragging: false,
            pointer: None,
            target: None,
            hover: None,
            hover_cookie: 0,
            grab,
            size,
            hosted,
            abroad: Abroad::default(),
        }
    }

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

/// What is under the pointer, for a drag that started in this window.
enum Under {
    This,
    /// Another window of this GUI, which shows the drop itself.
    Other(::window::Window),
    /// No window of this GUI: the desktop, or another program.
    Outside,
    /// Outside this window, where the system cannot say what is (anything
    /// but Windows): nothing happens there.
    Unknown,
}

/// Where a window opened by dropping a tab outside every window goes.
#[derive(Debug, Clone, Copy)]
pub struct NewWindowPlacement {
    /// What the new window shows first: the pane dropped out, or the
    /// active pane of the tab dropped out. Tells its window from others.
    pane_id: PaneId,
    /// Where its client area's top left goes for the tab to be under the
    /// pointer, before keeping it on the screen.
    client_origin: (i32, i32),
    /// The work area of the monitor the drop was on.
    work_area: Option<Edges>,
    /// Open at the configured size rather than that of the tab: it comes
    /// from a maximized or full screen window.
    pub initial_size: bool,
    made: Instant,
}

/// How long a placement waits for its window. Making the window is a few
/// steps away from the drop, but not this many.
const PLACEMENT_EXPIRES: Duration = Duration::from_secs(10);

thread_local! {
    static NEW_WINDOW_PLACEMENT: RefCell<Option<NewWindowPlacement>> = RefCell::new(None);
}

impl NewWindowPlacement {
    /// Where the client area of `window`, of client size `size`, goes:
    /// as asked, but whole on the work area.
    pub fn client_origin(&self, window: &::window::Window, size: (i32, i32)) -> (i32, i32) {
        let frame = tab_drag_os::native_window(window).and_then(tab_drag_os::frame_of);
        match (frame, self.work_area) {
            (Some(frame), Some(work_area)) => {
                clamp_client_origin(self.client_origin, frame, size, work_area)
            }
            _ => self.client_origin,
        }
    }
}

/// For `TermWindow::new_window`: the placement asked for by a drop, if the
/// window being made for `mux_window_id` is the one that drop opened.
pub fn take_new_window_placement(mux_window_id: MuxWindowId) -> Option<NewWindowPlacement> {
    let pane_id = Mux::get()
        .get_active_tab_for_window(mux_window_id)?
        .get_active_pane()?
        .pane_id();
    NEW_WINDOW_PLACEMENT.with(|slot| {
        let mut slot = slot.borrow_mut();
        match *slot {
            Some(placement) if placement.made.elapsed() > PLACEMENT_EXPIRES => {
                slot.take();
                None
            }
            Some(placement) if placement.pane_id == pane_id => slot.take(),
            _ => None,
        }
    })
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
        let grab = (
            event.coords.x - item.x as isize,
            event.coords.y - item.y as isize,
        );
        let size = (item.width as isize, item.height as isize);
        self.tab_drag = Some(TabDrag::new(source, grab, size, false));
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

        let pointer = (event.coords.x, event.coords.y);
        let (resolved, pointer, host) = match self.under(&event) {
            Under::This => (
                self.resolve_tab_drop(source, pointer.0, pointer.1),
                Some(pointer),
                None,
            ),
            Under::Other(host) => {
                let screen = event.screen_coords;
                host.notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    term_window.host_tab_drag(source, screen);
                })));
                (Resolved::default(), None, Some(host))
            }
            Under::Outside => (self.resolve_outside_drop(source), None, None),
            Under::Unknown => (Resolved::default(), None, None),
        };
        if let Some(drag) = self.tab_drag.as_mut() {
            drag.abroad.set_host(host);
        }
        if self.update_tab_drag(resolved, pointer) {
            context.invalidate();
        }
        self.move_tab_ghost(event.screen_coords);
        self.dragging.replace((item, start_event));
    }

    /// Takes in where a move has put the pointer, and what a release there
    /// would do; `pointer` is None when it is not over this window. Returns
    /// true if what this window shows has changed.
    fn update_tab_drag(&mut self, resolved: Resolved, pointer: Option<(isize, isize)>) -> bool {
        let mut hover_timer = None;
        let mut changed = false;
        if let Some(drag) = self.tab_drag.as_mut() {
            // The first move past the threshold dims the source.
            changed = !drag.dragging || drag.target != resolved.target;
            drag.dragging = true;
            drag.pointer = pointer;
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
        changed
    }

    /// What is at the pointer of a mouse event of this window.
    fn under(&self, event: &MouseEvent) -> Under {
        let own = self.window.as_ref().and_then(tab_drag_os::native_window);
        let found =
            tab_drag_os::window_at(event.screen_coords.x as i32, event.screen_coords.y as i32);
        match (own, found) {
            (Some(own), Some(found)) => {
                if found == own {
                    return Under::This;
                }
                front_end()
                    .gui_windows()
                    .into_iter()
                    .map(|gui| gui.window)
                    .find(|window| {
                        Some(window) != self.window.as_ref()
                            && tab_drag_os::native_window(window) == Some(found)
                    })
                    .map_or(Under::Outside, Under::Other)
            }
            // The system cannot say: only this window is known about.
            _ => {
                let (x, y) = (event.coords.x, event.coords.y);
                let inside = x >= 0
                    && y >= 0
                    && (x as usize) < self.dimensions.pixel_width
                    && (y as usize) < self.dimensions.pixel_height;
                if inside {
                    Under::This
                } else {
                    Under::Unknown
                }
            }
        }
    }

    /// The see-through copy of the tab, made on the first move past the
    /// threshold and moved to the pointer on every one.
    fn move_tab_ghost(&mut self, screen: ScreenPoint) {
        let (source, grab, size, make) = match &self.tab_drag {
            Some(drag) if drag.dragging && !drag.hosted => {
                (drag.source, drag.grab, drag.size, !drag.abroad.ghost_tried)
            }
            _ => return,
        };
        if make {
            let title = self.drag_title(source);
            let dpi = self.dimensions.dpi as f32;
            // The title font of the tab bar, in pixels.
            let points = self.config.window_frame.font_size.unwrap_or(9.) as f32;
            let font_px = (points * dpi / 72.).round() as i32;
            let ghost = TabGhost::new(&title, size.0 as i32, size.1 as i32, font_px, dpi / 96.);
            if let Some(drag) = self.tab_drag.as_mut() {
                drag.abroad.ghost = ghost;
                drag.abroad.ghost_tried = true;
            }
        }
        if let Some(ghost) = self
            .tab_drag
            .as_ref()
            .and_then(|drag| drag.abroad.ghost.as_ref())
        {
            ghost.move_to((screen.x - grab.0) as i32, (screen.y - grab.1) as i32);
        }
    }

    /// The title the dragged tab shows: as on the tab bar for a top tab,
    /// as on the strip for a strip tab.
    fn drag_title(&self, source: DragSource) -> String {
        let mux = Mux::get();
        match source {
            DragSource::TopTab { tab_id } => {
                let on_bar = mux
                    .get_window(self.mux_window_id)
                    .and_then(|window| window.idx_by_id(tab_id))
                    .and_then(|idx| {
                        self.tab_bar
                            .items()
                            .iter()
                            .find_map(|entry| match entry.item {
                                TabBarItem::Tab { tab_idx, .. } if tab_idx == idx => {
                                    Some(entry.title.as_str().trim().to_string())
                                }
                                _ => None,
                            })
                    })
                    .filter(|title| !title.is_empty());
                on_bar
                    .or_else(|| {
                        mux.get_tab(tab_id)
                            .and_then(|tab| tab.get_active_pane())
                            .map(|pane| pane.get_title())
                    })
                    .unwrap_or_default()
            }
            DragSource::StripTab { pane_id, .. } => mux
                .get_pane(pane_id)
                .map(|pane| pane.get_title())
                .unwrap_or_default(),
        }
    }

    /// Over this window, `screen` being the pointer, a tab dragged from
    /// another window: show where a release would put it.
    pub(super) fn host_tab_drag(&mut self, source: DragSource, screen: ScreenPoint) {
        if self.tab_drag.as_ref().map_or(false, |drag| !drag.hosted) {
            // A drag of this window's own; there is only one pointer, so
            // this is a message from a drag that has ended.
            return;
        }
        let pointer = match self.screen_to_client(screen) {
            Some(pointer) => pointer,
            None => return,
        };
        if self.tab_drag.is_none() {
            self.tab_drag = Some(TabDrag::new(source, (0, 0), (0, 0), true));
        }
        let resolved = self.resolve_tab_drop(source, pointer.0, pointer.1);
        if self.update_tab_drag(resolved, Some(pointer)) {
            if let Some(window) = &self.window {
                window.invalidate();
            }
        }
    }

    /// The pointer has left this window, or the drag it was showing ended.
    pub(super) fn end_hosted_tab_drag(&mut self) {
        if self.tab_drag.as_ref().map_or(false, |drag| drag.hosted) {
            self.tab_drag = None;
            if let Some(window) = &self.window {
                window.invalidate();
            }
        }
    }

    /// The button came up over this window, at `screen`, on a tab dragged
    /// from `source_window`: work out what that does here, and have that
    /// window do it, as it may need to ask first.
    fn release_hosted_tab_drag(
        &mut self,
        source: DragSource,
        screen: ScreenPoint,
        source_window: ::window::Window,
    ) {
        self.end_hosted_tab_drag();
        let (x, y) = match self.screen_to_client(screen) {
            Some(pointer) => pointer,
            None => return,
        };
        let target = match self.resolve_tab_drop(source, x, y).target {
            Some(target) => target,
            None => return,
        };
        let landing = match &self.window {
            Some(window) => Landing {
                window: window.clone(),
                native: tab_drag_os::native_window(window),
            },
            None => return,
        };
        source_window.notify(TermWindowNotif::Apply(Box::new(move |term_window| {
            term_window.drop_tab(source, target.action, true, Some(landing), None);
        })));
    }

    fn screen_to_client(&self, screen: ScreenPoint) -> Option<(isize, isize)> {
        let native = self.window.as_ref().and_then(tab_drag_os::native_window)?;
        tab_drag_os::screen_to_client(native, screen.x as i32, screen.y as i32)
    }

    /// A release outside every window of this GUI.
    fn resolve_outside_drop(&self, source: DragSource) -> Resolved {
        let dragged = match self.dragged(source) {
            Some(dragged) => dragged,
            None => return Resolved::default(),
        };
        // The session of the window it comes from.
        let workspace = match Mux::get().get_window(dragged.window_id) {
            Some(window) => window.get_workspace().to_string(),
            None => return Resolved::default(),
        };
        let action = plan(&dragged, &Over::Outside { workspace });
        Resolved {
            target: (!action.is_nothing()).then(|| DragTarget {
                action,
                feedback: Feedback::NewWindow,
            }),
            hovered: None,
        }
    }

    /// Where the window a release at `screen` opens goes: the tab the
    /// pointer holds, which will be the first on that window's bar, under
    /// the pointer as it is held now.
    fn new_window_placement(
        &self,
        drag: &TabDrag,
        screen: ScreenPoint,
    ) -> Option<NewWindowPlacement> {
        let pane_id = match drag.source {
            DragSource::TopTab { tab_id } => {
                Mux::get().get_tab(tab_id)?.get_active_pane()?.pane_id()
            }
            DragSource::StripTab { pane_id, .. } => pane_id,
        };
        // Where the first tab of the bar is in this window, and so,
        // roughly, in the new one.
        let (first_x, first_y) = self
            .ui_items
            .iter()
            .find(|item| {
                matches!(
                    item.item_type,
                    UIItemType::TabBar(TabBarItem::Tab { tab_idx: 0, .. })
                )
            })
            .map_or((0, 0), |item| (item.x as isize, item.y as isize));
        let (x, y) = (screen.x - drag.grab.0, screen.y - drag.grab.1);
        Some(NewWindowPlacement {
            pane_id,
            client_origin: ((x - first_x) as i32, (y - first_y) as i32),
            work_area: tab_drag_os::work_area_at(screen.x as i32, screen.y as i32),
            initial_size: self
                .window_state
                .intersects(WindowState::MAXIMIZED | WindowState::FULL_SCREEN),
            made: Instant::now(),
        })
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
        let (tab_index, window_tab_count) = {
            let window = mux.get_window(window_id)?;
            (window.idx_by_id(tab_id)?, window.len())
        };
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
            window_id,
            window_tab_count,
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
            | Some(UIItemType::PaneTabSpread { .. })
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
        let action = plan(
            dragged,
            &Over::TopBar {
                window_id: self.mux_window_id,
                gap,
            },
        );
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
        // a while and a fair distance back. Released outside the window,
        // SetCapture still delivers it here.
        let source = drag.source;
        match self.under(event) {
            Under::This => {
                let resolved = self.resolve_tab_drop(source, event.coords.x, event.coords.y);
                if let Some(target) = resolved.target {
                    self.drop_tab(source, target.action, false, None, None);
                }
            }
            Under::Other(host) => {
                let screen = event.screen_coords;
                if let Some(source_window) = self.window.clone() {
                    host.notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                        term_window.release_hosted_tab_drag(source, screen, source_window);
                    })));
                }
            }
            Under::Outside => {
                if let Some(target) = self.resolve_outside_drop(source).target {
                    let placement = self.new_window_placement(&drag, event.screen_coords);
                    self.drop_tab(source, target.action, true, None, placement);
                }
            }
            Under::Unknown => {}
        }
        // `drag` goes here, and with it the ghost; a window still showing
        // the drop is told to stop.
    }

    /// Does what a release decided, unless it would take the last tab out
    /// of this window, closing it, while a file transfer runs here: then it
    /// asks first, as closing the window does. `elsewhere` is true for a
    /// drop outside this window, `landing` is the window it landed in if
    /// another, and `placement` where a new window it opens goes.
    fn drop_tab(
        &mut self,
        source: DragSource,
        action: DropAction,
        elsewhere: bool,
        landing: Option<Landing>,
        placement: Option<NewWindowPlacement>,
    ) {
        let empties = self
            .dragged(source)
            .map_or(false, |dragged| empties_source_window(&dragged, elsewhere));
        if empties {
            if let Some(busy) = self.files.transfers.interrupted_by_closing() {
                // One row per line: a form does not wrap.
                let message =
                    format!("{busy}。\n这是窗口的最后一个标签，移走会关闭窗口、中断传输。");
                let form = crate::termwindow::form::FormModal::new(
                    crate::sessions::forms::confirm_form("移动标签", &message, "移动"),
                )
                .on_submit(move |_, term_window| {
                    term_window.perform_tab_drop(action.clone(), landing.clone(), placement);
                });
                self.open_form(form);
                return;
            }
        }
        self.perform_tab_drop(action, landing, placement);
    }

    fn perform_tab_drop(
        &mut self,
        action: DropAction,
        landing: Option<Landing>,
        placement: Option<NewWindowPlacement>,
    ) {
        log::debug!("tab drop: {:?}", action);
        if placement.is_some() {
            NEW_WINDOW_PLACEMENT.with(|slot| *slot.borrow_mut() = placement);
        }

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
                    landing,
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
                    landing,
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
                    landing,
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
            DropAction::PaneToNewTab {
                pane_id,
                window_id,
                workspace,
                index,
            } => {
                self.spawn_tab_drop(
                    format!("moving pane {} to a new tab at {}", pane_id, index),
                    Some(pane_id),
                    landing,
                    async move {
                        Mux::get()
                            .move_pane_to_new_tab(pane_id, window_id, workspace, Some(index))
                            .await
                            .map(|_| ())
                    },
                );
            }
        }
    }

    /// Runs a move, then shows `focus` (the moved pane, or the active pane
    /// of the moved tab), brings the window it landed in to the front, and
    /// repaints: connected to a mux server, the local copy only takes the
    /// new layout in the resync at the end of the move, and a resync does
    /// not repaint.
    fn spawn_tab_drop(
        &self,
        what: String,
        focus: Option<PaneId>,
        landing: Option<Landing>,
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
                    if let Some(native) = landing.as_ref().and_then(|landing| landing.native) {
                        log::debug!("{}: bringing {:?} to the front", what, native);
                        tab_drag_os::bring_to_front(native);
                    }
                }
                Err(err) => log::error!("{}: {:#}", what, err),
            }
            if let Some(window) = window {
                window.invalidate();
            }
            if let Some(landing) = landing {
                landing.window.invalidate();
            }
        })
        .detach();
    }

    /// Draws the drag feedback over everything but the dialogs: the source
    /// dimmed, and an insertion line or a wash where a release would put it.
    pub(super) fn paint_tab_drag_feedback(&mut self) -> anyhow::Result<()> {
        self.reresolve_tab_drop();
        let (source, target) = match &self.tab_drag {
            Some(drag) if drag.dragging => (
                drag.source,
                drag.target.as_ref().map(|target| target.feedback),
            ),
            _ => return Ok(()),
        };
        let accent = lin(palette::ACCENT);
        // Fades the source toward the background it sits on.
        let veil = self.palette().background.to_linear().mul_alpha(0.55);
        let gl_state = self.render_state.as_ref().unwrap();

        let source_rect = self.drag_source_rect(source);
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
        let drag = |dragging, pointer| {
            let source = DragSource::StripTab {
                tab_id: 1,
                pane_id: 2,
            };
            let mut drag = TabDrag::new(source, (0, 0), (0, 0), false);
            drag.dragging = dragging;
            drag.pointer = pointer;
            drag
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
