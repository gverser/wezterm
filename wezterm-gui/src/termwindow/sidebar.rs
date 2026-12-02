//! Runtime state and event handling for the session sidebar.
//!
//! The sidebar is ordinary window chrome rather than a `Modal`: a modal would
//! take the keyboard for as long as it was open, and the point of the sidebar
//! is that you can use the terminal while it is showing.
//!
//! Drawing lives in `termwindow::render::sidebar`; the tree itself lives in
//! `crate::sessions`.

use crate::sessions::ssh::{ssh_domain_name, with_ssh_hosts};
use crate::sessions::store::with_store;
use crate::sessions::tabs::{
    pane_activity, session_of_workspace, session_tabs, tree_lines, Activity, SessionTab,
};
use crate::sessions::{
    clamp_scroll, clamp_width, drop_placement, forms, rail_click, NodeId, NodeKind, Placement,
    SessionNode, SessionSpawn, SidebarPage,
};
use crate::spawn::SpawnWhere;
use crate::termwindow::form::FormModal;
use crate::termwindow::text_edit::{self, Caret, Edit, FieldView};
use crate::termwindow::{UIItem, UIItemType};
use ::window::{MouseEvent, MouseEventKind as WMEK, MousePress, WindowOps};
use config::keyassignment::{KeyAssignment, SpawnCommand, SpawnTabDomain};
use config::{DimensionContext, TermConfig};
use mux::pane::PaneId;
use mux::tab::TabId;
use mux::Mux;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use wezterm_term::{KeyCode, KeyModifiers};

/// Narrowest useful sidebar, in cells of the title font.
pub const MIN_SIDEBAR_CELLS: f32 = 8.;

/// Rows above the tree on the session page: the page's title with its
/// buttons, the tab counts of every session added up, then the search box.
pub const SESSIONS_HEADER_ROWS: usize = 3;

/// The search box's row on the session page, counting from the top of the
/// panel; the last of the `SESSIONS_HEADER_ROWS`.
pub const SESSIONS_SEARCH_ROW: usize = SESSIONS_HEADER_ROWS - 1;

/// The screen row, counting from the top of the panel, of the tree's
/// `index_in_view`th visible row.
pub fn tree_row_on_screen(index_in_view: usize) -> usize {
    index_in_view + SESSIONS_HEADER_ROWS
}

/// Whether an id is still claimed outside the tree by a node that was
/// deleted: a saved ssh host, or a workspace with windows open (deleting a
/// node leaves its terminals running). A new node given that id would
/// inherit them.
fn id_in_use_elsewhere(id: NodeId) -> bool {
    with_ssh_hosts(|store| store.get(id).is_some())
        || !Mux::get()
            .iter_windows_in_workspace(&id.workspace_name())
            .is_empty()
}

/// The names of the domains there are: a session's 域 must be one of them,
/// or spawning in it fails.
fn domain_names() -> Vec<String> {
    Mux::get()
        .iter_domains()
        .iter()
        .map(|d| d.domain_name().to_string())
        .collect()
}

/// The WSL distributions installed, the default first.
fn installed_distros() -> Vec<String> {
    config::WslDomain::default_domains()
        .into_iter()
        .filter_map(|d| d.distribution)
        .collect()
}

/// Make the domain a sidebar WSL session runs in (see
/// `wsl_session_domain`), if there isn't one by that name: one with a user
/// of its own, or one for a distribution that the config's `wsl_domains`
/// leave out. Any other name is left alone.
fn ensure_wsl_session_domain(name: &str) -> anyhow::Result<()> {
    let mux = Mux::get();
    if mux.get_domain_by_name(name).is_some() {
        return Ok(());
    }
    let configured = config::configuration().wsl_domains();
    let Some(wsl) = crate::sessions::dirs::wsl_session_definition(name, &configured) else {
        return Ok(());
    };
    let domain: std::sync::Arc<dyn mux::domain::Domain> =
        std::sync::Arc::new(mux::domain::LocalDomain::with_wsl(wsl)?);
    mux.add_domain(&domain);
    Ok(())
}

/// The 域 dropdown's picks, as the domains now are.
fn domain_picks_now() -> Vec<(String, String)> {
    let default = Mux::get().default_domain().domain_name().to_string();
    forms::domain_picks(&domain_names(), &default)
}

/// Width of the page tab rail down the sidebar's left edge at `dpi`: room
/// for an icon over a two-character label.
///
/// It stays when the panel is collapsed: collapsing to nothing would leave no
/// way to bring the sidebar back short of the command palette.
pub fn rail_width(dpi: f32) -> f32 {
    crate::termwindow::theme::px(dpi, 46.)
}

/// Row height as a multiple of the title font's cell height.
pub const SIDEBAR_LINE_HEIGHT: f64 = 1.25;

/// The part of pasted text a one-line field takes: what follows a newline
/// would have been the next command in a terminal, not more of the field.
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// What the sidebar is currently capturing the keyboard for, if anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarFocus {
    Search,
    Rename(NodeId),
    /// The file page's path bar; its text is `TermWindow.files.path_edit`.
    FilesPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    NewSession,
    NewSshSession,
    NewWslSession,
    NewFolder,
    /// A WSL session: show the folder its terminal is in, in Explorer.
    OpenInExplorer,
    Rename,
    Edit,
    Delete,
}

impl MenuAction {
    pub fn icon(&self) -> &'static str {
        use crate::termwindow::theme::icon;
        match self {
            Self::NewSession => icon::TERMINAL,
            Self::NewSshSession => icon::SERVER,
            Self::NewWslSession => icon::LINUX,
            Self::NewFolder => icon::NEW_FOLDER,
            Self::OpenInExplorer => icon::FOLDER_OPEN,
            Self::Rename => icon::EDIT,
            Self::Edit => icon::SETTINGS,
            Self::Delete => icon::TRASH,
        }
    }

    /// Creating, then changing, then removing.
    pub fn group(&self) -> u8 {
        match self {
            Self::NewSession | Self::NewSshSession | Self::NewWslSession | Self::NewFolder => 0,
            Self::OpenInExplorer | Self::Rename | Self::Edit => 1,
            Self::Delete => 2,
        }
    }

    pub fn danger(&self) -> bool {
        *self == Self::Delete
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::NewSession => "新建会话",
            Self::NewSshSession => "新建 SSH 会话",
            Self::NewWslSession => "新建 WSL 会话",
            Self::NewFolder => "新建文件夹",
            Self::OpenInExplorer => "在资源管理器中打开",
            Self::Rename => "重命名",
            Self::Edit => "编辑…",
            Self::Delete => "删除",
        }
    }
}

/// Which session a form edits: a node that exists, or one to be created
/// under `parent` when the form is saved (so that cancelling leaves nothing
/// behind).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditTarget {
    New { parent: Option<NodeId> },
    Existing(NodeId),
}

/// A right-click menu. We draw this ourselves because there is no native
/// context menu API in the `window` crate on any of our platforms.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// The node that was clicked, or None for the empty area below the tree.
    pub target: Option<NodeId>,
    pub x: f32,
    pub y: f32,
    pub items: Vec<MenuAction>,
    /// Dropped down from the title row's `+` rather than opened by a right
    /// click, so that pressing `+` again closes it.
    pub from_add_button: bool,
}

/// The right click menu over a node, given whether it is a WSL session, or
/// over the empty space below the tree (None).
fn node_menu_items(wsl_session: Option<bool>) -> Vec<MenuAction> {
    let mut items = new_session_actions();
    items.push(MenuAction::NewFolder);
    if wsl_session == Some(true) {
        items.push(MenuAction::OpenInExplorer);
    }
    // Nothing to rename, edit or delete in empty space.
    if wsl_session.is_some() {
        items.extend([MenuAction::Rename, MenuAction::Edit, MenuAction::Delete]);
    }
    items
}

/// The domain and pane of a terminal session `id` has open: the active one
/// of its first window.
fn session_pane(id: NodeId) -> Option<(mux::domain::DomainId, mux::pane::PaneId)> {
    let mux = Mux::get();
    let window_id = *mux
        .iter_windows_in_workspace(&id.workspace_name())
        .first()?;
    let window = mux.get_window(window_id)?;
    let pane = window.get_active()?.get_active_pane()?;
    Some((pane.domain_id(), pane.pane_id()))
}

/// The kinds of session there are to make, as the title row's `+` drops
/// them down and the right click menu begins. A folder has a button of its
/// own beside the `+`.
fn new_session_actions() -> Vec<MenuAction> {
    let mut actions = vec![MenuAction::NewSession, MenuAction::NewSshSession];
    if cfg!(windows) {
        actions.push(MenuAction::NewWslSession);
    }
    actions
}

/// The menu after a left press on the title row's `+`, whose bottom left
/// corner is at (x, y): its own menu, replacing any other, or none when its
/// own is already down.
fn add_menu_after_press(open: Option<&ContextMenu>, x: f32, y: f32) -> Option<ContextMenu> {
    if open.map_or(false, |menu| menu.from_add_button) {
        return None;
    }
    // As if chosen from the menu over empty space: no target, so a new
    // session lands at the top level.
    Some(ContextMenu {
        target: None,
        x,
        y,
        items: new_session_actions(),
        from_add_button: true,
    })
}

/// A node being dragged to a new place in the tree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeDrag {
    pub id: NodeId,
    /// Where it would go if dropped now; None over anywhere it cannot go.
    pub target: Option<Placement>,
}

pub struct SidebarState {
    pub collapsed: bool,

    /// The page the panel shows; picked from the tab rail.
    pub page: SidebarPage,

    /// User's dragged width in pixels; None means "use the configured width".
    pub width: Option<f32>,

    /// Width being previewed during a splitter drag.
    ///
    /// We don't commit it until the button is released: changing the real width
    /// mid-drag would recompute the terminal geometry, and therefore SIGWINCH
    /// every pty in the workspace, on every mouse-move.
    pub pending_width: Option<f32>,

    /// Set once the pointer has gone far enough from a press on a node for it
    /// to be a drag rather than a click.
    pub drag: Option<NodeDrag>,

    pub scroll_offset: usize,
    pub selected: Option<NodeId>,
    pub focus: Option<SidebarFocus>,
    pub search: String,

    /// Buffer backing an in-place rename.
    pub edit_buffer: String,

    /// The cursor and selection in the field that has `focus`; one at a
    /// time has it, so they share this.
    pub caret: Caret,

    /// The left button went down on the focused field's text, and moving it
    /// selects.
    pub drag_selects: bool,

    /// Uncommitted IME composition text belonging to the focused field.
    ///
    /// While the sidebar owns the keyboard this holds what the terminal would
    /// otherwise have drawn at its own cursor; see the `AdviseDeadKeyStatus`
    /// handler in `termwindow::mod`.
    pub composing: Option<String>,

    pub menu: Option<ContextMenu>,

    /// A node whose workspace we have asked for but which hasn't come up yet.
    ///
    /// Opening a workspace that doesn't exist is asynchronous, so the second
    /// click of a double-click would otherwise still see it as absent and spawn
    /// a duplicate window.
    pub pending_open: Option<NodeId>,

    /// Nodes whose most recent launch failed, so they can be drawn differently
    /// rather than appearing to do nothing when clicked.
    pub failed: HashSet<NodeId>,

    /// Sessions whose tabs are listed under them. Only for as long as the
    /// window is open: what is worth a look changes with what is running.
    pub open_sessions: HashSet<NodeId>,

    /// What the sidebar last saw of each pane in a session; see
    /// `sidebar_note_pane_activity`.
    pub pane_marks: HashMap<PaneId, PaneMark>,
}

/// What the sidebar shows of a pane: whether it is working, and its title if
/// its session is open. The title is without Claude Code's spinner, which
/// turns about once a second and does not change what is drawn.
pub type PaneMark = (Activity, Option<String>);

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            collapsed: false,
            page: SidebarPage::default(),
            width: None,
            pending_width: None,
            drag: None,
            scroll_offset: 0,
            selected: None,
            focus: None,
            search: String::new(),
            edit_buffer: String::new(),
            caret: Caret::default(),
            drag_selects: false,
            composing: None,
            menu: None,
            pending_open: None,
            failed: HashSet::new(),
            open_sessions: HashSet::new(),
            pane_marks: HashMap::new(),
        }
    }
}

impl super::TermWindow {
    pub fn sidebar_is_enabled(&self) -> bool {
        self.config.session_sidebar_enabled
    }

    /// Is the tree showing? False while collapsed to the rail.
    pub fn sidebar_is_expanded(&self) -> bool {
        self.sidebar_is_enabled() && !self.sidebar.collapsed
    }

    /// The width the sidebar occupies, in pixels: the tab rail plus, unless
    /// collapsed, the panel.
    ///
    /// This is folded into `border.left`, which the rest of the GUI already
    /// treats as the left origin of the content area, so widening it shifts the
    /// panes, splits, tab bar and mouse coordinates all at once.
    pub fn sidebar_width(&self) -> f32 {
        if !self.sidebar_is_enabled() {
            return 0.;
        }
        self.sidebar_rail_width() + self.sidebar_panel_width()
    }

    /// Width of the page tab rail; see [`rail_width`].
    pub fn sidebar_rail_width(&self) -> f32 {
        if !self.sidebar_is_enabled() {
            return 0.;
        }
        rail_width(self.dimensions.dpi as f32)
    }

    /// Width of the panel to the right of the rail; 0 while collapsed.
    ///
    /// `session_sidebar_width` and a dragged width both size the panel alone.
    pub fn sidebar_panel_width(&self) -> f32 {
        if !self.sidebar_is_expanded() {
            return 0.;
        }

        let context = DimensionContext {
            dpi: self.dimensions.dpi as f32,
            pixel_max: self.dimensions.pixel_width as f32,
            pixel_cell: self.render_metrics.cell_size.width as f32,
        };

        let configured = self
            .config
            .session_sidebar_width
            .evaluate_as_pixels(context);

        clamp_width(
            self.sidebar.width.unwrap_or(configured),
            self.dimensions.pixel_width as f32,
            context.pixel_cell * MIN_SIDEBAR_CELLS,
        )
    }

    /// A click on one of the rail's page tabs.
    pub fn click_sidebar_page(&mut self, clicked: SidebarPage) {
        let (page, collapsed) = rail_click(clicked, self.sidebar.page, self.sidebar.collapsed);
        if page != self.sidebar.page {
            // The search box and rename field belong to the sessions page;
            // don't leave the keyboard captured by one that isn't showing.
            self.release_sidebar_focus();
            self.sidebar.menu = None;
            self.sidebar.page = page;
        }
        if collapsed != self.sidebar.collapsed {
            self.toggle_session_sidebar();
        } else {
            self.invalidate_sidebar();
        }
    }

    pub fn toggle_session_sidebar(&mut self) {
        if !self.sidebar_is_enabled() {
            log::warn!(
                "ToggleSessionSidebar: the sidebar is disabled; \
                 set session_sidebar_enabled = true to use it"
            );
            return;
        }
        self.sidebar.collapsed = !self.sidebar.collapsed;
        if self.sidebar.collapsed {
            // Don't leave the keyboard captured by something that isn't visible.
            self.release_sidebar_focus();
            self.sidebar.menu = None;
        }
        self.apply_chrome_geometry_change();
    }

    pub fn focus_session_sidebar_search(&mut self) {
        if !self.sidebar_is_enabled() {
            return;
        }
        if self.sidebar.page != SidebarPage::Sessions {
            self.sidebar.menu = None;
            self.sidebar.page = SidebarPage::Sessions;
        }
        if self.sidebar.collapsed {
            self.sidebar.collapsed = false;
            self.apply_chrome_geometry_change();
        }
        self.focus_sidebar_search_at_end();
        self.invalidate_sidebar();
    }

    /// Give the search box the keyboard; if it didn't have it, the cursor
    /// goes after what is in it.
    fn focus_sidebar_search_at_end(&mut self) {
        if self.sidebar.focus != Some(SidebarFocus::Search) {
            self.sidebar.focus = Some(SidebarFocus::Search);
            self.sidebar.caret = Caret::at_end(&self.sidebar.search);
        }
    }

    /// Re-run the window geometry now that the sidebar's width or the status
    /// bar has changed.
    pub(crate) fn apply_chrome_geometry_change(&mut self) {
        if let Some(window) = self.window.as_ref().map(|w| w.clone()) {
            let dimensions = self.dimensions;
            self.apply_dimensions(&dimensions, None, &window);
            window.invalidate();
        }
    }

    /// Drop the cached sidebar geometry without asking for a repaint.
    ///
    /// Used from the resize paths, which already schedule their own repaint.
    pub fn invalidate_sidebar_cache(&mut self) {
        self.sidebar_computed = None;
    }

    /// Drop the cached geometry and repaint.
    ///
    /// Every state change that alters what the sidebar draws must come through
    /// here, otherwise the cache serves a stale frame.
    pub fn invalidate_sidebar(&mut self) {
        self.sidebar_computed = None;
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    /// How many terminals are running under `id`.
    ///
    /// A node owns one workspace, which may hold several mux windows; the
    /// count the user cares about is tabs, not windows.
    pub fn session_terminal_count(&self, id: NodeId) -> usize {
        let mux = Mux::get();
        mux.iter_windows_in_workspace(&id.workspace_name())
            .into_iter()
            .filter_map(|window_id| mux.get_window(window_id).map(|w| w.len()))
            .sum()
    }

    /// Workspaces running with nothing on screen showing them, and how many
    /// terminals each is holding.
    ///
    /// The question that matters when closing is not "which session nodes are
    /// running" but "what would die that the user cannot see". That includes
    /// the workspace wezterm started in, which becomes unattended as soon as
    /// you switch to a session and is not a session node at all.
    ///
    /// Windows another GUI window *is* showing are excluded: those are ordinary
    /// extra windows with close buttons of their own.
    pub fn unattended_workspaces(&self) -> Vec<(String, usize)> {
        let mux = Mux::get();
        let front_end = crate::frontend::front_end();

        // Workspace name -> the sidebar entry it belongs to, so the prompt can
        // say "casb" rather than "session:2".
        let labels: HashMap<String, String> = with_store(|store| {
            store
                .tree()
                .sessions_with_names()
                .into_iter()
                .map(|(id, name)| (id.workspace_name(), name))
                .collect()
        });

        let mut totals: BTreeMap<String, usize> = BTreeMap::new();
        for window_id in mux.iter_windows() {
            if window_id == self.mux_window_id {
                // This is the one being closed; it is not a surprise.
                continue;
            }
            if front_end.gui_window_for_mux_window(window_id).is_some() {
                continue;
            }
            if let Some(window) = mux.get_window(window_id) {
                let tabs = window.len();
                if tabs == 0 {
                    continue;
                }
                let workspace = window.get_workspace().to_string();
                let label = labels.get(&workspace).cloned().unwrap_or(workspace);
                *totals.entry(label).or_default() += tabs;
            }
        }

        totals.into_iter().collect()
    }

    /// How many rows of the tree fit in the sidebar right now.
    pub fn sidebar_row_capacity(&self) -> usize {
        let row_height = self.sidebar_row_height();
        if row_height <= 0. {
            return 0;
        }
        let available = self.sidebar_bounds().height()
            // the title, the counts and the search box above the tree
            - row_height * SESSIONS_HEADER_ROWS as f32;
        (available / row_height).floor().max(0.) as usize
    }

    fn sidebar_total_rows(&self) -> usize {
        let search = self.sidebar.search.clone();
        with_store(|store| {
            let tree = store.tree();
            let filter = tree.matching_ids(&search);
            tree_lines(tree.visible_rows(filter.as_ref()), |id| {
                self.open_session_tabs(id)
            })
            .len()
        })
    }

    /// The tabs to list under a session: none unless it was opened.
    pub fn open_session_tabs(&self, id: NodeId) -> Vec<SessionTab> {
        if self.sidebar.open_sessions.contains(&id) {
            session_tabs(&id.workspace_name())
        } else {
            vec![]
        }
    }

    /// List a session's tabs under it, or fold them away.
    fn toggle_session_tabs(&mut self, id: NodeId) {
        if !self.sidebar.open_sessions.remove(&id) {
            self.sidebar.open_sessions.insert(id);
        }
        // Folding tabs away can leave the view scrolled past the end.
        let total = self.sidebar_total_rows();
        let capacity = self.sidebar_row_capacity();
        self.sidebar.scroll_offset = clamp_scroll(total, self.sidebar.scroll_offset, capacity);
        self.invalidate_sidebar();
    }

    /// Go to a tab listed under a session: make it the one in front in its
    /// window, then bring that window up -- switching this one over to the
    /// session if no other window is showing it.
    fn activate_session_tab(&mut self, session: NodeId, tab_id: TabId) {
        self.sidebar.selected = Some(session);
        let mux = Mux::get();
        let window_id = match mux.window_containing_tab(tab_id) {
            Some(window_id) => window_id,
            // Closed since the sidebar was drawn.
            None => {
                self.invalidate_sidebar();
                return;
            }
        };

        if window_id == self.mux_window_id {
            let idx = mux
                .get_window(window_id)
                .and_then(|window| window.idx_by_id(tab_id));
            if let Some(idx) = idx {
                if let Err(err) = self.activate_tab(idx as isize) {
                    log::error!("failed to activate tab {tab_id}: {err:#}");
                }
            }
            self.invalidate_sidebar();
            return;
        }

        if let Some(mut window) = mux.get_window_mut(window_id) {
            if let Some(idx) = window.idx_by_id(tab_id) {
                window.save_and_then_set_active(idx);
            }
        }

        let front_end = crate::frontend::front_end();
        if let Some(gui) = front_end.gui_window_for_mux_window(window_id) {
            gui.window.focus();
        } else {
            let workspace = session.workspace_name();
            match self.get_active_pane_or_overlay() {
                Some(pane) => {
                    if let Err(err) = self.perform_key_assignment(
                        &pane,
                        &KeyAssignment::SwitchToWorkspace {
                            name: Some(workspace),
                            spawn: None,
                        },
                    ) {
                        log::error!("failed to switch to session {session}: {err:#}");
                    }
                }
                None => self.switch_to_workspace(&Some(workspace), &None),
            }
        }
        self.invalidate_sidebar();
    }

    /// A pane's title or progress changed: rebuild the sidebar if that
    /// changes what it shows.
    ///
    /// Only then: a working Claude Code steps the spinner in its title about
    /// once a second, and a rebuild re-shapes every row. Panes outside any
    /// session are not shown at all.
    pub fn sidebar_note_pane_activity(&mut self, pane_id: PaneId) {
        if !self.sidebar_is_enabled() {
            return;
        }
        let mark = match self.sidebar_pane_mark(pane_id) {
            Some(mark) => mark,
            None => return,
        };
        if self.sidebar.pane_marks.get(&pane_id) != Some(&mark) {
            log::trace!("sidebar: pane {pane_id} is now {mark:?}; rebuilding");
            self.sidebar.pane_marks.insert(pane_id, mark);
            self.invalidate_sidebar();
        }
    }

    fn sidebar_pane_mark(&self, pane_id: PaneId) -> Option<PaneMark> {
        let mux = Mux::get();
        let pane = mux.get_pane(pane_id)?;
        let (_, window_id, _) = mux.resolve_pane_id(pane_id)?;
        let workspace = mux.get_window(window_id)?.get_workspace().to_string();
        let session = session_of_workspace(&workspace)?;
        let (activity, title) = pane_activity(&pane.get_title(), &pane.get_progress());
        let title = self
            .sidebar
            .open_sessions
            .contains(&session)
            .then_some(title);
        Some((activity, title))
    }

    pub fn sidebar_scroll(&mut self, lines: isize) {
        let total = self.sidebar_total_rows();
        let capacity = self.sidebar_row_capacity();
        let offset = self.sidebar.scroll_offset as isize + lines;
        self.sidebar.scroll_offset = clamp_scroll(total, offset.max(0) as usize, capacity);
        self.invalidate_sidebar();
    }

    /// Single click: highlight the node, and switch to it if it is already
    /// running. Never starts anything.
    ///
    /// Browsing the tree must not spawn shells; with a few dozen nodes that
    /// would leave a trail of processes behind every time you looked around.
    pub fn select_session_node(&mut self, id: NodeId) {
        let is_folder = with_store(|store| {
            store
                .tree()
                .find(id)
                .map(|node| node.is_folder())
                .unwrap_or(false)
        });

        self.sidebar.selected = Some(id);

        if is_folder {
            with_store(|store| store.mutate(|tree| tree.toggle_expanded(id)));
            self.invalidate_sidebar();
            return;
        }

        // Switching to something already running is free, so a plain click
        // still does the useful half of the job.
        if self.session_terminal_count(id) > 0 {
            // Restarting with sessions already running puts the user in front
            // of the empty window the sidebar lives in: the sessions are in the
            // mux, but nothing is showing them yet and so there is no pane.
            // Returning here left a single click doing nothing in exactly the
            // state where switching is the only thing anyone wants -- and the
            // double click that did work opens a tab nobody asked for on the
            // way past. Switching never needed a pane; only
            // perform_key_assignment's signature did.
            //
            // Neither arm spawns. A single click starting something is the
            // behaviour this gesture was split away from, and this branch is
            // only reached for a workspace that is already up.
            match self.get_active_pane_or_overlay() {
                Some(pane) => {
                    if let Err(err) = self.perform_key_assignment(
                        &pane,
                        &KeyAssignment::SwitchToWorkspace {
                            name: Some(id.workspace_name()),
                            spawn: None,
                        },
                    ) {
                        log::error!("failed to switch to session {id}: {err:#}");
                    }
                }
                None => self.switch_to_workspace(&Some(id.workspace_name()), &None),
            }
        }

        self.invalidate_sidebar();
    }

    /// Open (or switch to) the workspace behind a node. This is the
    /// double-click path and the only one that starts a terminal.
    ///
    /// `want_new_tab` asks for an extra tab, which only applies when the node's
    /// workspace is already up: on a node that isn't running yet the first
    /// double-click has already started bringing one up, and asking for a
    /// second would race it.
    pub fn activate_session_node(&mut self, id: NodeId, want_new_tab: bool) {
        enum Target {
            Folder,
            Session(SpawnCommand),
            Gone,
        }

        let target = with_store(|store| match store.tree().find(id) {
            Some(SessionNode {
                kind: NodeKind::Folder { .. },
                ..
            }) => Target::Folder,
            Some(SessionNode {
                kind: NodeKind::Session { spawn },
                ..
            }) => Target::Session(spawn.into()),
            None => Target::Gone,
        });

        let mut command = match target {
            Target::Gone => {
                log::warn!("session node {id} no longer exists");
                return;
            }
            Target::Folder => {
                with_store(|store| store.mutate(|tree| tree.toggle_expanded(id)));
                self.sidebar.selected = Some(id);
                self.invalidate_sidebar();
                return;
            }
            Target::Session(command) => command,
        };

        // An ssh node connects through its own runtime domain, whatever its
        // stored spawn says; the domain is (re)registered here so that an
        // edit made since the last connection takes effect.
        if crate::sessions::ssh::is_ssh_node(id) {
            match crate::sessions::ssh::ensure_ssh_domain(id) {
                Ok(_) => {
                    command.domain = SpawnTabDomain::DomainName(ssh_domain_name(id));
                }
                Err(err) => {
                    log::error!("failed to prepare ssh session {id}: {err:#}");
                    self.sidebar.failed.insert(id);
                    self.invalidate_sidebar();
                    return;
                }
            }
        }

        if let SpawnTabDomain::DomainName(name) = &command.domain {
            if let Err(err) = ensure_wsl_session_domain(name) {
                log::error!("failed to prepare WSL session {id}: {err:#}");
                self.sidebar.failed.insert(id);
                self.invalidate_sidebar();
                return;
            }
        }

        self.sidebar.selected = Some(id);

        let workspace = id.workspace_name();
        let mux = Mux::get();
        let already_open = !mux.iter_windows_in_workspace(&workspace).is_empty();

        if already_open {
            self.sidebar.pending_open = None;
            self.sidebar.failed.remove(&id);
        } else {
            if self.sidebar.pending_open == Some(id) {
                // We asked for this workspace on an earlier gesture and it
                // still hasn't appeared, so that launch failed. The spawn is
                // async and its error only reaches the log, so this is the
                // signal we have; mark the node and try again.
                self.sidebar.failed.insert(id);
            }
            self.sidebar.pending_open = Some(id);
        }

        // A window with no panes is exactly the state the user is in when picking
        // their very first session, so returning early here would make the
        // sidebar look dead on a fresh start. Switching workspaces never needed
        // a pane -- only perform_key_assignment's signature did.
        match self.get_active_pane_or_overlay() {
            Some(pane) => {
                if let Err(err) = self.perform_key_assignment(
                    &pane,
                    &KeyAssignment::SwitchToWorkspace {
                        name: Some(workspace.clone()),
                        spawn: Some(command.clone()),
                    },
                ) {
                    log::error!("failed to open session {id}: {err:#}");
                    self.sidebar.failed.insert(id);
                    self.sidebar.pending_open = None;
                    return;
                }
            }
            None => {
                self.switch_to_workspace(&Some(workspace.clone()), &Some(command.clone()));
            }
        }

        if want_new_tab && already_open {
            // Address the mux window explicitly rather than relying on this GUI
            // window having finished reconciling to the new workspace.
            if let Some(mux_window_id) = mux.iter_windows_in_workspace(&workspace).first().copied()
            {
                let term_config = Arc::new(TermConfig::with_config(self.config.clone()));
                crate::spawn::spawn_command_impl(
                    &command,
                    SpawnWhere::NewTab,
                    self.terminal_size,
                    Some(mux_window_id),
                    term_config,
                );
            }
        }

        self.invalidate_sidebar();
    }

    /// Does the sidebar currently own the keyboard?
    pub fn sidebar_has_keyboard_focus(&self) -> bool {
        self.sidebar.focus.is_some()
    }

    /// Hand the keyboard back to the terminal.
    pub(crate) fn release_sidebar_focus(&mut self) {
        self.sidebar.focus = None;
        self.sidebar.composing = None;
        self.sidebar.caret = Caret::default();
        self.sidebar.drag_selects = false;
        self.files.path_edit = None;
    }

    /// Paste `clipboard` into the focused sidebar field. The fields are one
    /// line, so only the first line is taken.
    pub fn sidebar_paste(&mut self, clipboard: ::window::Clipboard) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let future = window.get_clipboard(clipboard);
        promise::spawn::spawn(async move {
            match future.await {
                Ok(text) => window.notify(crate::termwindow::TermWindowNotif::Apply(Box::new(
                    move |tw| {
                        if tw.sidebar_has_keyboard_focus() {
                            tw.sidebar_insert_text(first_line(&text));
                        }
                    },
                ))),
                Err(err) => log::error!("reading the clipboard: {err:#}"),
            }
        })
        .detach();
    }

    /// Insert committed text into whichever sidebar field has focus, over
    /// its selection.
    ///
    /// This is the entry point for IME output. Without it, every keystroke
    /// typed while a CJK input method is active -- including plain ASCII, which
    /// the IME still composes -- is delivered as `Key::Composed` and goes
    /// straight to the terminal.
    pub fn sidebar_insert_text(&mut self, text: &str) {
        if self
            .sidebar_edit(|caret, field| caret.insert(field, text))
            .is_none()
        {
            return;
        }
        self.sidebar.composing = None;
        self.sidebar_field_edited();
    }

    /// The focused field's text and its cursor, to change together. None
    /// when no field has the keyboard.
    fn sidebar_edit<R>(&mut self, f: impl FnOnce(&mut Caret, &mut String) -> R) -> Option<R> {
        let caret = &mut self.sidebar.caret;
        let text = match self.sidebar.focus {
            Some(SidebarFocus::Search) => &mut self.sidebar.search,
            Some(SidebarFocus::Rename(_)) => &mut self.sidebar.edit_buffer,
            Some(SidebarFocus::FilesPath) => self.files.path_edit.as_mut()?,
            None => return None,
        };
        Some(f(caret, text))
    }

    /// After the focused field's text changed: a new search starts at the
    /// top of what it finds.
    fn sidebar_field_edited(&mut self) {
        if self.sidebar.focus == Some(SidebarFocus::Search) {
            self.sidebar.scroll_offset = 0;
        }
        self.sidebar_field_changed_view();
    }

    /// The field `field` as drawn: its cursor and selection only while it
    /// has the keyboard. The path bar shows the part of a long path its
    /// cursor is in.
    pub(crate) fn sidebar_field_view(&self, field: &SidebarFocus) -> FieldView {
        let focused = self.sidebar.focus.as_ref() == Some(field);
        let caret = focused.then_some(self.sidebar.caret);
        let composing = match (focused, &self.sidebar.composing) {
            (true, Some(composing)) => composing.as_str(),
            _ => "",
        };
        match field {
            SidebarFocus::Search => FieldView::new(&self.sidebar.search, caret, composing),
            SidebarFocus::Rename(_) => FieldView::new(&self.sidebar.edit_buffer, caret, composing),
            SidebarFocus::FilesPath => {
                let text = self.files.path_edit.as_deref().unwrap_or("");
                let shown = crate::sftp::model::display_path(text);
                let mut view = FieldView::new(&shown, caret, composing);
                let room = self.sidebar_field_room(self.sidebar_panel_bounds().width());
                view.fit(room, |s| self.files_text_width(s).unwrap_or(0.));
                view
            }
        }
    }

    /// The char of `field` a pointer at `event` is nearest to; `item` is
    /// where the field's text is drawn.
    fn sidebar_field_pos_at(
        &self,
        item: &UIItem,
        field: &SidebarFocus,
        event: &MouseEvent,
    ) -> usize {
        let view = self.sidebar_field_view(field);
        let font = match self.sidebar_font() {
            Ok((font, _)) => font,
            Err(_) => return view.len(),
        };
        let x = event.coords.x as f32 - item.x as f32;
        view.pos_at_x(x, |s| self.text_pixel_width(&font, s).unwrap_or(0.))
    }

    /// A press on the text of `field`.
    fn mouse_event_sidebar_field(&mut self, item: UIItem, field: SidebarFocus, event: MouseEvent) {
        if event.kind != WMEK::Press(MousePress::Left) {
            return;
        }
        let streak = self
            .last_mouse_click
            .as_ref()
            .map(|click| click.streak)
            .unwrap_or(1);
        self.sidebar.drag_selects = false;
        if self.sidebar.focus.as_ref() != Some(&field) {
            match field {
                // As in an address bar: the first click selects the whole
                // path, to be typed over.
                SidebarFocus::FilesPath => {
                    self.files_begin_path_edit();
                    return;
                }
                SidebarFocus::Search => {
                    let pos = self.sidebar_field_pos_at(&item, &field, &event);
                    self.sidebar.focus = Some(SidebarFocus::Search);
                    self.sidebar.caret = Caret::at(pos);
                }
                // Only drawn while it is being edited.
                SidebarFocus::Rename(_) => return,
            }
        } else if streak >= 2 {
            self.sidebar_edit(|caret, text| caret.select_all(text));
        } else {
            let pos = self.sidebar_field_pos_at(&item, &field, &event);
            let extend = event.modifiers.contains(::window::Modifiers::SHIFT);
            self.sidebar_edit(|caret, text| caret.move_to(text, pos, extend));
        }
        // Dragging on from a double click would undo what it selected.
        self.sidebar.drag_selects = streak < 2;
        self.dragging.replace((item, event));
        self.sidebar_field_changed_view();
    }

    /// A drag that started on the text of `field` has moved.
    pub(crate) fn drag_sidebar_field(
        &mut self,
        item: &UIItem,
        field: SidebarFocus,
        event: &MouseEvent,
    ) {
        if !self.sidebar.drag_selects || self.sidebar.focus.as_ref() != Some(&field) {
            return;
        }
        let pos = self.sidebar_field_pos_at(item, &field, event);
        self.sidebar_edit(|caret, text| caret.move_to(text, pos, true));
        self.sidebar_field_changed_view();
    }

    /// The cursor or selection moved: redraw, the text being as it was.
    fn sidebar_field_changed_view(&mut self) {
        match self.sidebar.focus {
            Some(SidebarFocus::FilesPath) => self.files_changed(),
            _ => self.invalidate_sidebar(),
        }
    }

    /// Carry out what a text key did in the focused field.
    fn apply_sidebar_edit(&mut self, edit: Edit) {
        let edited = matches!(edit, Edit::Edited | Edit::Cut(_));
        match edit {
            Edit::Copy(text) | Edit::Cut(text) => {
                if let Some(window) = self.window.as_ref() {
                    window.set_clipboard(::window::Clipboard::Clipboard, text);
                }
            }
            Edit::Paste => self.sidebar_paste(::window::Clipboard::Clipboard),
            Edit::Moved | Edit::Edited | Edit::Nothing => {}
        }
        if edited {
            self.sidebar_field_edited();
        } else {
            self.sidebar_field_changed_view();
        }
    }

    pub fn close_sidebar_menu(&mut self) {
        if self.sidebar.menu.take().is_some() {
            self.invalidate_sidebar();
        }
    }

    fn open_sidebar_menu(&mut self, target: Option<NodeId>, x: f32, y: f32) {
        let items = node_menu_items(target.map(|id| self.is_wsl_session_node(id)));
        self.sidebar.menu = Some(ContextMenu {
            target,
            x,
            y,
            items,
            from_add_button: false,
        });
        self.sidebar.selected = target.or(self.sidebar.selected);
        self.invalidate_sidebar();
    }

    /// A left press on the title row's `+`: drop its menu down from under
    /// the button, or put it away if it is already down.
    fn toggle_sidebar_add_menu(&mut self, button: &UIItem) {
        self.close_files_menu();
        let (x, y) = (button.x as f32, (button.y + button.height) as f32);
        self.sidebar.menu = add_menu_after_press(self.sidebar.menu.as_ref(), x, y);
        self.invalidate_sidebar();
    }

    /// Whether node `id` is a session that runs in WSL.
    fn is_wsl_session_node(&self, id: NodeId) -> bool {
        if !cfg!(windows) {
            return false;
        }
        let domain = with_store(|store| match store.tree().find(id).map(|n| &n.kind) {
            Some(NodeKind::Session { spawn }) => Some(match &spawn.domain {
                SpawnTabDomain::DomainName(name) => name.clone(),
                _ => String::new(),
            }),
            _ => None,
        });
        domain.map_or(false, |domain| {
            crate::sessions::dirs::Domains::wsl_only(&config::configuration()).is_wsl(&domain)
        })
    }

    /// Show the folder WSL session `id`'s terminal is in, in Explorer; see
    /// `explorer_dir`. Its monitor tells the directory, and is started if it
    /// isn't running, so the answer may take a moment.
    fn open_session_in_explorer(&mut self, id: NodeId) {
        use crate::sessions::wsl::{explorer_dir, open_in_explorer, wsl_target};
        let spawn = with_store(|store| match store.tree().find(id).map(|n| &n.kind) {
            Some(NodeKind::Session { spawn }) => Some(spawn.clone()),
            _ => None,
        });
        let Some(spawn) = spawn else {
            return;
        };
        let domain = match &spawn.domain {
            SpawnTabDomain::DomainName(name) => name.clone(),
            _ => Mux::get().default_domain().domain_name().to_string(),
        };
        let Some(target) = wsl_target(&domain, &config::configuration().wsl_domains()) else {
            return;
        };
        let session_dir = spawn.cwd.map(|p| p.to_string_lossy().into_owned());
        let Some((domain_id, pane_id)) = session_pane(id) else {
            open_in_explorer(&explorer_dir(&target, None, session_dir.as_deref()), false);
            return;
        };
        crate::sessions::monitor::ensure_monitor(domain_id);
        promise::spawn::spawn(async move {
            let mut shell_dir = None;
            for _ in 0..15 {
                shell_dir = crate::sessions::monitor::pane_cwd(domain_id, pane_id);
                if shell_dir.is_some() {
                    break;
                }
                smol::Timer::after(std::time::Duration::from_millis(200)).await;
            }
            let dir = explorer_dir(&target, shell_dir.as_deref(), session_dir.as_deref());
            open_in_explorer(&dir, false);
        })
        .detach();
    }

    fn begin_rename(&mut self, id: NodeId) {
        let name = with_store(|store| store.tree().find(id).map(|n| n.name.clone()));
        match name {
            Some(name) => {
                self.sidebar.caret = Caret::at_end(&name);
                self.sidebar.edit_buffer = name;
                self.sidebar.focus = Some(SidebarFocus::Rename(id));
                self.sidebar.selected = Some(id);
                self.invalidate_sidebar();
            }
            None => log::warn!("cannot rename session node {id}: it no longer exists"),
        }
    }

    /// Where a newly created node should go: inside `target` when it is a
    /// folder, otherwise alongside it.
    fn insertion_parent(&self, target: Option<NodeId>) -> Option<NodeId> {
        let target = target?;
        with_store(|store| {
            let tree = store.tree();
            match tree.find(target) {
                Some(node) if node.is_folder() => Some(target),
                Some(_) => tree.parent_of(target),
                None => None,
            }
        })
    }

    fn perform_sidebar_menu_action(&mut self, action: MenuAction) {
        let target = self.sidebar.menu.as_ref().and_then(|m| m.target);
        self.close_sidebar_menu();

        match action {
            // A folder only needs a name, so it is made at once and renamed in
            // place.
            MenuAction::NewFolder => {
                let parent = self.insertion_parent(target);
                let id = with_store(|store| {
                    store.mutate(|tree| {
                        tree.add_new(parent, id_in_use_elsewhere, |id| {
                            SessionNode::folder(id, "新建文件夹")
                        })
                    })
                });
                self.begin_rename(id);
            }
            // A session also needs a directory and possibly a domain, so it
            // goes straight to the editor, and only exists once that is saved:
            // cancelling leaves no node called "新建会话" that opens a default
            // shell.
            MenuAction::NewSession => {
                let parent = self.insertion_parent(target);
                self.show_local_editor(
                    EditTarget::New { parent },
                    "新建会话".to_string(),
                    SessionSpawn::default(),
                );
            }
            MenuAction::NewSshSession => {
                let parent = self.insertion_parent(target);
                self.show_ssh_editor(EditTarget::New { parent });
            }
            MenuAction::NewWslSession => {
                let parent = self.insertion_parent(target);
                self.show_wsl_editor(
                    EditTarget::New { parent },
                    String::new(),
                    SessionSpawn::default(),
                );
            }
            MenuAction::OpenInExplorer => {
                if let Some(id) = target {
                    self.open_session_in_explorer(id);
                }
            }
            MenuAction::Rename => {
                if let Some(id) = target {
                    self.begin_rename(id);
                }
            }
            MenuAction::Edit => {
                if let Some(id) = target {
                    self.show_session_editor(id);
                }
            }
            MenuAction::Delete => {
                if let Some(id) = target {
                    self.delete_session_node(id);
                }
            }
        }
    }

    fn show_session_editor(&mut self, id: NodeId) {
        let node = with_store(|store| {
            store.tree().find(id).map(|node| {
                let spawn = match &node.kind {
                    NodeKind::Session { spawn } => spawn.clone(),
                    NodeKind::Folder { .. } => SessionSpawn::default(),
                };
                (node.name.clone(), spawn, node.is_folder())
            })
        });

        let (name, spawn, is_folder) = match node {
            Some(node) => node,
            None => return,
        };

        if is_folder {
            // A folder has nothing to configure beyond its name.
            self.begin_rename(id);
            return;
        }

        if crate::sessions::ssh::is_ssh_node(id) {
            self.show_ssh_editor(EditTarget::Existing(id));
        } else if forms::is_wsl_session(&spawn) {
            self.show_wsl_editor(EditTarget::Existing(id), name, spawn);
        } else {
            self.show_local_editor(EditTarget::Existing(id), name, spawn);
        }
    }

    /// Put a form up in place of whatever the sidebar was doing. A form is a
    /// modal rather than an overlay, so it needs no tab: it works in the empty
    /// window the user starts with.
    pub(crate) fn open_form(&mut self, form: FormModal) {
        self.release_sidebar_focus();
        self.close_sidebar_menu();
        self.set_modal(std::rc::Rc::new(form));
    }

    fn show_local_editor(&mut self, target: EditTarget, name: String, spawn: SessionSpawn) {
        let old = spawn.clone();
        let new = matches!(target, EditTarget::New { .. });
        let form = FormModal::new(forms::local_form(
            new,
            &name,
            &spawn,
            wezterm_sessions::templates::load_command_templates,
            domain_picks_now,
            crate::sftp::dialogs::can_pick_folders(),
        ))
        .validate(|state| forms::validate_local_form(state, &domain_names()))
        .on_extra(|field, tw| tw.browse_folder_for_form_field(field))
        .on_drop_action(|field, action, state, tw| {
            let command = state.fields[field].value.clone();
            tw.command_template_action(action, &command);
        })
        .on_submit(move |state, tw| {
            let (new_name, spawn) = forms::local_form_values(state, &old);
            let new_name = if new_name.is_empty() {
                name.clone()
            } else {
                new_name
            };
            tw.save_session(target, new_name, spawn);
        });
        self.open_form(form);
    }

    /// Store a session from a form: `target` given `name` and `spawn`.
    fn save_session(&mut self, target: EditTarget, name: String, spawn: SessionSpawn) {
        match target {
            EditTarget::Existing(id) => with_store(|store| {
                store.mutate(|tree| {
                    if let Some(node) = tree.find_mut(id) {
                        if !name.is_empty() {
                            node.name = name;
                        }
                        if let NodeKind::Session { spawn: s } = &mut node.kind {
                            *s = spawn;
                        }
                    }
                })
            }),
            EditTarget::New { parent } => {
                let id = with_store(|store| {
                    store.mutate(|tree| {
                        tree.add_new(parent, id_in_use_elsewhere, |id| {
                            SessionNode::session(id, name, spawn)
                        })
                    })
                });
                self.sidebar.selected = Some(id);
            }
        }
        self.invalidate_sidebar();
    }

    /// The form for a WSL session: a distribution, a user and the rest of a
    /// session's.
    fn show_wsl_editor(&mut self, target: EditTarget, name: String, spawn: SessionSpawn) {
        let old = spawn.clone();
        let new = matches!(target, EditTarget::New { .. });
        let form = FormModal::new(forms::wsl_form(
            new,
            &name,
            &spawn,
            installed_distros(),
            wezterm_sessions::templates::load_command_templates,
            crate::sftp::dialogs::can_pick_folders(),
        ))
        .validate(|state| forms::validate_wsl_form(state, &installed_distros()))
        .on_extra(|field, tw| tw.browse_folder_for_form_field(field))
        .on_drop_action(|field, action, state, tw| {
            let command = state.fields[field].value.clone();
            tw.command_template_action(action, &command);
        })
        .on_submit(move |state, tw| {
            let (name, spawn) = forms::wsl_form_values(state, &old);
            tw.save_session(target, name, spawn);
        });
        self.open_form(form);
    }

    pub fn show_ssh_editor(&mut self, target: EditTarget) {
        let (name, host) = match target {
            EditTarget::New { .. } => (String::new(), None),
            EditTarget::Existing(id) => {
                let name = with_store(|store| store.tree().find(id).map(|n| n.name.clone()));
                let Some(name) = name else {
                    return;
                };
                (name, with_ssh_hosts(|store| store.get(id).cloned()))
            }
        };
        let form = FormModal::new(forms::ssh_form(&name, host.as_ref()))
            .on_change(forms::apply_auth_choice)
            .validate(forms::validate_ssh_form)
            .on_extra(|field, tw| tw.browse_for_form_field(field))
            .on_action(|_, state, tw| tw.test_ssh_connection(state))
            .on_submit(move |state, tw| {
                let (name, host) = forms::ssh_form_values(state);
                let id = match target {
                    EditTarget::Existing(id) => {
                        with_store(|store| store.mutate(|tree| tree.rename(id, name.clone())));
                        id
                    }
                    EditTarget::New { parent } => with_store(|store| {
                        store.mutate(|tree| {
                            tree.add_new(parent, id_in_use_elsewhere, |id| {
                                let spawn = SessionSpawn {
                                    // Recorded so that an older build, which
                                    // knows nothing of ssh_hosts.json, fails to
                                    // open this node rather than opening a
                                    // local shell.
                                    domain: SpawnTabDomain::DomainName(ssh_domain_name(id)),
                                    ..SessionSpawn::default()
                                };
                                SessionNode::session(id, name.clone(), spawn)
                            })
                        })
                    }),
                };
                with_ssh_hosts(|store| store.set(id, host));
                tw.sidebar.selected = Some(id);
                tw.sidebar.failed.remove(&id);
                tw.invalidate_sidebar();
            });
        self.open_form(form);
    }

    /// The "浏览…" button of a form field: pick a file for it.
    fn browse_for_form_field(&mut self, field: usize) {
        self.fill_form_field_from(field, |owner, _| async move {
            match crate::sftp::dialogs::pick_open_files(owner, false).await {
                Ok(picked) => picked
                    .into_iter()
                    .next()
                    .map(|path| Ok(path.display().to_string())),
                Err(why) => {
                    log::error!("picking a key file: {why}");
                    None
                }
            }
        });
    }

    /// The "浏览…" button of a session form's directory: pick a folder for
    /// it, starting at the one typed there, where the form's domain keeps
    /// its directories: inside the distribution for a WSL one; a remote one
    /// gets told to type it.
    fn browse_folder_for_form_field(&mut self, field: usize) {
        use crate::sessions::dirs::{DirHome, Domains};
        let Some(modal) = self.get_modal() else {
            return;
        };
        let Some(form) = modal.downcast_ref::<FormModal>() else {
            return;
        };
        let domain = form.read(forms::form_domain);
        let home = Domains::from_config(&config::configuration()).home_of(&domain);
        if home == DirHome::Remote {
            form.set_field_error(field, "这个域在远程，目录请直接填写", self);
            return;
        }
        self.fill_form_field_from(field, move |owner, typed| async move {
            match crate::sftp::dialogs::pick_folder(owner, home.starts(&typed)).await {
                Ok(picked) => picked.map(|path| home.dir_for(&path)),
                Err(why) => {
                    log::error!("picking a folder: {why}");
                    None
                }
            }
        });
    }

    /// Fill field `field` of the form that is up from a dialog; `pick` is
    /// given the dialog's owner and what the field holds, and gives what to
    /// put in it, or why what was picked won't do, or None for nothing.
    ///
    /// The dialog has a thread of its own, so the form may have gone, or
    /// been replaced, by the time it returns; only the form that asked gets
    /// the answer.
    fn fill_form_field_from<F, Fut>(&mut self, field: usize, pick: F)
    where
        F: FnOnce(crate::sftp::dialogs::Owner, String) -> Fut + 'static,
        Fut: std::future::Future<Output = Option<Result<String, String>>> + 'static,
    {
        let Some(modal) = self.get_modal() else {
            return;
        };
        let Some(typed) = modal
            .downcast_ref::<FormModal>()
            .map(|form| form.field_value(field))
        else {
            return;
        };
        let asked = std::rc::Rc::as_ptr(&modal) as *const () as usize;
        let Some(window) = self.window.clone() else {
            return;
        };
        promise::spawn::spawn(async move {
            let owner = crate::sftp::dialogs::owner_of(&window);
            let Some(answer) = pick(owner, typed).await else {
                return;
            };
            window.notify(crate::termwindow::TermWindowNotif::Apply(Box::new(
                move |tw| {
                    let Some(modal) = tw.get_modal() else {
                        return;
                    };
                    if std::rc::Rc::as_ptr(&modal) as *const () as usize != asked {
                        return;
                    }
                    if let Some(form) = modal.downcast_ref::<FormModal>() {
                        match &answer {
                            Ok(value) => form.set_field_value(field, value, tw),
                            Err(why) => form.set_field_error(field, why, tw),
                        }
                    }
                },
            )));
        })
        .detach();
    }

    fn confirm_delete_session_node(&mut self, id: NodeId) {
        let name = match with_store(|store| store.tree().find(id).map(|node| node.name.clone())) {
            Some(name) => name,
            None => return,
        };

        // Removing the entry does not kill anything running under it: the
        // workspace survives and is still reachable from the launcher.
        let form = FormModal::new(crate::sessions::forms::delete_session_form(&name)).on_submit(
            move |_, _tw| {
                if let Some(removed) = with_store(|store| store.mutate(|tree| tree.remove(id))) {
                    crate::sessions::ssh::forget_ssh_hosts(&removed.session_ids());
                }
            },
        );
        self.open_form(form);
    }

    fn delete_session_node(&mut self, id: NodeId) {
        // Deleting the tree entry doesn't kill anything that is running: the
        // workspace stays alive and is still reachable from the launcher.
        let has_live_terminals = !Mux::get()
            .iter_windows_in_workspace(&id.workspace_name())
            .is_empty();

        if has_live_terminals {
            self.confirm_delete_session_node(id);
        } else {
            if let Some(removed) = with_store(|store| store.mutate(|tree| tree.remove(id))) {
                crate::sessions::ssh::forget_ssh_hosts(&removed.session_ids());
            }
            if self.sidebar.selected == Some(id) {
                self.sidebar.selected = None;
            }
            self.invalidate_sidebar();
        }
    }

    // --- keyboard -------------------------------------------------------

    /// Handle a key while the sidebar holds focus. Returns true when consumed.
    pub fn sidebar_key_down(&mut self, key: &KeyCode, mods: KeyModifiers) -> bool {
        let focus = match self.sidebar.focus.clone() {
            Some(focus) => focus,
            None => return false,
        };

        // Moving, selecting, deleting and the clipboard work alike in every
        // field; none of them holds a password.
        let edit = self
            .sidebar_edit(|caret, text| text_edit::edit_key(caret, text, key, mods, false))
            .flatten();
        if let Some(edit) = edit {
            self.apply_sidebar_edit(edit);
            return true;
        }

        match focus {
            SidebarFocus::Search => self.search_key_down(key, mods),
            SidebarFocus::Rename(id) => self.rename_key_down(id, key, mods),
            SidebarFocus::FilesPath => self.files_path_key_down(key, mods),
        }
    }

    fn search_key_down(&mut self, key: &KeyCode, mods: KeyModifiers) -> bool {
        match (key, mods) {
            (KeyCode::Escape, _) => {
                self.release_sidebar_focus();
                self.sidebar.search.clear();
                self.sidebar.scroll_offset = 0;
            }
            (KeyCode::Enter, _) => {
                // Open whatever the filter has narrowed us down to.
                let first = self.first_visible_node();
                self.release_sidebar_focus();
                self.sidebar.search.clear();
                self.sidebar.scroll_offset = 0;
                if let Some(id) = first {
                    self.activate_session_node(id, false);
                    return true;
                }
            }
            (KeyCode::UpArrow, _) => {
                self.sidebar_scroll(-1);
                return true;
            }
            (KeyCode::DownArrow, _) => {
                self.sidebar_scroll(1);
                return true;
            }
            (KeyCode::Char('u'), KeyModifiers::CTRL) => {
                self.sidebar.search.clear();
                self.sidebar.caret = Caret::default();
                self.sidebar.scroll_offset = 0;
            }
            (KeyCode::Char(c), KeyModifiers::NONE) | (KeyCode::Char(c), KeyModifiers::SHIFT) => {
                self.sidebar_insert_text(&c.to_string());
                return true;
            }
            _ => return false,
        }
        self.invalidate_sidebar();
        true
    }

    fn rename_key_down(&mut self, id: NodeId, key: &KeyCode, mods: KeyModifiers) -> bool {
        match (key, mods) {
            (KeyCode::Escape, _) => {
                self.release_sidebar_focus();
                self.sidebar.edit_buffer.clear();
            }
            (KeyCode::Enter, _) => {
                let name = self.sidebar.edit_buffer.trim().to_string();
                self.release_sidebar_focus();
                self.sidebar.edit_buffer.clear();
                if !name.is_empty() {
                    // The workspace is keyed on the node id, so renaming never
                    // orphans terminals that are already running.
                    with_store(|store| store.mutate(|tree| tree.rename(id, name)));
                }
            }
            (KeyCode::Char('u'), KeyModifiers::CTRL) => {
                self.sidebar.edit_buffer.clear();
                self.sidebar.caret = Caret::default();
            }
            (KeyCode::Char(c), KeyModifiers::NONE) | (KeyCode::Char(c), KeyModifiers::SHIFT) => {
                self.sidebar_insert_text(&c.to_string());
                return true;
            }
            _ => return false,
        }
        self.invalidate_sidebar();
        true
    }

    fn first_visible_node(&self) -> Option<NodeId> {
        let search = self.sidebar.search.clone();
        with_store(|store| {
            let tree = store.tree();
            let filter = tree.matching_ids(&search);
            tree.visible_rows(filter.as_ref()).first().map(|row| row.id)
        })
    }

    // --- mouse ----------------------------------------------------------

    pub fn mouse_event_sidebar(
        &mut self,
        item: UIItem,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        // The wheel scrolls the tree wherever it is over the sidebar, rather
        // than only over a row.
        if let WMEK::VertWheel(amount) = event.kind {
            self.sidebar_scroll(-(amount as isize));
            return;
        }

        match item.item_type.clone() {
            UIItemType::SidebarNode(id) => self.mouse_event_sidebar_node(item, id, event),
            UIItemType::SidebarSessionToggle(id) => match event.kind {
                // The second press of a double click would only undo the first.
                WMEK::Press(MousePress::Left)
                    if self
                        .last_mouse_click
                        .as_ref()
                        .map_or(true, |click| click.streak == 1) =>
                {
                    self.toggle_session_tabs(id)
                }
                // Part of its session's row, so the row's menu.
                WMEK::Press(MousePress::Right) => {
                    let (x, y) = (event.coords.x as f32, event.coords.y as f32);
                    self.open_sidebar_menu(Some(id), x, y);
                }
                _ => {}
            },
            UIItemType::SidebarTab { session, tab_id } => {
                if event.kind == WMEK::Press(MousePress::Left) {
                    self.activate_session_tab(session, tab_id);
                }
            }
            // The box around the text, or the room after it.
            UIItemType::SidebarSearch => {
                if matches!(event.kind, WMEK::Press(MousePress::Left)) {
                    self.sidebar.focus = Some(SidebarFocus::Search);
                    self.sidebar.caret = Caret::at_end(&self.sidebar.search);
                    self.invalidate_sidebar();
                }
            }
            UIItemType::SidebarFieldText(field) => {
                self.mouse_event_sidebar_field(item, field, event);
            }
            UIItemType::SidebarMenuItem(action) => {
                if matches!(event.kind, WMEK::Press(MousePress::Left)) {
                    self.perform_sidebar_menu_action(action);
                }
            }
            UIItemType::SidebarHeaderAction(action) => {
                // As if chosen from the menu over empty space: no target, so
                // it lands at the top level.
                if matches!(event.kind, WMEK::Press(MousePress::Left)) {
                    self.close_sidebar_menu();
                    self.perform_sidebar_menu_action(action);
                }
            }
            // A press here doesn't close the menu on its way in (see
            // mouse_event_impl), so that a second left press can.
            UIItemType::SidebarAddMenu => match event.kind {
                WMEK::Press(MousePress::Left) => self.toggle_sidebar_add_menu(&item),
                WMEK::Press(_) => self.close_sidebar_menu(),
                _ => {}
            },
            UIItemType::SidebarResizeHandle => {
                context.set_cursor(Some(::window::MouseCursor::SizeLeftRight));
                if event.kind == WMEK::Press(MousePress::Left) {
                    self.sidebar.pending_width = Some(self.sidebar_panel_width());
                    self.dragging.replace((item, event));
                }
            }
            UIItemType::SidebarCollapseToggle => {
                if event.kind == WMEK::Press(MousePress::Left) {
                    self.toggle_session_sidebar();
                }
            }
            UIItemType::SidebarPageTab(page) => {
                if event.kind == WMEK::Press(MousePress::Left) {
                    self.click_sidebar_page(page);
                }
            }
            UIItemType::SidebarBackground => {
                if event.kind == WMEK::Press(MousePress::Right) {
                    let (x, y) = (event.coords.x as f32, event.coords.y as f32);
                    self.open_sidebar_menu(None, x, y);
                }
            }
            _ => {}
        }
    }

    fn mouse_event_sidebar_node(&mut self, item: UIItem, id: NodeId, event: MouseEvent) {
        match event.kind {
            WMEK::Press(MousePress::Left) => {
                let streak = self
                    .last_mouse_click
                    .as_ref()
                    .map(|click| click.streak)
                    .unwrap_or(1);

                if streak == 1 {
                    // Only the highlight for now. Whether this press is a click
                    // or the start of a drag isn't known until the pointer
                    // moves or the button comes up, and a click's own effects
                    // -- a folder folding up, the terminal switching to another
                    // workspace -- would pull the tree out from under a drag.
                    // See finish_sidebar_node_press.
                    self.sidebar.selected = Some(id);
                    self.invalidate_sidebar();
                    self.dragging.replace((item, event));
                    return;
                }

                let is_folder = with_store(|store| {
                    store
                        .tree()
                        .find(id)
                        .map(|node| node.is_folder())
                        .unwrap_or(false)
                });

                // A folder's second click would just undo the first one's
                // expand/collapse.
                if is_folder {
                    return;
                }

                match streak {
                    2 => self.activate_session_node(id, true),
                    // A triple-click is still one gesture; opening again would
                    // race the spawn the second click just started.
                    _ => {}
                }
            }
            WMEK::Press(MousePress::Right) => {
                let (x, y) = (event.coords.x as f32, event.coords.y as f32);
                self.open_sidebar_menu(Some(id), x, y);
            }
            _ => {}
        }
    }

    /// Track a splitter drag. This only moves the preview line; see
    /// [`Self::commit_sidebar_resize`].
    pub fn drag_sidebar_splitter(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        // The dragged edge is the panel's; the rail to its left is fixed.
        let left_edge = self.sidebar_panel_bounds().min_x();
        let desired = (event.coords.x as f32 - left_edge).max(0.);

        let context_width = DimensionContext {
            dpi: self.dimensions.dpi as f32,
            pixel_max: self.dimensions.pixel_width as f32,
            pixel_cell: self.render_metrics.cell_size.width as f32,
        };

        self.sidebar.pending_width = Some(clamp_width(
            desired,
            self.dimensions.pixel_width as f32,
            context_width.pixel_cell * MIN_SIDEBAR_CELLS,
        ));

        self.dragging.replace((item, start_event));
        self.invalidate_sidebar_cache();
        context.invalidate();
    }

    /// Apply a finished splitter drag.
    ///
    /// This is where the terminal actually gets resized; doing it per
    /// mouse-move would SIGWINCH every pty in the workspace continuously.
    pub fn commit_sidebar_resize(&mut self, context: &dyn WindowOps) {
        if let Some(width) = self.sidebar.pending_width.take() {
            // A click on the splitter that didn't move anywhere shouldn't pin
            // the width and stop it following the configured value.
            if (width - self.sidebar_panel_width()).abs() >= 1. {
                self.sidebar.width = Some(width);
                self.apply_chrome_geometry_change();
            }
        }
        context.invalidate();
    }

    /// Track a press on a node as the pointer moves: once it has gone far
    /// enough to be a drag, work out where the node would land. Nothing moves
    /// until the button comes up; see [`Self::finish_sidebar_node_press`].
    pub fn drag_sidebar_node(
        &mut self,
        item: UIItem,
        start_event: MouseEvent,
        event: MouseEvent,
        context: &dyn WindowOps,
    ) {
        let id = match item.item_type {
            UIItemType::SidebarNode(id) => id,
            _ => return,
        };

        if self.sidebar.drag.is_none() {
            let dx = (event.coords.x - start_event.coords.x) as f32;
            let dy = (event.coords.y - start_event.coords.y) as f32;
            // While a search is narrowing the tree, the rows on screen are not
            // each other's real neighbours, so a gap between two of them is no
            // particular place in the tree.
            let filtering = !self.sidebar.search.trim().is_empty();
            if filtering || dx.hypot(dy) < self.sidebar_row_height() / 4. {
                self.dragging.replace((item, start_event));
                return;
            }
            self.sidebar.drag = Some(NodeDrag { id, target: None });
        }

        let target = self.sidebar_drop_target(id, event.coords.x, event.coords.y);
        if let Some(drag) = self.sidebar.drag.as_mut() {
            if drag.target != target {
                drag.target = target;
                // The marker is drawn over the cached rows rather than built
                // into them, so a repaint is all it needs.
                context.invalidate();
            }
        }
        self.dragging.replace((item, start_event));
    }

    /// Where `dragged` would go if dropped at (x, y), or None when that is
    /// nowhere it can go.
    fn sidebar_drop_target(&self, dragged: NodeId, x: isize, y: isize) -> Option<Placement> {
        let bounds = self.sidebar_panel_bounds();
        if (x as f32) < bounds.min_x() || (x as f32) >= bounds.max_x() {
            return None;
        }

        // The rows as they were last drawn. The tree doesn't change until the
        // drop, so they are still where the user sees them.
        let mut hovered = None;
        let mut last_drawn = None;
        for item in &self.ui_items {
            match item.item_type {
                UIItemType::SidebarNode(id) => {
                    if y >= item.y as isize && y < (item.y + item.height) as isize {
                        let fraction = (y - item.y as isize) as f32 / item.height.max(1) as f32;
                        hovered = Some((id, fraction));
                    }
                    last_drawn = Some((id, item.y + item.height));
                }
                // No place to put a node, but part of its session as far as
                // the end of the tree is concerned.
                UIItemType::SidebarTab { session, .. } => {
                    last_drawn = Some((session, item.y + item.height));
                }
                _ => {}
            }
        }

        with_store(|store| {
            let tree = store.tree();
            let rows = tree.visible_rows(None);
            let placement = match hovered {
                Some((id, fraction)) => {
                    let index = rows.iter().position(|row| row.id == id)?;
                    drop_placement(&rows, index, fraction)?
                }
                // Below the last row is the end of the top level -- provided
                // that row is the end of the tree, and not merely the last one
                // that fits on screen.
                None => {
                    let (last_id, bottom) = last_drawn?;
                    let at_end = rows.last().map(|row| row.id) == Some(last_id);
                    if !at_end || y < bottom as isize {
                        return None;
                    }
                    Placement::LastIn(None)
                }
            };
            tree.can_move(dragged, placement).then_some(placement)
        })
    }

    /// The button came up on a press that began on a node. Drop the node where
    /// the drag left it -- or, if it never moved far enough to be a drag, carry
    /// out the click that the press put off.
    pub fn finish_sidebar_node_press(&mut self, id: NodeId, context: &dyn WindowOps) {
        match self.sidebar.drag.take() {
            Some(NodeDrag {
                target: Some(target),
                ..
            }) => {
                with_store(|store| store.mutate(|tree| tree.move_node(id, target)));
                self.invalidate_sidebar();
            }
            // Let go somewhere it cannot go: nothing moves, but the marker has
            // to come off.
            Some(NodeDrag { target: None, .. }) => context.invalidate(),
            None => self.select_session_node(id),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn a_wsl_session_can_be_shown_in_explorer() {
        use MenuAction::*;
        let mut news = new_session_actions();
        news.push(NewFolder);
        let mut wsl = news.clone();
        wsl.extend([OpenInExplorer, Rename, Edit, Delete]);
        let mut other = news.clone();
        other.extend([Rename, Edit, Delete]);
        assert_eq!(node_menu_items(Some(true)), wsl);
        assert_eq!(node_menu_items(Some(false)), other);
        assert_eq!(node_menu_items(None), news);
        assert_eq!(OpenInExplorer.group(), 1);
        assert!(!OpenInExplorer.danger());
        assert_eq!(OpenInExplorer.label(), "在资源管理器中打开");
    }

    #[test]
    fn delete_is_the_only_dangerous_session_menu_item() {
        use MenuAction::*;
        for action in [NewSession, NewSshSession, NewFolder, Rename, Edit] {
            assert!(!action.danger(), "{:?}", action);
        }
        assert!(Delete.danger());
        assert!(!NewWslSession.danger());
        assert_eq!(
            [
                NewSession,
                NewSshSession,
                NewWslSession,
                NewFolder,
                Rename,
                Edit,
                Delete
            ]
            .map(|a| a.group()),
            [0, 0, 0, 0, 1, 1, 2]
        );
        assert_eq!(NewWslSession.label(), "新建 WSL 会话");
    }

    #[test]
    fn the_add_button_drops_down_every_kind_of_session_at_the_top_level() {
        let menu = add_menu_after_press(None, 180., 30.).expect("a press on + opens its menu");
        let mut kinds = vec![MenuAction::NewSession, MenuAction::NewSshSession];
        // WSL is only there on Windows.
        if cfg!(windows) {
            kinds.push(MenuAction::NewWslSession);
        }
        assert_eq!(menu.items, kinds);
        assert_eq!(new_session_actions(), kinds);
        assert_eq!(menu.target, None);
        assert_eq!((menu.x, menu.y), (180., 30.));
        assert!(menu.from_add_button);
    }

    #[test]
    fn pressing_the_add_button_again_closes_its_menu() {
        let open = add_menu_after_press(None, 180., 30.).expect("a press on + opens its menu");
        assert_eq!(add_menu_after_press(Some(&open), 180., 30.), None);
    }

    #[test]
    fn the_add_button_replaces_a_right_click_menu_with_its_own() {
        let right_click = ContextMenu {
            target: None,
            x: 40.,
            y: 300.,
            items: vec![
                MenuAction::NewSession,
                MenuAction::NewSshSession,
                MenuAction::NewFolder,
            ],
            from_add_button: false,
        };
        let menu = add_menu_after_press(Some(&right_click), 180., 30.)
            .expect("a press on + opens its menu over a right click menu");
        assert!(menu.from_add_button);
        assert_eq!((menu.x, menu.y), (180., 30.));
    }

    #[test]
    fn the_tree_starts_below_the_header_the_totals_and_the_search_box() {
        assert_eq!(SESSIONS_HEADER_ROWS, 3);
        assert_eq!(SESSIONS_SEARCH_ROW, 2);
        assert_eq!(tree_row_on_screen(0), 3);
        assert_eq!(tree_row_on_screen(5), 8);
    }

    #[test]
    fn the_rail_is_46_pixels_at_96_dpi_and_scales() {
        assert_eq!(rail_width(96.), 46.);
        assert_eq!(rail_width(120.), 57.5);
    }

    #[test]
    fn a_paste_into_a_sidebar_field_keeps_only_its_first_line() {
        assert_eq!(first_line("/etc/nginx\nrm -rf /tmp/x\n"), "/etc/nginx");
        assert_eq!(first_line("/srv/app\r\n"), "/srv/app");
        assert_eq!(first_line("plain"), "plain");
        assert_eq!(first_line(""), "");
    }
}
