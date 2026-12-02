//! Drawing for the session sidebar.
//!
//! The sidebar occupies the left portion of `border.left`; see
//! `render/borders.rs` for how that space is carved out.

use crate::sessions::store::with_store;
use crate::sessions::tabs::{
    running_count, session_tabs, tab_totals, tree_lines, Activity, SessionTab, TreeLine,
    RUNNING_MARK, WAITING_MARK,
};
use crate::sessions::{visible_range, NodeId, Placement, RowKind, SidebarPage, VisibleRow};
use crate::termwindow::box_model::*;
use crate::termwindow::sidebar::{
    tree_row_on_screen, ContextMenu, MenuAction, SidebarFocus, SESSIONS_SEARCH_ROW,
    SIDEBAR_LINE_HEIGHT,
};
use crate::termwindow::text_edit::segment_elements;
use crate::termwindow::theme::{
    fill, icon, lin, menu_height, menu_item_hover, menu_rows, palette, px, rounded,
    row_side_colors, MenuEntry, MenuRow,
};
use crate::termwindow::UIItemType;
use crate::utilsprites::RenderMetrics;
use ::window::{Rect, RectF};
use config::{Dimension, DimensionContext};
use std::collections::HashMap;
use std::rc::Rc;
use wezterm_font::LoadedFont;
use window::color::LinearRgba;

/// Width of the drag-to-resize strip along the sidebar's right edge.
const RESIZE_HANDLE_WIDTH: f32 = 4.;

/// Indent per tree level, in cells.
const INDENT_CELLS: f32 = 1.5;

/// What a tree row is, for its icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowIcon {
    Folder,
    Ssh,
    Wsl,
    Local,
}

impl RowIcon {
    fn glyph(self) -> (&'static str, u32) {
        match self {
            Self::Folder => (icon::FOLDER, palette::ICON_FOLDER),
            Self::Ssh => (icon::SERVER, palette::ICON_SSH),
            Self::Wsl => (icon::LINUX, palette::ICON_WSL),
            Self::Local => (icon::TERMINAL, palette::ICON_LOCAL),
        }
    }
}

/// What a tree row says about the terminals under it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RowCounts {
    /// Tabs working right now.
    running: usize,
    /// Tabs open; only on a session's own row.
    total: usize,
    /// Whether a session's tabs are listed under it; None when it has none
    /// to list.
    open: Option<bool>,
}

/// The two nested boxes of a field: an edge `edge` drawn as a one pixel
/// ring around `inner`. The pair fits in one sidebar row.
fn field_box(font: &Rc<LoadedFont>, inner: Element, edge: LinearRgba, dpi: f32) -> Element {
    let one = px(dpi, 1.).max(1.).floor();
    Element::new(font, ElementContent::Children(vec![inner]))
        .display(DisplayType::Block)
        .padding(BoxDimension::new(Dimension::Pixels(one)))
        .border_corners(Some(rounded(px(dpi, 6.))))
        .colors(fill(edge, edge))
}

/// A row's fill and text colour.
fn row_fill(selected: bool) -> (u32, u32) {
    if selected {
        (palette::ROW_SELECTED, palette::TEXT_STRONG)
    } else {
        (palette::PANEL, palette::TEXT)
    }
}

/// A run of text over whatever is behind it; `color` may be inherited, so
/// that it follows its row's hover colour. No background of its own: a
/// square one would cover the row's rounded corners.
pub(crate) fn text_run(font: &Rc<LoadedFont>, text: String, color: InheritableColor) -> Element {
    Element::new(font, ElementContent::Text(text)).colors(ElementColors {
        border: BorderColor::default(),
        bg: LinearRgba::TRANSPARENT.into(),
        text: color,
    })
}

impl crate::TermWindow {
    pub(crate) fn sidebar_font(&self) -> anyhow::Result<(Rc<LoadedFont>, RenderMetrics)> {
        let font = self.fonts.title_font()?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());
        Ok((font, metrics))
    }

    /// Height of one row. Shared with `sidebar_row_capacity` so that the number
    /// of rows we lay out matches the number we claim to have room for.
    pub fn sidebar_row_height(&self) -> f32 {
        let cell_height = match self.sidebar_font() {
            Ok((_, metrics)) => metrics.cell_size.height as f32,
            Err(_) => self.render_metrics.cell_size.height as f32,
        };
        cell_height * SIDEBAR_LINE_HEIGHT as f32
    }

    /// The sidebar's rectangle, in window coordinates.
    ///
    /// It sits at the left of `border.left`, inboard of any decorative window
    /// frame border, and spans the full height of the window so that the tab
    /// bar starts to its right.
    pub fn sidebar_bounds(&self) -> RectF {
        let border = self.get_os_border();
        let width = self.sidebar_width();
        // The status bar sits to the right of the sidebar, not under it.
        let bottom = border.bottom.get() as f32 - self.status_bar_pixel_height();
        euclid::rect(
            (border.left.get() as f32 - width).max(0.),
            border.top.get() as f32,
            width,
            (self.dimensions.pixel_height as f32 - border.top.get() as f32 - bottom).max(0.),
        )
    }

    /// The page tab rail down the sidebar's left edge.
    pub fn sidebar_rail_bounds(&self) -> RectF {
        let bounds = self.sidebar_bounds();
        euclid::rect(
            bounds.min_x(),
            bounds.min_y(),
            self.sidebar_rail_width().min(bounds.width()),
            bounds.height(),
        )
    }

    /// The panel to the right of the rail, showing the current page; zero
    /// width while collapsed.
    pub fn sidebar_panel_bounds(&self) -> RectF {
        let bounds = self.sidebar_bounds();
        let rail = self.sidebar_rail_width().min(bounds.width());
        euclid::rect(
            bounds.min_x() + rail,
            bounds.min_y(),
            bounds.width() - rail,
            bounds.height(),
        )
    }

    /// The rectangle of the sidebar field that currently has the keyboard, in
    /// window coordinates, for positioning the IME candidate window.
    ///
    /// Returns None when the sidebar does not own the keyboard, which is the
    /// signal to fall back to the terminal cursor.
    pub fn sidebar_text_cursor_rect(&self) -> Option<Rect> {
        // Only the page that is showing can hold the focus: switching pages
        // releases it.
        if !self.sidebar_is_expanded() {
            return None;
        }

        let focus = self.sidebar.focus.clone()?;
        let bounds = self.sidebar_panel_bounds();
        let row_height = self.sidebar_row_height();

        // The session page has its title, the counts of every session, then
        // the search box, then the tree; the file page starts with its path
        // bar.
        let row = match focus {
            SidebarFocus::FilesPath => 0,
            SidebarFocus::Search => SESSIONS_SEARCH_ROW,
            SidebarFocus::Rename(id) => {
                let search = self.sidebar.search.clone();
                let index = with_store(|store| {
                    let tree = store.tree();
                    let filter = tree.matching_ids(&search);
                    tree_lines(tree.visible_rows(filter.as_ref()), |id| {
                        self.open_session_tabs(id)
                    })
                    .iter()
                    .position(|line| matches!(line, TreeLine::Node(r) if r.id == id))
                });
                match index {
                    // Scrolled out of view; anchor at the top rather than
                    // placing the candidate window off screen.
                    None => 0,
                    Some(index) => {
                        tree_row_on_screen(index.saturating_sub(self.sidebar.scroll_offset))
                    }
                }
            }
        };

        Some(euclid::rect(
            bounds.min_x() as isize,
            (bounds.min_y() + row as f32 * row_height) as isize,
            bounds.width() as isize,
            row_height as isize,
        ))
    }

    pub fn paint_sidebar(&mut self) -> anyhow::Result<()> {
        if !self.sidebar_is_enabled() {
            return Ok(());
        }

        // Rebuilding this every frame re-shapes every row's text, which is not
        // cheap; the fancy tab bar caches its computed element for the same
        // reason. The generation guards against edits made from an overlay,
        // which never reach `invalidate_sidebar`.
        let generation = (
            with_store(|store| store.generation()),
            crate::sessions::ssh::with_ssh_hosts(|store| store.generation()),
            self.files.generation,
        );
        let stale = match &self.sidebar_computed {
            Some((cached, _)) => *cached != generation,
            None => true,
        };
        if stale {
            let computed = self.build_sidebar()?;
            self.sidebar_computed = Some((generation, computed));
        }

        let computed = self
            .sidebar_computed
            .take()
            .expect("just populated the sidebar cache");
        for element in &computed.1 {
            let mut ui_items = element.ui_items();
            let gl_state = self.render_state.as_ref().unwrap();
            self.render_element(element, gl_state, None)?;
            self.ui_items.append(&mut ui_items);
        }
        self.sidebar_computed = Some(computed);
        self.paint_sidebar_drop_target()
    }

    /// Show where a node being dragged would land: a line across the gap it
    /// would go into, indented to the level it would go in at, or a box around
    /// the folder it would go inside.
    ///
    /// Drawn over the cached rows rather than built into them, so following
    /// the pointer costs a repaint, not a rebuild of the tree.
    fn paint_sidebar_drop_target(&self) -> anyhow::Result<()> {
        let target = match self.sidebar.drag.and_then(|drag| drag.target) {
            Some(target) => target,
            None => return Ok(()),
        };

        let (_, metrics) = self.sidebar_font()?;
        let thickness = metrics.underline_height.max(2) as f32;
        let indent = metrics.cell_size.width as f32 * INDENT_CELLS;
        let pad = metrics.cell_size.width as f32 * 0.5;
        let bounds = self.sidebar_panel_bounds();

        // Where each row was drawn in this paint; the ui items were just
        // collected from it.
        let row_rect = |id: NodeId| -> Option<RectF> {
            self.ui_items.iter().find_map(|item| match item.item_type {
                UIItemType::SidebarNode(row) if row == id => Some(euclid::rect(
                    item.x as f32,
                    item.y as f32,
                    item.width as f32,
                    item.height as f32,
                )),
                _ => None,
            })
        };
        // The bottom of a node's row, or of the last of the tabs listed
        // under it: what goes after a session goes after its tabs too.
        let row_bottom = |id: NodeId| -> Option<f32> {
            self.ui_items
                .iter()
                .filter(|item| match item.item_type {
                    UIItemType::SidebarNode(row) => row == id,
                    UIItemType::SidebarTab { session, .. } => session == id,
                    _ => false,
                })
                .map(|item| (item.y + item.height) as f32)
                .reduce(f32::max)
        };
        let depth_of = |id: NodeId| -> usize {
            with_store(|store| {
                store
                    .tree()
                    .visible_rows(None)
                    .iter()
                    .find(|row| row.id == id)
                    .map(|row| row.depth)
                    .unwrap_or(0)
            })
        };
        let line = |y: f32, depth: usize| -> RectF {
            let x = bounds.min_x() + pad + depth as f32 * indent;
            euclid::rect(
                x,
                y - thickness / 2.,
                (bounds.max_x() - pad - x).max(0.),
                thickness,
            )
        };

        // Above the rows, alongside the resize handle; the context menu sits
        // above both, though a press always closes it before a drag can begin.
        const DROP_LAYER: i8 = 11;
        let color = lin(palette::ACCENT);
        let gl_state = self.render_state.as_ref().unwrap();

        let line_at = match target {
            Placement::Before(id) => row_rect(id).map(|rect| line(rect.min_y(), depth_of(id))),
            Placement::After(id) => row_bottom(id).map(|y| line(y, depth_of(id))),
            Placement::LastIn(None) => self
                .ui_items
                .iter()
                .filter(|item| {
                    matches!(
                        item.item_type,
                        UIItemType::SidebarNode(_) | UIItemType::SidebarTab { .. }
                    )
                })
                .last()
                .map(|item| line((item.y + item.height) as f32, 0)),
            // Into a folder: its rounded row lit up in a wash of the accent.
            Placement::LastIn(Some(folder)) => {
                if let Some(rect) = row_rect(folder) {
                    let dpi = self.dimensions.dpi as f32;
                    let block = self.theme_block(
                        folder_drop_rect(rect, dpi),
                        px(dpi, 6.),
                        color.mul_alpha(0.25),
                        DROP_LAYER,
                    )?;
                    self.render_element(&block, gl_state, None)?;
                }
                None
            }
        };

        if let Some(rect) = line_at {
            let layer = gl_state.layer_for_zindex(DROP_LAYER)?;
            let mut layers = layer.quad_allocator();
            self.filled_rectangle(&mut layers, 2, rect, color)?;
        }
        Ok(())
    }

    /// Build the sidebar as a list of independently positioned elements.
    ///
    /// They are returned in draw order, and `resolve_ui_item` hit-tests the
    /// item list in reverse, so the context menu coming last is what makes it
    /// take clicks ahead of the rows underneath it.
    fn build_sidebar(&self) -> anyhow::Result<Vec<ComputedElement>> {
        let (font, metrics) = self.sidebar_font()?;
        let whole = self.sidebar_bounds();
        if whole.width() <= 0. || whole.height() <= 0. {
            return Ok(vec![]);
        }

        let pad = metrics.cell_size.width as f32 * 0.5;
        let capacity = self.sidebar_row_capacity();

        let rail = self.sidebar_rail(&font, &metrics, self.sidebar_rail_bounds())?;
        let bounds = self.sidebar_panel_bounds();
        if !self.sidebar_is_expanded() || bounds.width() <= 0. {
            return Ok(vec![rail]);
        }

        if self.sidebar.page == SidebarPage::Files {
            let mut computed = vec![rail, self.build_files_page(&font, &metrics, bounds, pad)?];
            computed.extend(self.files_transfer_element(&font, &metrics, bounds, pad)?);
            computed.push(self.sidebar_resize_handle(&font, &metrics, bounds)?);
            // Last, so that it takes clicks ahead of the rows under it.
            computed.extend(self.files_menu_element(&font, &metrics)?);
            return Ok(computed);
        }

        // What every session is holding, looked up once: the row under the
        // title adds it all up, a session's row counts its own and lists it
        // when open, and a shut folder counts what is inside it.
        let tabs: HashMap<NodeId, Vec<SessionTab>> = with_store(|store| {
            store
                .tree()
                .sessions_with_names()
                .into_iter()
                .map(|(id, _)| (id, session_tabs(&id.workspace_name())))
                .collect()
        });
        let totals = tab_totals(tabs.values().map(Vec::as_slice));

        let mut children = vec![
            self.sidebar_header_element(&font, bounds.width(), pad),
            self.sidebar_totals_element(&font, bounds.width(), pad, totals),
            self.sidebar_search_element(&font, &metrics, bounds.width()),
        ];

        let search = self.sidebar.search.clone();
        let scroll_offset = self.sidebar.scroll_offset;
        with_store(|store| {
            let tree = store.tree();
            let filter = tree.matching_ids(&search);
            let rows = tree.visible_rows(filter.as_ref());

            if rows.is_empty() {
                // An empty sidebar with no affordance just looks broken; say
                // how to get started, or why the list came back empty.
                let hint = if tree.is_empty() {
                    "右键添加会话"
                } else {
                    "没有匹配的会话"
                };
                children.push(self.sidebar_hint_element(hint, &font, bounds.width(), pad));
                return;
            }

            let open = &self.sidebar.open_sessions;
            let lines = tree_lines(rows, |id| match tabs.get(&id) {
                Some(tabs) if open.contains(&id) => tabs.clone(),
                _ => vec![],
            });

            let range = visible_range(lines.len(), scroll_offset, capacity);
            // Measured once: a session row leaves a gap as wide as this.
            let arrow_width = self
                .files_text_width(&format!("{} ", icon::CHEVRON_RIGHT))
                .unwrap_or(0.);
            // A WSL session gets its own icon; which domains are WSL ones is
            // the config's to say, as it is for the session form.
            let domains = crate::sessions::dirs::Domains::wsl_only(&config::configuration());
            for line in &lines[range] {
                let row = match line {
                    TreeLine::Node(row) => row,
                    TreeLine::Tab {
                        session,
                        depth,
                        tab,
                    } => {
                        children.push(self.sidebar_tab_element(
                            *session,
                            *depth,
                            tab,
                            &font,
                            &metrics,
                            bounds.width(),
                            pad,
                            arrow_width,
                        ));
                        continue;
                    }
                };
                let counts = match row.kind {
                    RowKind::Session => {
                        let tabs = tabs.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
                        RowCounts {
                            running: running_count(tabs),
                            total: tabs.len(),
                            open: (!tabs.is_empty()).then(|| open.contains(&row.id)),
                        }
                    }
                    // A shut folder hides its sessions, and with them their
                    // rows' counts; it says how many tabs are working inside.
                    RowKind::Folder { expanded: false } => RowCounts {
                        running: tree
                            .find(row.id)
                            .map(|folder| folder.session_ids())
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|id| tabs.get(&id))
                            .map(|tabs| running_count(tabs))
                            .sum(),
                        ..RowCounts::default()
                    },
                    RowKind::Folder { expanded: true } => RowCounts::default(),
                };
                let row_icon = match row.kind {
                    RowKind::Folder { .. } => RowIcon::Folder,
                    RowKind::Session => {
                        let spawn_domain = match tree.find(row.id).map(|node| &node.kind) {
                            Some(wezterm_sessions::tree::NodeKind::Session { spawn }) => {
                                Some(&spawn.domain)
                            }
                            _ => None,
                        };
                        let has_host = crate::sessions::ssh::with_ssh_hosts(|hosts| {
                            hosts.get(row.id).is_some()
                        });
                        match spawn_domain {
                            _ if crate::sessions::ssh::ssh_node(row.id, spawn_domain, has_host) => {
                                RowIcon::Ssh
                            }
                            Some(config::keyassignment::SpawnTabDomain::DomainName(name))
                                if domains.is_wsl(name) =>
                            {
                                RowIcon::Wsl
                            }
                            Some(config::keyassignment::SpawnTabDomain::DefaultDomain)
                                if domains.is_wsl("") =>
                            {
                                RowIcon::Wsl
                            }
                            _ => RowIcon::Local,
                        }
                    }
                };
                children.push(self.sidebar_row_element(
                    row,
                    row_icon,
                    counts,
                    &font,
                    &metrics,
                    bounds.width(),
                    pad,
                    arrow_width,
                ));
            }
        });

        let mut computed = vec![
            rail,
            self.sidebar_panel(
                children,
                Some(UIItemType::SidebarBackground),
                &font,
                &metrics,
                bounds,
            )?,
        ];

        computed.push(self.sidebar_resize_handle(&font, &metrics, bounds)?);

        if let Some(menu) = self.sidebar.menu.clone() {
            computed.extend(self.sidebar_menu_element(&menu, &font, &metrics)?);
        }

        Ok(computed)
    }

    /// The session page's title row: its name, and buttons for what the
    /// menu over empty space offers most, plus collapsing the sidebar.
    fn sidebar_header_element(&self, font: &Rc<LoadedFont>, width: f32, pad: f32) -> Element {
        let dpi = self.dimensions.dpi as f32;
        let panel = lin(palette::PANEL);
        let button = |glyph: &str, item: UIItemType| {
            Element::new(font, ElementContent::Text(glyph.to_string()))
                .float(Float::Right)
                .item_type(item)
                .padding(BoxDimension {
                    left: Dimension::Pixels(px(dpi, 5.)),
                    right: Dimension::Pixels(px(dpi, 5.)),
                    top: Dimension::Pixels(0.),
                    bottom: Dimension::Pixels(0.),
                })
                .border_corners(Some(rounded(px(dpi, 6.))))
                .colors(fill(panel, lin(palette::TEXT_MUTED)))
                .hover_colors(Some(fill(
                    lin(palette::ROW_HOVER),
                    lin(palette::TEXT_STRONG),
                )))
        };
        // Floats stack from the right edge in the order given.
        let children = vec![
            Element::new(font, ElementContent::Text("会话".to_string()))
                .colors(fill(panel, lin(palette::TEXT_MUTED))),
            // The only always-visible way to collapse the sidebar; the key
            // assignment deliberately has no default binding.
            button(icon::CHEVRON_LEFT, UIItemType::SidebarCollapseToggle),
            button(
                icon::NEW_FOLDER,
                UIItemType::SidebarHeaderAction(MenuAction::NewFolder),
            ),
            button(icon::ADD, UIItemType::SidebarAddMenu),
        ];
        Element::new(font, ElementContent::Children(children))
            .display(DisplayType::Block)
            .line_height(Some(SIDEBAR_LINE_HEIGHT))
            .padding(BoxDimension {
                left: Dimension::Pixels(pad + px(dpi, 6.)),
                right: Dimension::Pixels(px(dpi, 4.)),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .min_width(Some(Dimension::Pixels(
                (width - pad - px(dpi, 10.)).max(0.),
            )))
            .colors(fill(panel, lin(palette::TEXT_MUTED)))
    }

    /// The row under the session page's title: how many tabs are working
    /// (◑) and how many are open (●), every session added up, whether its
    /// row is on screen, folded away or left out by the search. The rows
    /// below count only their own, and a folded folder only its sessions'
    /// working ones.
    ///
    /// Laid out like a tree row, so that the counts line up with theirs,
    /// but not one: it neither lights up under the mouse nor takes clicks.
    /// `totals` is (working, open), as `tab_totals` adds them up.
    fn sidebar_totals_element(
        &self,
        font: &Rc<LoadedFont>,
        width: f32,
        pad: f32,
        totals: (usize, usize),
    ) -> Element {
        let dpi = self.dimensions.dpi as f32;
        let panel = lin(palette::PANEL);
        let widths = row_widths(dpi, width, 0., pad);
        let label = text_run(
            font,
            "全部会话".to_string(),
            lin(palette::TEXT_MUTED).into(),
        );
        let parts = match self.sidebar_count_pills(font, totals.0, totals.1, true) {
            // As on a tree row: the label stops short of the counts.
            Some((pills, pills_width)) => vec![
                label.max_width(Some(Dimension::Pixels(
                    (widths.content - pills_width - px(dpi, 4.)).max(0.),
                ))),
                pills.float(Float::Right),
            ],
            None => vec![label],
        };
        Element::new(font, ElementContent::Children(parts))
            .display(DisplayType::Block)
            .line_height(Some(SIDEBAR_LINE_HEIGHT))
            .margin(BoxDimension {
                left: Dimension::Pixels(widths.margin),
                right: Dimension::Pixels(widths.margin),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .padding(BoxDimension {
                left: Dimension::Pixels(pad),
                right: Dimension::Pixels(pad),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            // The tree rows' accent bar, in the panel's colour: the same
            // room taken, so that the counts end where theirs do.
            .border(BoxDimension {
                left: Dimension::Pixels(Self::sidebar_row_bar(dpi)),
                right: Dimension::Pixels(0.),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .min_width(Some(Dimension::Pixels(widths.content)))
            .max_width(Some(Dimension::Pixels(widths.box_max)))
            .colors(ElementColors {
                border: BorderColor {
                    left: panel,
                    top: panel,
                    right: panel,
                    bottom: panel,
                },
                bg: panel.into(),
                text: lin(palette::TEXT_MUTED).into(),
            })
    }

    fn sidebar_search_element(
        &self,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        width: f32,
    ) -> Element {
        let field = SidebarFocus::Search;
        let focused = self.sidebar.focus.as_ref() == Some(&field);

        // A focused box always shows its cursor: without it a focused but
        // empty search box would look identical to an idle one -- which
        // matters, because while it is focused the terminal is not receiving
        // any keystrokes.
        let (runs, text_color) = match (focused, self.sidebar.search.is_empty()) {
            (false, true) => (
                vec![Element::new(
                    font,
                    ElementContent::Text("搜索会话".to_string()),
                )],
                palette::TEXT_HINT,
            ),
            (true, _) | (false, false) => (
                segment_elements(
                    font,
                    self.sidebar_field_view(&field).segments(),
                    self.dimensions.dpi as f32,
                ),
                if focused {
                    palette::TEXT_STRONG
                } else {
                    palette::TEXT
                },
            ),
        };

        let raised = lin(palette::RAISED);
        let parts = vec![
            Element::new(font, ElementContent::Text(format!("{} ", icon::SEARCH)))
                .colors(fill(raised, lin(palette::TEXT_FAINT))),
            Element::new(font, ElementContent::Children(runs))
                .colors(fill(raised, lin(text_color)))
                .item_type(UIItemType::SidebarFieldText(field)),
        ];
        self.sidebar_field(font, metrics, parts, focused, width)
            .item_type(UIItemType::SidebarSearch)
    }

    /// A one-line input box in the panel: a rounded well ringed in the
    /// input edge colour, or the accent while it has the keyboard. Ring,
    /// margin and padding come out of the row's height rather than adding to
    /// it: the rows below are counted, and the IME placed, in whole rows.
    pub(crate) fn sidebar_field(
        &self,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        parts: Vec<Element>,
        focused: bool,
        width: f32,
    ) -> Element {
        let dpi = self.dimensions.dpi as f32;
        let one = px(dpi, 1.).max(1.).floor();
        let gap = px(dpi, 2.).floor();
        let cell = metrics.cell_size.height as f64;
        let inner_height = if cell > 0. {
            SIDEBAR_LINE_HEIGHT - f64::from(2. * one + 2. * gap) / cell
        } else {
            SIDEBAR_LINE_HEIGHT
        };
        let margin = px(dpi, 6.);
        let inner = Element::new(font, ElementContent::Children(parts))
            .display(DisplayType::Block)
            .line_height(Some(inner_height))
            .padding(BoxDimension {
                left: Dimension::Pixels(px(dpi, 6.)),
                right: Dimension::Pixels(px(dpi, 6.)),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .border_corners(Some(rounded(px(dpi, 5.))))
            .min_width(Some(Dimension::Pixels(self.sidebar_field_room(width))))
            .colors(fill(lin(palette::RAISED), lin(palette::TEXT)));
        let edge = if focused {
            lin(palette::ACCENT)
        } else {
            lin(palette::INPUT_EDGE)
        };
        field_box(font, inner, edge, dpi).margin(BoxDimension {
            left: Dimension::Pixels(margin),
            right: Dimension::Pixels(margin),
            top: Dimension::Pixels(gap),
            bottom: Dimension::Pixels(gap),
        })
    }

    /// Room for text inside a `sidebar_field` across a panel `width` wide.
    pub(crate) fn sidebar_field_room(&self, width: f32) -> f32 {
        let dpi = self.dimensions.dpi as f32;
        let one = px(dpi, 1.).max(1.).floor();
        (width - px(dpi, 6.) * 2. - px(dpi, 6.) * 2. - one * 2.).max(0.)
    }

    /// A row of the panel: inset, rounded, lit under the pointer, and when
    /// `selected` filled with the selection colour and marked by an accent
    /// bar down its left side. `indent` shifts the content, not the row.
    pub(crate) fn sidebar_row_shell(
        &self,
        font: &Rc<LoadedFont>,
        parts: Vec<Element>,
        item_type: UIItemType,
        selected: bool,
        indent: f32,
        width: f32,
        pad: f32,
    ) -> Element {
        let dpi = self.dimensions.dpi as f32;
        let (bg, fg) = row_fill(selected);
        let (bg, fg) = (lin(bg), lin(fg));
        let widths = row_widths(dpi, width, indent, pad);
        let margin = widths.margin;
        // The selected row's accent bar is its left border; other rows draw
        // that border in their own fill, so that nothing shifts.
        let bar = Self::sidebar_row_bar(dpi);
        let edge = if selected { lin(palette::ACCENT) } else { bg };
        Element::new(font, ElementContent::Children(parts))
            .display(DisplayType::Block)
            .line_height(Some(SIDEBAR_LINE_HEIGHT))
            .item_type(item_type)
            .margin(BoxDimension {
                left: Dimension::Pixels(margin),
                right: Dimension::Pixels(margin),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .padding(BoxDimension {
                left: Dimension::Pixels(pad + indent),
                right: Dimension::Pixels(pad),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .border(BoxDimension {
                left: Dimension::Pixels(bar),
                right: Dimension::Pixels(0.),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .border_corners(Some(rounded(px(dpi, 6.))))
            // Held to exactly the panel: the margins are not counted against
            // the room a box may take, so without the cap a part floated right
            // pushes the row past the panel's edge.
            .min_width(Some(Dimension::Pixels(widths.content)))
            .max_width(Some(Dimension::Pixels(widths.box_max)))
            .colors(ElementColors {
                border: BorderColor {
                    left: edge,
                    top: bg,
                    right: bg,
                    bottom: bg,
                },
                bg: bg.into(),
                text: fg.into(),
            })
            .hover_colors(if selected {
                None
            } else {
                Some(fill(lin(palette::ROW_HOVER), lin(palette::TEXT_STRONG)))
            })
    }

    fn sidebar_row_bar(dpi: f32) -> f32 {
        px(dpi, 2.).max(1.).floor()
    }

    /// Room for a row's content across a panel `width` wide.
    pub(crate) fn sidebar_row_room(&self, width: f32, indent: f32, pad: f32) -> f32 {
        row_widths(self.dimensions.dpi as f32, width, indent, pad).content
    }

    /// The panel's background with `children` stacked down it.
    ///
    /// `item_type` is what a click on the empty area below them hits.
    pub(crate) fn sidebar_panel(
        &self,
        children: Vec<Element>,
        item_type: Option<UIItemType>,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        bounds: RectF,
    ) -> anyhow::Result<ComputedElement> {
        let mut container = Element::new(font, ElementContent::Children(children))
            .display(DisplayType::Block)
            .min_width(Some(Dimension::Pixels(bounds.width())))
            .min_height(Some(Dimension::Pixels(bounds.height())))
            .colors(ElementColors {
                border: BorderColor::default(),
                bg: lin(palette::PANEL).into(),
                text: lin(palette::TEXT).into(),
            });
        if let Some(item_type) = item_type {
            container = container.item_type(item_type);
        }

        self.compute_element(
            &LayoutContext {
                height: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: bounds.height(),
                    pixel_cell: metrics.cell_size.height as f32,
                },
                width: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: bounds.max_x(),
                    pixel_cell: metrics.cell_size.width as f32,
                },
                bounds,
                metrics,
                gl_state: self.render_state.as_ref().unwrap(),
                zindex: 10,
            },
            &container,
        )
    }

    /// The column of page tabs down the sidebar's left edge: an icon over a
    /// short label, the current page lit and marked by an accent bar.
    ///
    /// It is all that is left when the sidebar is collapsed, so a click on
    /// either tab brings the panel back on that page.
    fn sidebar_rail(
        &self,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        bounds: RectF,
    ) -> anyhow::Result<ComputedElement> {
        use crate::termwindow::theme::{icon, lin, palette, px, rounded};
        let expanded = self.sidebar_is_expanded();
        let dpi = self.dimensions.dpi as f32;
        let context = LayoutContext {
            height: DimensionContext {
                dpi: self.dimensions.dpi as f32,
                pixel_max: bounds.height(),
                pixel_cell: metrics.cell_size.height as f32,
            },
            width: DimensionContext {
                dpi: self.dimensions.dpi as f32,
                pixel_max: bounds.max_x(),
                pixel_cell: metrics.cell_size.width as f32,
            },
            bounds,
            metrics,
            gl_state: self.render_state.as_ref().unwrap(),
            zindex: 10,
        };
        // box_model has no centring, so each glyph is padded in by half of
        // what it leaves of the rail. Its width comes from shaping it: CJK
        // advances in the title font are not a whole number of its cells.
        let glyph_width = |text: &str| -> f32 {
            self.compute_element(
                &context,
                &Element::new(font, ElementContent::Text(text.to_string())),
            )
            .map(|e| e.bounds.width())
            .unwrap_or(0.)
        };

        // Each tab sits inset in the rail, with a bar's width of border down
        // its left side that only the current tab colours in.
        let margin = px(dpi, 3.).floor();
        let bar = px(dpi, 3.).floor();
        let inner = (bounds.width() - margin * 2. - bar).max(0.);
        let line = |text: &str| {
            let side = ((inner - glyph_width(text)) / 2.).max(0.).floor();
            Element::new(font, ElementContent::Text(text.to_string()))
                .display(DisplayType::Block)
                .padding(BoxDimension {
                    left: Dimension::Pixels(side),
                    right: Dimension::Pixels(0.),
                    top: Dimension::Pixels(0.),
                    bottom: Dimension::Pixels(0.),
                })
                .colors(ElementColors {
                    border: BorderColor::default(),
                    bg: InheritableColor::Inherited,
                    text: InheritableColor::Inherited,
                })
        };

        let tabs = [
            (SidebarPage::Sessions, icon::TERMINAL, "会话"),
            (SidebarPage::Files, icon::FOLDER_OPEN, "文件"),
        ]
        .iter()
        .map(|&(page, glyph, label)| {
            // Marked only while the panel is actually showing it.
            let current = expanded && self.sidebar.page == page;
            let (bg, fg, edge) = if current {
                (
                    lin(palette::RAIL_ACTIVE),
                    lin(palette::TEXT_STRONG),
                    lin(palette::ACCENT),
                )
            } else {
                let base = lin(palette::BASE);
                (base, lin(palette::RAIL_TEXT), base)
            };
            let hover = lin(palette::ROW_HOVER);
            Element::new(
                font,
                ElementContent::Children(vec![line(glyph), line(label)]),
            )
            .display(DisplayType::Block)
            .item_type(UIItemType::SidebarPageTab(page))
            .margin(BoxDimension {
                left: Dimension::Pixels(margin),
                right: Dimension::Pixels(margin),
                top: Dimension::Pixels(margin),
                bottom: Dimension::Pixels(0.),
            })
            .padding(BoxDimension {
                left: Dimension::Pixels(0.),
                right: Dimension::Pixels(0.),
                top: Dimension::Cells(0.3),
                bottom: Dimension::Cells(0.3),
            })
            .border(BoxDimension {
                left: Dimension::Pixels(bar),
                right: Dimension::Pixels(0.),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            // The corners take the top and bottom border colour, so those
            // stay the fill while the left one is the bar.
            .border_corners(Some(rounded(px(dpi, 6.))))
            .min_width(Some(Dimension::Pixels(inner)))
            .colors(ElementColors {
                border: BorderColor {
                    left: edge,
                    top: bg,
                    right: bg,
                    bottom: bg,
                },
                bg: bg.into(),
                text: fg.into(),
            })
            .hover_colors(if current {
                None
            } else {
                Some(ElementColors {
                    border: BorderColor::new(hover),
                    bg: hover.into(),
                    text: lin(palette::TEXT).into(),
                })
            })
        })
        .collect();

        let rail = Element::new(font, ElementContent::Children(tabs))
            .display(DisplayType::Block)
            .min_width(Some(Dimension::Pixels(bounds.width())))
            .min_height(Some(Dimension::Pixels(bounds.height())))
            .colors(ElementColors {
                border: BorderColor::default(),
                bg: lin(palette::BASE).into(),
                text: lin(palette::RAIL_TEXT).into(),
            });

        self.compute_element(&context, &rail)
    }

    /// A non-interactive line of hint text in place of content, such as
    /// "右键添加会话"; broken into as many lines as the panel's width needs.
    pub(crate) fn sidebar_hint_element(
        &self,
        text: &str,
        font: &Rc<LoadedFont>,
        width: f32,
        pad: f32,
    ) -> Element {
        let dpi = self.dimensions.dpi as f32;
        let indent = px(dpi, 6.);
        let room = hint_text_room(dpi, width, pad);
        let line = |text: String| {
            Element::new(font, ElementContent::Text(text))
                .display(DisplayType::Block)
                .line_height(Some(SIDEBAR_LINE_HEIGHT))
                .padding(BoxDimension {
                    left: Dimension::Pixels(pad + indent),
                    right: Dimension::Pixels(pad),
                    top: Dimension::Pixels(0.),
                    bottom: Dimension::Pixels(0.),
                })
                .min_width(Some(Dimension::Pixels(room)))
                .colors(fill(lin(palette::PANEL), lin(palette::TEXT_HINT)))
        };
        let mut lines = self.files_wrap(text, room);
        if lines.len() == 1 {
            return line(lines.remove(0));
        }
        Element::new(
            font,
            ElementContent::Children(lines.into_iter().map(line).collect()),
        )
        .display(DisplayType::Block)
    }

    fn sidebar_row_element(
        &self,
        row: &VisibleRow,
        row_icon: RowIcon,
        counts: RowCounts,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        width: f32,
        pad: f32,
        arrow_width: f32,
    ) -> Element {
        let dpi = self.dimensions.dpi as f32;
        let renaming = self.sidebar.focus == Some(SidebarFocus::Rename(row.id));
        let selected = renaming || self.sidebar.selected == Some(row.id);

        // A node whose last launch failed is drawn in red, so that clicking it
        // and getting nothing doesn't just look like the sidebar is broken.
        let name_color = if self.sidebar.failed.contains(&row.id) {
            lin(palette::DANGER).into()
        } else {
            InheritableColor::Inherited
        };

        let name = if renaming {
            let field = SidebarFocus::Rename(row.id);
            let runs = segment_elements(
                font,
                self.sidebar_field_view(&field).segments(),
                self.dimensions.dpi as f32,
            );
            // The runs inherit their colour from this, and an inherited
            // colour only goes down one level: so not inherited here, but
            // the colour of the row, which is selected while it is renamed.
            let text = match name_color {
                InheritableColor::Inherited => lin(row_fill(true).1).into(),
                color => color,
            };
            Element::new(font, ElementContent::Children(runs))
                .colors(ElementColors {
                    border: BorderColor::default(),
                    bg: LinearRgba::TRANSPARENT.into(),
                    text,
                })
                .item_type(UIItemType::SidebarFieldText(field))
        } else {
            text_run(font, row.name.to_string(), name_color)
        };

        let chevron = match (row.kind, counts.open) {
            (RowKind::Folder { expanded: true }, _) | (RowKind::Session, Some(true)) => {
                Some(icon::CHEVRON_DOWN)
            }
            (RowKind::Folder { expanded: false }, _) | (RowKind::Session, Some(false)) => {
                Some(icon::CHEVRON_RIGHT)
            }
            (RowKind::Session, None) => None,
        };
        let (_, arrow_color) = row_side_colors(selected);
        let chevron = match chevron {
            // A click anywhere on a folder's row folds it; on a session's row
            // it switches to the session, so its tabs fold on the arrow.
            Some(chevron) if row.kind == RowKind::Session => {
                text_run(font, format!("{chevron} "), lin(arrow_color).into())
                    .item_type(UIItemType::SidebarSessionToggle(row.id))
            }
            Some(chevron) => text_run(font, format!("{chevron} "), lin(arrow_color).into()),
            // A gap as wide as the arrow, so that names line up under
            // folders. (Transparent text would still be drawn.)
            None => text_run(font, String::new(), InheritableColor::Inherited)
                .min_width(Some(Dimension::Pixels(arrow_width))),
        };
        let (glyph, glyph_color) = row_icon.glyph();
        let indent = row.depth as f32 * metrics.cell_size.width as f32 * INDENT_CELLS;

        // How many tabs are working, and how many this session is holding.
        // Sessions keep running in the background once opened, so without
        // these there is no way to see what is alive, or busy, behind the
        // tree.
        let pills = self.sidebar_count_pills(font, counts.running, counts.total, false);
        // The counts float over the right end of the row; a long name stops
        // short of them rather than running on underneath.
        let counts_width = pills.as_ref().map_or(0., |(_, width)| *width);
        let name = if counts_width > 0. && !renaming {
            let lead = arrow_width + self.files_text_width(&format!("{glyph} ")).unwrap_or(0.);
            let room = self.sidebar_row_room(width, indent, pad) - lead - counts_width;
            name.max_width(Some(Dimension::Pixels((room - px(dpi, 4.)).max(0.))))
        } else {
            name
        };

        let mut parts = vec![
            chevron,
            text_run(font, format!("{glyph} "), lin(glyph_color).into()),
            name,
        ];

        if let Some((pills, _)) = pills {
            parts.push(pills.float(Float::Right));
        }

        self.sidebar_row_shell(
            font,
            parts,
            UIItemType::SidebarNode(row.id),
            selected,
            indent,
            width,
            pad,
        )
    }

    /// Pills saying how many tabs are working (◑) and how many are open (●),
    /// side by side, and how wide they are together. Unless `zeros` asks
    /// for them, a count of 0 gets no pill, so this is None when both are.
    fn sidebar_count_pills(
        &self,
        font: &Rc<LoadedFont>,
        running: usize,
        open: usize,
        zeros: bool,
    ) -> Option<(Element, f32)> {
        let dpi = self.dimensions.dpi as f32;
        let gap = px(dpi, 4.);
        let mut pills = vec![];
        let mut width = 0.;
        for (mark, color, count) in [
            (RUNNING_MARK, palette::ACCENT, running),
            (icon::DOT, palette::OK, open),
        ] {
            if count == 0 && !zeros {
                continue;
            }
            let mut pill = Element::new(
                font,
                ElementContent::Children(vec![
                    text_run(font, format!("{mark} "), lin(color).into()),
                    text_run(font, format!("{count}"), lin(palette::TEXT).into()),
                ]),
            )
            .padding(BoxDimension {
                left: Dimension::Pixels(px(dpi, 6.)),
                right: Dimension::Pixels(px(dpi, 6.)),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .border_corners(Some(rounded(px(dpi, 7.))))
            .colors(fill(lin(palette::PILL), lin(palette::TEXT)));
            if !pills.is_empty() {
                pill = pill.margin(BoxDimension {
                    left: Dimension::Pixels(gap),
                    right: Dimension::Pixels(0.),
                    top: Dimension::Pixels(0.),
                    bottom: Dimension::Pixels(0.),
                });
                width += gap;
            }
            width += self
                .files_text_width(&format!("{mark} {count}"))
                .unwrap_or(0.)
                + px(dpi, 12.);
            pills.push(pill);
        }
        if pills.is_empty() {
            return None;
        }
        // One element holding both, so that a row floats a single box:
        // box_model miscounts the room that several floats on a line take.
        let pills = Element::new(font, ElementContent::Children(pills)).colors(ElementColors {
            border: BorderColor::default(),
            bg: LinearRgba::TRANSPARENT.into(),
            text: InheritableColor::Inherited,
        });
        Some((pills, width))
    }

    /// A tab listed under its open session: whether it is working, and its
    /// title as the tab bar shows it.
    fn sidebar_tab_element(
        &self,
        session: NodeId,
        depth: usize,
        tab: &SessionTab,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        width: f32,
        pad: f32,
        arrow_width: f32,
    ) -> Element {
        let muted = || lin(palette::TEXT_MUTED).into();
        let (mark, mark_color, title_color) = match tab.activity {
            Activity::Running => (RUNNING_MARK, palette::ACCENT, InheritableColor::Inherited),
            Activity::Idle => (WAITING_MARK, palette::TEXT_FAINT, muted()),
            Activity::Unknown => (icon::TERMINAL, palette::TEXT_FAINT, muted()),
        };
        let parts = vec![
            // Lined up with the session names one level in.
            text_run(font, String::new(), InheritableColor::Inherited)
                .min_width(Some(Dimension::Pixels(arrow_width))),
            text_run(font, format!("{mark} "), lin(mark_color).into()),
            text_run(font, tab.title.clone(), title_color),
        ];
        let indent = depth as f32 * metrics.cell_size.width as f32 * INDENT_CELLS;
        self.sidebar_row_shell(
            font,
            parts,
            UIItemType::SidebarTab {
                session,
                tab_id: tab.tab_id,
            },
            false,
            indent,
            width,
            pad,
        )
    }

    /// The strip along the right edge that starts a width drag.
    fn sidebar_resize_handle(
        &self,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        bounds: RectF,
    ) -> anyhow::Result<ComputedElement> {
        // While a drag is in flight we draw the strip where the pointer is
        // rather than where the sidebar currently ends, so there is some
        // feedback without resizing every pty on each mouse-move.
        let x = match self.sidebar.pending_width {
            Some(width) => (bounds.min_x() + width - RESIZE_HANDLE_WIDTH).max(bounds.min_x()),
            None => bounds.max_x() - RESIZE_HANDLE_WIDTH,
        };

        let handle_bounds = euclid::rect(x, bounds.min_y(), RESIZE_HANDLE_WIDTH, bounds.height());

        // A hairline divider at rest, over a wider strip that takes the drag;
        // the whole strip lights up while it is being dragged.
        let dragging = self.sidebar.pending_width.is_some();
        let line = px(self.dimensions.dpi as f32, 1.).max(1.).floor();
        let element = Element::new(font, ElementContent::Text(String::new()))
            .display(DisplayType::Block)
            .item_type(UIItemType::SidebarResizeHandle)
            .min_width(Some(Dimension::Pixels(RESIZE_HANDLE_WIDTH - line)))
            .min_height(Some(Dimension::Pixels(handle_bounds.height())))
            .border(BoxDimension {
                left: Dimension::Pixels(0.),
                right: Dimension::Pixels(line),
                top: Dimension::Pixels(0.),
                bottom: Dimension::Pixels(0.),
            })
            .colors(ElementColors {
                border: BorderColor::new(if dragging {
                    lin(palette::ACCENT)
                } else {
                    lin(palette::DIVIDER)
                }),
                bg: if dragging {
                    lin(palette::ACCENT).into()
                } else {
                    lin(palette::PANEL).into()
                },
                text: lin(palette::TEXT).into(),
            });

        self.compute_element(
            &LayoutContext {
                height: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: handle_bounds.height(),
                    pixel_cell: metrics.cell_size.height as f32,
                },
                width: DimensionContext {
                    dpi: self.dimensions.dpi as f32,
                    pixel_max: handle_bounds.max_x(),
                    pixel_cell: metrics.cell_size.width as f32,
                },
                bounds: handle_bounds,
                metrics,
                gl_state: self.render_state.as_ref().unwrap(),
                zindex: 11,
            },
            &element,
        )
    }

    fn sidebar_menu_element(
        &self,
        menu: &ContextMenu,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
    ) -> anyhow::Result<Vec<ComputedElement>> {
        let entries = menu
            .items
            .iter()
            .map(|action| MenuEntry {
                icon: action.icon(),
                label: action.label(),
                group: action.group(),
                danger: action.danger(),
                item: UIItemType::SidebarMenuItem(*action),
            })
            .collect();
        self.sidebar_popup(entries, menu.x, menu.y, font, metrics)
    }

    /// A pop-up menu at (x, y), kept on screen, with its shadow: the
    /// shadow's elements come first, so that the menu is drawn over them.
    pub(crate) fn sidebar_popup(
        &self,
        entries: Vec<MenuEntry>,
        x: f32,
        y: f32,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
    ) -> anyhow::Result<Vec<ComputedElement>> {
        let dpi = self.dimensions.dpi as f32;
        let ring = px(dpi, 1.).max(1.).floor();
        let inner_pad = px(dpi, 4.);
        let item_pad = px(dpi, 9.);
        let sep_height = px(dpi, 9.).round();
        let row_height = self.sidebar_row_height();

        let label_of = |entry: &MenuEntry| format!("{}  {}", entry.icon, entry.label);
        let widest = entries
            .iter()
            .map(|entry| self.files_text_width(&label_of(entry)).unwrap_or(0.))
            .fold(0., f32::max);
        let item_width = widest.ceil() + px(dpi, 12.);
        let rows = menu_rows(entries);
        let menu_width = item_width + item_pad * 2. + inner_pad * 2. + ring * 2.;
        let menu_height = menu_height(&rows, row_height, sep_height, inner_pad) + ring * 2.;

        let raised = lin(palette::RAISED);
        let white = lin(palette::WHITE);
        let children = rows
            .iter()
            .map(|row| match row {
                MenuRow::Item(entry) => {
                    let fg = if entry.danger {
                        lin(palette::DANGER)
                    } else {
                        lin(palette::MENU_TEXT)
                    };
                    // Icon and label both inherit the entry's colours, so that
                    // both turn white under the pointer.
                    Element::new(
                        font,
                        ElementContent::Children(vec![
                            text_run(
                                font,
                                format!("{}  ", entry.icon),
                                InheritableColor::Inherited,
                            ),
                            text_run(font, entry.label.to_string(), InheritableColor::Inherited),
                        ]),
                    )
                    .display(DisplayType::Block)
                    .line_height(Some(SIDEBAR_LINE_HEIGHT))
                    .item_type(entry.item.clone())
                    .padding(BoxDimension {
                        left: Dimension::Pixels(item_pad),
                        right: Dimension::Pixels(item_pad),
                        top: Dimension::Pixels(0.),
                        bottom: Dimension::Pixels(0.),
                    })
                    .border_corners(Some(rounded(px(dpi, 5.))))
                    .min_width(Some(Dimension::Pixels(item_width)))
                    .colors(fill(raised, fg))
                    .hover_colors(Some(fill(lin(menu_item_hover(entry.danger)), white)))
                }
                // A hairline across the middle of its own short row.
                MenuRow::Separator => {
                    let line = px(dpi, 1.).max(1.).floor();
                    let above = ((sep_height - line) / 2.).floor();
                    Element::new(font, ElementContent::Children(vec![]))
                        .display(DisplayType::Block)
                        .margin(BoxDimension {
                            left: Dimension::Pixels(px(dpi, 6.)),
                            right: Dimension::Pixels(px(dpi, 6.)),
                            top: Dimension::Pixels(above),
                            bottom: Dimension::Pixels(sep_height - line - above),
                        })
                        .border(BoxDimension {
                            left: Dimension::Pixels(0.),
                            right: Dimension::Pixels(0.),
                            top: Dimension::Pixels(line),
                            bottom: Dimension::Pixels(0.),
                        })
                        .min_width(Some(Dimension::Pixels(
                            (item_width + item_pad * 2. - px(dpi, 12.)).max(0.),
                        )))
                        .colors(ElementColors {
                            border: BorderColor::new(lin(palette::MENU_SEPARATOR)),
                            bg: LinearRgba::TRANSPARENT.into(),
                            text: raised.into(),
                        })
                }
            })
            .collect();

        // Keep the menu on screen when it is opened near an edge.
        let window_width = self.dimensions.pixel_width as f32;
        let window_height = self.dimensions.pixel_height as f32;
        let x = x.min((window_width - menu_width).max(0.));
        let y = y.min((window_height - menu_height).max(0.));
        let bounds = euclid::rect(x, y, menu_width, menu_height);

        let inner = Element::new(font, ElementContent::Children(children))
            .display(DisplayType::Block)
            .padding(BoxDimension::new(Dimension::Pixels(inner_pad)))
            .border_corners(Some(rounded(px(dpi, 7.))))
            .colors(fill(raised, lin(palette::MENU_TEXT)));
        let element = Element::new(font, ElementContent::Children(vec![inner]))
            .display(DisplayType::Block)
            .item_type(UIItemType::PopupBackground)
            .padding(BoxDimension::new(Dimension::Pixels(ring)))
            .border_corners(Some(rounded(px(dpi, 8.))))
            .colors(fill(lin(palette::CARD_EDGE), lin(palette::MENU_TEXT)));

        let mut computed = self.theme_shadow(bounds, px(dpi, 8.), 12)?;
        computed.push(self.compute_element(
            &LayoutContext {
                height: DimensionContext {
                    dpi,
                    pixel_max: window_height,
                    pixel_cell: metrics.cell_size.height as f32,
                },
                width: DimensionContext {
                    dpi,
                    pixel_max: bounds.max_x(),
                    pixel_cell: metrics.cell_size.width as f32,
                },
                bounds,
                metrics,
                gl_state: self.render_state.as_ref().unwrap(),
                zindex: 12,
            },
            &element,
        )?);
        Ok(computed)
    }
}

/// Where to light up a folder a dragged node would go into: its row as hit
/// tested, which takes in the row's margins, less those margins, so that the
/// wash lies on the rounded row itself.
pub(crate) fn folder_drop_rect(item: RectF, dpi: f32) -> RectF {
    let margin = row_margin(dpi);
    euclid::rect(
        item.min_x() + margin,
        item.min_y(),
        (item.width() - margin * 2.).max(0.),
        item.height(),
    )
}

/// How a sidebar row sits across a panel `width` wide.
#[derive(Debug)]
pub(crate) struct RowWidths {
    /// Inset on each side.
    pub margin: f32,
    /// The room the row's content gets.
    pub content: f32,
    /// The most the row's box may take; with the margins, the panel.
    pub box_max: f32,
}

/// The inset of a sidebar row on each side of the panel.
pub(crate) fn row_margin(dpi: f32) -> f32 {
    px(dpi, 6.)
}

/// Room for the text of a hint line: the panel inside `pad` on both sides
/// and the hint's 6px indent on the left.
pub(crate) fn hint_text_room(dpi: f32, width: f32, pad: f32) -> f32 {
    (width - pad * 2. - px(dpi, 6.)).max(0.)
}

pub(crate) fn row_widths(dpi: f32, width: f32, indent: f32, pad: f32) -> RowWidths {
    let margin = row_margin(dpi);
    let border_and_padding = crate::TermWindow::sidebar_row_bar(dpi) + pad * 2. + indent;
    let content = (width - margin * 2. - border_and_padding).max(0.);
    RowWidths {
        margin,
        content,
        box_max: content + border_and_padding,
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn a_row_is_never_laid_out_wider_than_the_panel() {
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        for dpi in [96., 120., 144.] {
            for (indent, pad) in [(0., 6.), (24., 8.)] {
                let w = row_widths(dpi, 260., indent, pad);
                // The box with its margins fills the panel exactly...
                assert!(near(w.margin * 2. + w.box_max, 260.), "{:?}", w);
                // ...and the most its content may take is the least it gets,
                // so a part floated right can't push it wider.
                let border_and_padding =
                    crate::TermWindow::sidebar_row_bar(dpi) + pad * 2. + indent;
                assert!(near(w.box_max - border_and_padding, w.content), "{:?}", w);
            }
        }
    }

    #[test]
    fn the_drop_box_hugs_the_rounded_row() {
        // The row's ui item spans its margins; the rounded fill sits inside.
        let item: RectF = euclid::rect(10., 20., 200., 24.);
        for dpi in [96., 120.] {
            let inset = px(dpi, 6.);
            assert_eq!(
                folder_drop_rect(item, dpi),
                euclid::rect(10. + inset, 20., 200. - inset * 2., 24.)
            );
        }
        // Never negative.
        let narrow: RectF = euclid::rect(0., 0., 4., 24.);
        assert_eq!(folder_drop_rect(narrow, 96.).width(), 0.);
    }

    #[test]
    fn a_hint_wraps_to_the_room_it_is_drawn_in() {
        // A hint is padded by `pad` on both sides and indented 6px on the
        // left; "当前窗格不是 SSH 会话" in a sidebar dragged narrow was cut
        // off at its right edge rather than wrapped.
        for dpi in [96., 120.] {
            assert_eq!(hint_text_room(dpi, 200., 8.), 200. - 8. * 2. - px(dpi, 6.));
        }
        assert_eq!(hint_text_room(96., 10., 8.), 0.);
    }
}
