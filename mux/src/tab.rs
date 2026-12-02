use crate::domain::DomainId;
use crate::pane::*;
use crate::renderable::StableCursorPosition;
use crate::{Mux, MuxNotification, WindowId};
use bintree::PathBranch;
use config::configuration;
use config::keyassignment::PaneDirection;
use parking_lot::Mutex;
use rangeset::intersects_range;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::TryInto;
use std::sync::Arc;
use url::Url;
use wezterm_term::{StableRowIndex, TerminalSize};

pub use crate::pane_stack::{member_size, min_leaf_rows, slot_size, PaneStack, MAX_HEADER_ROWS};

pub type Tree = bintree::Tree<PaneStack, SplitDirectionAndSize>;
pub type Cursor = bintree::Cursor<PaneStack, SplitDirectionAndSize>;

static TAB_ID: ::std::sync::atomic::AtomicUsize = ::std::sync::atomic::AtomicUsize::new(0);
pub type TabId = usize;

#[derive(Default)]
struct Recency {
    count: usize,
    by_idx: HashMap<usize, usize>,
}

impl Recency {
    fn tag(&mut self, idx: usize) {
        self.by_idx.insert(idx, self.count);
        self.count += 1;
    }

    fn score(&self, idx: usize) -> usize {
        self.by_idx.get(&idx).copied().unwrap_or(0)
    }

    /// Moves every recorded leaf index `idx` to `f(idx)`, for when leaves
    /// are renumbered. Where two land on one index, the later visit wins.
    fn renumber(&mut self, f: impl Fn(usize) -> usize) {
        let mut by_idx = HashMap::with_capacity(self.by_idx.len());
        for (idx, count) in self.by_idx.drain() {
            let entry = by_idx.entry(f(idx)).or_insert(count);
            *entry = (*entry).max(count);
        }
        self.by_idx = by_idx;
    }
}

/// The fewest columns `Tab::spread_stack` leaves any pane.
pub const SPREAD_MIN_COLS: usize = 10;

/// The widths of `n` side by side leaves that fill `cols` columns, one
/// column of divider between each two: equal, with the columns left over
/// going one each to the leftmost. `None` if any would get fewer than `min`.
fn spread_widths(cols: usize, n: usize, min: usize) -> Option<Vec<usize>> {
    if n == 0 {
        return None;
    }
    let avail = cols.checked_sub(n - 1)?;
    let base = avail / n;
    if base < min.max(1) {
        return None;
    }
    Some((0..n).map(|i| base + usize::from(i < avail % n)).collect())
}

struct TabInner {
    id: TabId,
    pane: Option<Tree>,
    size: TerminalSize,
    size_before_zoom: TerminalSize,
    active: usize,
    zoomed: Option<Arc<dyn Pane>>,
    title: String,
    recency: Recency,
    /// Rows reserved at the top of every leaf slot for its tab strip;
    /// always within `0..=MAX_HEADER_ROWS`.
    header_rows: usize,
    /// Overrides `auto_equalize_panes`, so that tests need not change the
    /// process-wide config.
    auto_equalize: Option<bool>,
}

/// A Tab is a container of Panes
pub struct Tab {
    inner: Mutex<TabInner>,
    tab_id: TabId,
}

#[derive(Clone)]
pub struct PositionedPane {
    /// The topological pane index that can be used to reference this pane
    pub index: usize,
    /// true if this is the active pane at the time the position was computed
    pub is_active: bool,
    /// true if this pane is zoomed
    pub is_zoomed: bool,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this pane, in cells.
    pub left: usize,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this pane, in cells.
    pub top: usize,
    /// The width of this pane in cells
    pub width: usize,
    pub pixel_width: usize,
    /// The height of this pane in cells
    pub height: usize,
    pub pixel_height: usize,
    /// The pane instance
    pub pane: Arc<dyn Pane>,
}

impl std::fmt::Debug for PositionedPane {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::result::Result<(), std::fmt::Error> {
        fmt.debug_struct("PositionedPane")
            .field("index", &self.index)
            .field("is_active", &self.is_active)
            .field("left", &self.left)
            .field("top", &self.top)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pane_id", &self.pane.pane_id())
            .finish()
    }
}

/// A leaf of the split tree and the stack of panes it holds. Unlike
/// `PositionedPane`, the position and size are those of the leaf's slot,
/// which includes the header rows above the members.
#[derive(Clone)]
pub struct PositionedStack {
    /// The topological leaf index; the same numbering as
    /// `PositionedPane::index` outside of zoom
    pub index: usize,
    /// true if this is the active leaf at the time the position was computed
    pub is_active: bool,
    /// true if this leaf is zoomed; its slot is then the whole tab
    pub is_zoomed: bool,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this slot, in cells.
    pub left: usize,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this slot, in cells.
    pub top: usize,
    /// The width of this slot in cells
    pub width: usize,
    /// The height of this slot in cells, header rows included
    pub height: usize,
    pub pixel_width: usize,
    pub pixel_height: usize,
    /// The members of the stack, in tab strip order
    pub panes: Vec<Arc<dyn Pane>>,
    /// The index into `panes` of the visible member
    pub visible: usize,
}

impl std::fmt::Debug for PositionedStack {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::result::Result<(), std::fmt::Error> {
        let pane_ids: Vec<PaneId> = self.panes.iter().map(|p| p.pane_id()).collect();
        fmt.debug_struct("PositionedStack")
            .field("index", &self.index)
            .field("is_active", &self.is_active)
            .field("is_zoomed", &self.is_zoomed)
            .field("left", &self.left)
            .field("top", &self.top)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pane_ids", &pane_ids)
            .field("visible", &self.visible)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

/// The size is of the (first, second) child of the split
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct SplitDirectionAndSize {
    pub direction: SplitDirection,
    pub first: TerminalSize,
    pub second: TerminalSize,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum SplitSize {
    Cells(usize),
    Percent(u8),
}

impl Default for SplitSize {
    fn default() -> Self {
        Self::Percent(50)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct SplitRequest {
    pub direction: SplitDirection,
    /// Whether the newly created item will be in the second part
    /// of the split (right/bottom)
    pub target_is_second: bool,
    /// Split across the top of the tab rather than the active pane
    pub top_level: bool,
    /// The size of the new item
    pub size: SplitSize,
}

impl Default for SplitRequest {
    fn default() -> Self {
        Self {
            direction: SplitDirection::Horizontal,
            target_is_second: true,
            top_level: false,
            size: SplitSize::default(),
        }
    }
}

impl SplitDirectionAndSize {
    fn top_of_second(&self) -> usize {
        match self.direction {
            SplitDirection::Horizontal => 0,
            SplitDirection::Vertical => self.first.rows as usize + 1,
        }
    }

    fn left_of_second(&self) -> usize {
        match self.direction {
            SplitDirection::Horizontal => self.first.cols as usize + 1,
            SplitDirection::Vertical => 0,
        }
    }

    pub fn width(&self) -> usize {
        if self.direction == SplitDirection::Horizontal {
            self.first.cols + self.second.cols + 1
        } else {
            self.first.cols
        }
    }

    pub fn height(&self) -> usize {
        if self.direction == SplitDirection::Vertical {
            self.first.rows + self.second.rows + 1
        } else {
            self.first.rows
        }
    }

    pub fn size(&self) -> TerminalSize {
        let cell_width = self.first.pixel_width / self.first.cols;
        let cell_height = self.first.pixel_height / self.first.rows;

        let rows = self.height();
        let cols = self.width();

        TerminalSize {
            rows,
            cols,
            pixel_height: cell_height * rows,
            pixel_width: cell_width * cols,
            dpi: self.first.dpi,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PositionedSplit {
    /// The topological node index that can be used to reference this split
    pub index: usize,
    pub direction: SplitDirection,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this split, in cells.
    pub left: usize,
    /// The offset from the top left corner of the containing tab to the top
    /// left corner of this split, in cells.
    pub top: usize,
    /// For Horizontal splits, how tall the split should be, for Vertical
    /// splits how wide it should be
    pub size: usize,
}

fn is_pane(pane: &Arc<dyn Pane>, other: &Option<&Arc<dyn Pane>>) -> bool {
    if let Some(other) = other {
        other.pane_id() == pane.pane_id()
    } else {
        false
    }
}

fn pane_tree(
    tree: &Tree,
    tab_id: TabId,
    window_id: WindowId,
    active: Option<&Arc<dyn Pane>>,
    zoomed: Option<&Arc<dyn Pane>>,
    workspace: &str,
    left_col: usize,
    top_row: usize,
    header_rows: usize,
) -> PaneNode {
    match tree {
        Tree::Empty => PaneNode::Empty,
        Tree::Node { left, right, data } => {
            let data = data.unwrap();
            PaneNode::Split {
                left: Box::new(pane_tree(
                    &*left,
                    tab_id,
                    window_id,
                    active,
                    zoomed,
                    workspace,
                    left_col,
                    top_row,
                    header_rows,
                )),
                right: Box::new(pane_tree(
                    &*right,
                    tab_id,
                    window_id,
                    active,
                    zoomed,
                    workspace,
                    if data.direction == SplitDirection::Vertical {
                        left_col
                    } else {
                        left_col + data.left_of_second()
                    },
                    if data.direction == SplitDirection::Horizontal {
                        top_row
                    } else {
                        top_row + data.top_of_second()
                    },
                    header_rows,
                )),
                node: data,
            }
        }
        Tree::Leaf(stack) => {
            // The whole stack goes on the wire so that a client can rebuild
            // hidden members too. The header rows sit at the top of the slot,
            // so every member starts below them.
            let panes = stack
                .panes()
                .iter()
                .map(|pane| {
                    let dims = pane.get_dimensions();
                    let working_dir = pane.get_current_working_dir(CachePolicy::AllowStale);
                    let cursor_pos = pane.get_cursor_position();

                    PaneEntry {
                        window_id,
                        tab_id,
                        pane_id: pane.pane_id(),
                        title: pane.get_title(),
                        is_active_pane: is_pane(pane, &active),
                        is_zoomed_pane: is_pane(pane, &zoomed),
                        size: TerminalSize {
                            cols: dims.cols,
                            rows: dims.viewport_rows,
                            pixel_height: dims.pixel_height,
                            pixel_width: dims.pixel_width,
                            dpi: dims.dpi,
                        },
                        working_dir: working_dir.map(Into::into),
                        workspace: workspace.to_string(),
                        cursor_pos,
                        physical_top: dims.physical_top,
                        left_col,
                        top_row: top_row + header_rows,
                        tty_name: pane.tty_name(),
                    }
                })
                .collect();
            PaneNode::Leaf(PaneStackEntry {
                panes,
                visible: stack.visible_index(),
                header_rows,
            })
        }
    }
}

fn build_from_pane_tree<F>(
    tree: bintree::Tree<PaneStackEntry, SplitDirectionAndSize>,
    active: &mut Option<Arc<dyn Pane>>,
    zoomed: &mut Option<Arc<dyn Pane>>,
    make_pane: &mut F,
) -> Tree
where
    F: FnMut(PaneEntry) -> Arc<dyn Pane>,
{
    match tree {
        bintree::Tree::Empty => Tree::Empty,
        bintree::Tree::Node { left, right, data } => {
            let left = build_from_pane_tree(*left, active, zoomed, make_pane);
            let right = build_from_pane_tree(*right, active, zoomed, make_pane);
            // An Empty child under a Node would stop bintree's preorder walk
            // and hide the right-hand siblings from `iter_panes`, so collapse
            // the split instead.
            match (left, right) {
                (Tree::Empty, Tree::Empty) => Tree::Empty,
                (Tree::Empty, other) | (other, Tree::Empty) => other,
                (left, right) => Tree::Node {
                    left: Box::new(left),
                    right: Box::new(right),
                    data,
                },
            }
        }
        bintree::Tree::Leaf(stack_entry) => {
            let mut panes = vec![];
            for entry in stack_entry.panes {
                let is_zoomed_pane = entry.is_zoomed_pane;
                let is_active_pane = entry.is_active_pane;
                let pane = make_pane(entry);
                if is_zoomed_pane {
                    zoomed.replace(Arc::clone(&pane));
                }
                if is_active_pane {
                    active.replace(Arc::clone(&pane));
                }
                panes.push(pane);
            }
            match PaneStack::from_parts(panes, stack_entry.visible) {
                Some(stack) => Tree::Leaf(stack),
                None => {
                    // The server never sends this; don't let bad data take the
                    // client down.
                    log::error!("pane tree contains an empty stack; ignoring it");
                    Tree::Empty
                }
            }
        }
    }
}

/// The stacks of `tree` in preorder, which is the order that leaf indices
/// (`TabInner::active`, `PositionedPane::index`) count in.
fn leaves(tree: &Tree) -> Vec<&PaneStack> {
    fn walk<'a>(tree: &'a Tree, out: &mut Vec<&'a PaneStack>) {
        match tree {
            Tree::Empty => {}
            Tree::Node { left, right, .. } => {
                walk(left, out);
                walk(right, out);
            }
            Tree::Leaf(stack) => out.push(stack),
        }
    }
    let mut out = vec![];
    walk(tree, &mut out);
    out
}

/// Like `leaves`, but mutable, so that whole stacks can be swapped.
fn leaves_mut(tree: &mut Tree) -> Vec<&mut PaneStack> {
    fn walk<'a>(tree: &'a mut Tree, out: &mut Vec<&'a mut PaneStack>) {
        match tree {
            Tree::Empty => {}
            Tree::Node { left, right, .. } => {
                walk(left, out);
                walk(right, out);
            }
            Tree::Leaf(stack) => out.push(stack),
        }
    }
    let mut out = vec![];
    walk(tree, &mut out);
    out
}

/// Swaps the contents of leaves `i` and `j`, so a whole stack changes place.
fn swap_stacks(stacks: &mut [&mut PaneStack], i: usize, j: usize) {
    if i == j {
        return;
    }
    let (lo, hi) = (i.min(j), i.max(j));
    let (head, tail) = stacks.split_at_mut(hi);
    std::mem::swap(&mut *head[lo], &mut *tail[0]);
}

/// The position of the leaf at `cursor` and the size of its slot, that is,
/// before its header rows are taken out.
fn slot_geometry(cursor: &Cursor, root_size: TerminalSize) -> (usize, usize, TerminalSize) {
    let mut left = 0usize;
    let mut top = 0usize;
    let mut parent_size = None;
    for (branch, node) in cursor.path_to_root() {
        if let Some(node) = node {
            if parent_size.is_none() {
                parent_size.replace(if branch == PathBranch::IsRight {
                    node.second
                } else {
                    node.first
                });
            }
            if branch == PathBranch::IsRight {
                top += node.top_of_second();
                left += node.left_of_second();
            }
        }
    }
    (left, top, parent_size.unwrap_or(root_size))
}

/// Computes the minimum (x, y) size based on the panes in this portion
/// of the tree. A leaf needs one row for its members plus its header rows.
fn compute_min_size(tree: &Tree, header_rows: usize) -> (usize, usize) {
    match tree {
        Tree::Node { data: None, .. } | Tree::Empty => (1, 1),
        Tree::Node {
            left,
            right,
            data: Some(data),
        } => {
            let (left_x, left_y) = compute_min_size(left, header_rows);
            let (right_x, right_y) = compute_min_size(right, header_rows);
            match data.direction {
                SplitDirection::Vertical => (left_x.max(right_x), left_y + right_y + 1),
                SplitDirection::Horizontal => (left_x + right_x + 1, left_y.max(right_y)),
            }
        }
        Tree::Leaf(_) => (1, min_leaf_rows(header_rows)),
    }
}

fn adjust_x_size(
    tree: &mut Tree,
    mut x_adjust: isize,
    cell_dimensions: &TerminalSize,
    header_rows: usize,
) {
    let (min_x, _) = compute_min_size(tree, header_rows);
    while x_adjust != 0 {
        match tree {
            Tree::Empty | Tree::Leaf(_) => return,
            Tree::Node { data: None, .. } => return,
            Tree::Node {
                left,
                right,
                data: Some(data),
            } => {
                data.first.dpi = cell_dimensions.dpi;
                data.second.dpi = cell_dimensions.dpi;
                match data.direction {
                    SplitDirection::Vertical => {
                        let new_cols = (data.first.cols as isize)
                            .saturating_add(x_adjust)
                            .max(min_x as isize);
                        x_adjust = new_cols.saturating_sub(data.first.cols as isize);

                        if x_adjust != 0 {
                            adjust_x_size(&mut *left, x_adjust, cell_dimensions, header_rows);
                            data.first.cols = new_cols.try_into().unwrap();
                            data.first.pixel_width =
                                data.first.cols.saturating_mul(cell_dimensions.pixel_width);

                            adjust_x_size(&mut *right, x_adjust, cell_dimensions, header_rows);
                            data.second.cols = data.first.cols;
                            data.second.pixel_width = data.first.pixel_width;
                        }
                        return;
                    }
                    SplitDirection::Horizontal if x_adjust > 0 => {
                        adjust_x_size(&mut *left, 1, cell_dimensions, header_rows);
                        data.first.cols += 1;
                        data.first.pixel_width =
                            data.first.cols.saturating_mul(cell_dimensions.pixel_width);
                        x_adjust -= 1;

                        if x_adjust > 0 {
                            adjust_x_size(&mut *right, 1, cell_dimensions, header_rows);
                            data.second.cols += 1;
                            data.second.pixel_width =
                                data.second.cols.saturating_mul(cell_dimensions.pixel_width);
                            x_adjust -= 1;
                        }
                    }
                    SplitDirection::Horizontal => {
                        // x_adjust is negative.
                        // Only shrink a side that is above its own minimum:
                        // a nested subtree already at its minimum cannot
                        // absorb the -1, and asking it to would loop forever.
                        if data.first.cols > compute_min_size(left, header_rows).0 {
                            adjust_x_size(&mut *left, -1, cell_dimensions, header_rows);
                            data.first.cols -= 1;
                            data.first.pixel_width =
                                data.first.cols.saturating_mul(cell_dimensions.pixel_width);
                            x_adjust += 1;
                        }
                        if x_adjust < 0 && data.second.cols > compute_min_size(right, header_rows).0
                        {
                            adjust_x_size(&mut *right, -1, cell_dimensions, header_rows);
                            data.second.cols -= 1;
                            data.second.pixel_width =
                                data.second.cols.saturating_mul(cell_dimensions.pixel_width);
                            x_adjust += 1;
                        }
                    }
                }
            }
        }
    }
}

fn adjust_y_size(
    tree: &mut Tree,
    mut y_adjust: isize,
    cell_dimensions: &TerminalSize,
    header_rows: usize,
) {
    let (_, min_y) = compute_min_size(tree, header_rows);
    while y_adjust != 0 {
        match tree {
            Tree::Empty | Tree::Leaf(_) => return,
            Tree::Node { data: None, .. } => return,
            Tree::Node {
                left,
                right,
                data: Some(data),
            } => {
                data.first.dpi = cell_dimensions.dpi;
                data.second.dpi = cell_dimensions.dpi;
                match data.direction {
                    SplitDirection::Horizontal => {
                        let new_rows = (data.first.rows as isize)
                            .saturating_add(y_adjust)
                            .max(min_y as isize);
                        y_adjust = new_rows.saturating_sub(data.first.rows as isize);

                        if y_adjust != 0 {
                            adjust_y_size(&mut *left, y_adjust, cell_dimensions, header_rows);
                            data.first.rows = new_rows.try_into().unwrap();
                            data.first.pixel_height =
                                data.first.rows.saturating_mul(cell_dimensions.pixel_height);

                            adjust_y_size(&mut *right, y_adjust, cell_dimensions, header_rows);
                            data.second.rows = data.first.rows;
                            data.second.pixel_height = data.first.pixel_height;
                        }
                        return;
                    }
                    SplitDirection::Vertical if y_adjust > 0 => {
                        adjust_y_size(&mut *left, 1, cell_dimensions, header_rows);
                        data.first.rows += 1;
                        data.first.pixel_height =
                            data.first.rows.saturating_mul(cell_dimensions.pixel_height);
                        y_adjust -= 1;
                        if y_adjust > 0 {
                            adjust_y_size(&mut *right, 1, cell_dimensions, header_rows);
                            data.second.rows += 1;
                            data.second.pixel_height = data
                                .second
                                .rows
                                .saturating_mul(cell_dimensions.pixel_height);
                            y_adjust -= 1;
                        }
                    }
                    SplitDirection::Vertical => {
                        // y_adjust is negative.
                        // Only shrink a side that is above its own minimum
                        // (which includes header rows): a nested subtree
                        // already at its minimum cannot absorb the -1, and
                        // asking it to would loop forever.
                        if data.first.rows > compute_min_size(left, header_rows).1 {
                            adjust_y_size(&mut *left, -1, cell_dimensions, header_rows);
                            data.first.rows -= 1;
                            data.first.pixel_height =
                                data.first.rows.saturating_mul(cell_dimensions.pixel_height);
                            y_adjust += 1;
                        }
                        if y_adjust < 0 && data.second.rows > compute_min_size(right, header_rows).1
                        {
                            adjust_y_size(&mut *right, -1, cell_dimensions, header_rows);
                            data.second.rows -= 1;
                            data.second.pixel_height = data
                                .second
                                .rows
                                .saturating_mul(cell_dimensions.pixel_height);
                            y_adjust += 1;
                        }
                    }
                }
            }
        }
    }
}

/// `size` is the slot of `tree`; every leaf's members get the slot minus
/// `header_rows`.
fn apply_sizes_from_splits(tree: &Tree, size: &TerminalSize, header_rows: usize) {
    match tree {
        Tree::Empty => return,
        Tree::Node { data: None, .. } => return,
        Tree::Node {
            left,
            right,
            data: Some(data),
        } => {
            apply_sizes_from_splits(&*left, &data.first, header_rows);
            apply_sizes_from_splits(&*right, &data.second, header_rows);
        }
        Tree::Leaf(stack) => {
            stack.resize_all(member_size(size, header_rows)).ok();
        }
    }
}

fn cell_dimensions(size: &TerminalSize) -> TerminalSize {
    TerminalSize {
        rows: 1,
        cols: 1,
        pixel_width: size.pixel_width / size.cols,
        pixel_height: size.pixel_height / size.rows,
        dpi: size.dpi,
    }
}

/// The length of `size` along `direction`: its columns for a horizontal
/// split, its rows for a vertical one.
fn along(size: &TerminalSize, direction: SplitDirection) -> usize {
    match direction {
        SplitDirection::Horizontal => size.cols,
        SplitDirection::Vertical => size.rows,
    }
}

/// Sets the length of `size` along `direction` to `cells`.
fn set_along(
    size: &mut TerminalSize,
    direction: SplitDirection,
    cells: usize,
    cell: &TerminalSize,
) {
    match direction {
        SplitDirection::Horizontal => {
            size.cols = cells;
            size.pixel_width = cells.saturating_mul(cell.pixel_width);
        }
        SplitDirection::Vertical => {
            size.rows = cells;
            size.pixel_height = cells.saturating_mul(cell.pixel_height);
        }
    }
    size.dpi = cell.dpi;
}

/// How many panes `tree` lines up along `direction`: the two sides of a
/// split along `direction` add up, while those of a split across it lie
/// level with each other and count as the larger.
fn even_weight(tree: &Tree, direction: SplitDirection) -> usize {
    match tree {
        Tree::Node {
            left,
            right,
            data: Some(data),
        } => {
            let (l, r) = (even_weight(left, direction), even_weight(right, direction));
            if data.direction == direction {
                l + r
            } else {
                l.max(r)
            }
        }
        _ => 1,
    }
}

/// Shares `dim` cells along `direction`, one of them for the divider,
/// between the sides `left` and `right` of a split, in proportion to their
/// `even_weight`. Cells that do not divide evenly go to `right`; each side
/// keeps at least its minimum where `dim` has room for both, which the
/// third value says.
fn even_split(
    left: &Tree,
    right: &Tree,
    dim: usize,
    direction: SplitDirection,
    header_rows: usize,
) -> (usize, usize, bool) {
    let wl = even_weight(left, direction);
    let wr = even_weight(right, direction);
    let total = wl + wr;
    // The cells left for panes once every divider along `direction` in
    // the widest line of panes is taken out.
    let content = dim.saturating_sub(total - 1);
    let first = content * wl / total + (wl - 1);
    let pick = |(x, y): (usize, usize)| match direction {
        SplitDirection::Horizontal => x,
        SplitDirection::Vertical => y,
    };
    let min_first = pick(compute_min_size(left, header_rows));
    let min_second = pick(compute_min_size(right, header_rows));
    let first = first.min(dim.saturating_sub(1 + min_second)).max(min_first);
    let fits = dim >= min_first + 1 + min_second;
    (first, dim.saturating_sub(1 + first), fits)
}

/// Evens out the run of splits along `direction` at the top of `tree`,
/// whose slot is `slot`: that split and every split along `direction` that
/// is directly one of its sides, recursively, share the slot in proportion
/// to `even_weight`. Any other side keeps its inner proportions as it is
/// stretched or shrunk. Only split sizes change; no pane is resized.
/// Returns whether every pane of the run got at least its minimum size;
/// the run's minimum does not depend on how it is shared out, so this
/// holds whenever the run fitted its slot in any layout.
fn even_out_run(
    tree: &mut Tree,
    slot: &TerminalSize,
    direction: SplitDirection,
    cell: &TerminalSize,
    header_rows: usize,
) -> bool {
    let (left, right, data) = match tree {
        Tree::Node {
            left,
            right,
            data: Some(data),
        } if data.direction == direction => (left, right, data),
        _ => return true,
    };
    let (first, second, mut fits) =
        even_split(left, right, along(slot, direction), direction, header_rows);
    let old = (
        along(&data.first, direction),
        along(&data.second, direction),
    );
    // Across the split both sides have the slot's size.
    data.first = *slot;
    data.second = *slot;
    set_along(&mut data.first, direction, first, cell);
    set_along(&mut data.second, direction, second, cell);

    for (side, size, old) in [
        (&mut **left, data.first, old.0),
        (&mut **right, data.second, old.1),
    ] {
        let in_run = matches!(side, Tree::Node { data: Some(d), .. } if d.direction == direction);
        if in_run {
            fits &= even_out_run(side, &size, direction, cell, header_rows);
        } else {
            let delta = along(&size, direction) as isize - old as isize;
            match direction {
                SplitDirection::Horizontal => adjust_x_size(side, delta, cell, header_rows),
                SplitDirection::Vertical => adjust_y_size(side, delta, cell, header_rows),
            }
        }
    }
    fits
}

/// Lays every split of `tree`, whose slot is `slot`, out afresh so that
/// panes that line up get the same share, in both directions. Only split
/// sizes change; no pane is resized. Returns whether every pane got at
/// least its minimum size.
fn even_out_all(
    tree: &mut Tree,
    slot: &TerminalSize,
    cell: &TerminalSize,
    header_rows: usize,
) -> bool {
    match tree {
        Tree::Node {
            left,
            right,
            data: Some(data),
        } => {
            let direction = data.direction;
            let (first, second, fits) =
                even_split(left, right, along(slot, direction), direction, header_rows);
            data.first = *slot;
            data.second = *slot;
            set_along(&mut data.first, direction, first, cell);
            set_along(&mut data.second, direction, second, cell);
            let left_fits = even_out_all(left, &data.first, cell, header_rows);
            let right_fits = even_out_all(right, &data.second, cell, header_rows);
            fits && left_fits && right_fits
        }
        _ => true,
    }
}

/// A step down a split tree: the direction of the split stepped through,
/// and whether the step goes to its second (right or bottom) side.
type PathStep = (SplitDirection, bool);

/// The steps from the top of `tree` down to its leaf number `leaf`.
fn path_to_leaf(tree: &Tree, mut leaf: usize) -> Option<Vec<PathStep>> {
    let mut path = vec![];
    let mut node = tree;
    loop {
        match node {
            Tree::Leaf(_) => return (leaf == 0).then_some(path),
            Tree::Node {
                left,
                right,
                data: Some(data),
            } => {
                let on_left = left.num_leaves();
                let go_right = leaf >= on_left;
                if go_right {
                    leaf -= on_left;
                }
                path.push((data.direction, go_right));
                node = if go_right { right } else { left };
            }
            _ => return None,
        }
    }
}

/// The split reached from the top of `tree` by `path`.
fn split_at<'a>(tree: &'a Tree, path: &[PathStep]) -> Option<&'a SplitDirectionAndSize> {
    let mut node = tree;
    for &(_, go_right) in path {
        node = match node {
            Tree::Node { left, right, .. } => {
                if go_right {
                    right
                } else {
                    left
                }
            }
            _ => return None,
        };
    }
    match node {
        Tree::Node {
            data: Some(data), ..
        } => Some(data),
        _ => None,
    }
}

/// The subtree of leaf number `leaf` of `tree`.
fn nth_leaf_mut(tree: &mut Tree, mut leaf: usize) -> Option<&mut Tree> {
    let mut node = tree;
    loop {
        if let Tree::Leaf(_) = node {
            return (leaf == 0).then_some(node);
        }
        node = match node {
            Tree::Node { left, right, .. } => {
                let on_left = left.num_leaves();
                if leaf < on_left {
                    &mut **left
                } else {
                    leaf -= on_left;
                    &mut **right
                }
            }
            _ => return None,
        };
    }
}

/// Evens out, along `direction`, the run of splits that holds the spot
/// reached from the top of `tree` by `path`: the run starts at the topmost
/// of the splits along `direction` directly above the spot, or else at the
/// spot itself. `slot` is the slot of `tree`. Leaves `tree` alone where
/// `path` does not fit it. Returns what `even_out_run` does, or false for
/// a path that does not fit.
fn even_out_run_at(
    tree: &mut Tree,
    slot: &TerminalSize,
    path: &[PathStep],
    direction: SplitDirection,
    cell: &TerminalSize,
    header_rows: usize,
) -> bool {
    let start = path
        .iter()
        .rposition(|(d, _)| *d != direction)
        .map_or(0, |i| i + 1);
    let mut node = tree;
    let mut slot = *slot;
    for &(expected, go_right) in &path[..start] {
        node = match node {
            Tree::Node {
                left,
                right,
                data: Some(data),
            } if data.direction == expected => {
                if go_right {
                    slot = data.second;
                    &mut **right
                } else {
                    slot = data.first;
                    &mut **left
                }
            }
            _ => return false,
        };
    }
    even_out_run(node, &slot, direction, cell, header_rows)
}

/// The slot of every leaf of `tree`, whose slot is `slot`, in leaf order.
fn tree_leaf_slots(tree: &Tree, slot: &TerminalSize, out: &mut Vec<TerminalSize>) {
    match tree {
        Tree::Empty => {}
        Tree::Leaf(_) => out.push(*slot),
        Tree::Node { left, right, data } => {
            // A node without sizes has no slots to give; its leaves still
            // count, as in `leaves`.
            let (first, second) = match data {
                Some(data) => (data.first, data.second),
                None => (*slot, *slot),
            };
            tree_leaf_slots(left, &first, out);
            tree_leaf_slots(right, &second, out);
        }
    }
}

/// The slot that each pane of `tree`, whose slot is `slot`, is in.
fn slots_by_pane(tree: &Tree, slot: &TerminalSize) -> HashMap<PaneId, TerminalSize> {
    let mut slots = vec![];
    tree_leaf_slots(tree, slot, &mut slots);
    let mut by_pane = HashMap::new();
    for (stack, slot) in leaves(tree).into_iter().zip(slots) {
        for pane in stack.panes() {
            by_pane.insert(pane.pane_id(), slot);
        }
    }
    by_pane
}

/// Resizes the members of every leaf of `tree`, whose slot is `slot`, that
/// is not in the slot `before` has for it; panes that `before` lacks count
/// as moved. If a pane refuses, the panes resized so far go back to their
/// size in `before`, and the error is returned.
fn resize_changed_leaves(
    tree: &Tree,
    slot: &TerminalSize,
    before: &HashMap<PaneId, TerminalSize>,
    header_rows: usize,
) -> anyhow::Result<()> {
    let old_slot = |stack: &PaneStack| {
        stack
            .panes()
            .iter()
            .find_map(|pane| before.get(&pane.pane_id()).copied())
    };
    let mut slots = vec![];
    tree_leaf_slots(tree, slot, &mut slots);
    let mut resized = vec![];
    for (stack, slot) in leaves(tree).into_iter().zip(slots) {
        if matches!(old_slot(stack), Some(old) if old.rows == slot.rows && old.cols == slot.cols) {
            continue;
        }
        resized.push(stack);
        if let Err(err) = stack.resize_all(member_size(&slot, header_rows)) {
            for stack in resized {
                if let Some(old) = old_slot(stack) {
                    stack.resize_all(member_size(&old, header_rows)).ok();
                }
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Where `Mux::move_tab` puts a whole tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabDest {
    /// Into window `window_id` at `index` (the end if past it), where it
    /// becomes the active tab; into a new window in `workspace` if `None`.
    Window {
        window_id: Option<WindowId>,
        index: usize,
        workspace: Option<String>,
    },
    /// Beside the leaf holding `pane_id`, on the side and with the share of
    /// its slot that `request` says; the tab then goes away.
    Split {
        pane_id: PaneId,
        request: SplitRequest,
    },
    /// Every pane of the tab into the stack holding `pane_id`, starting at
    /// `index`; the tab then goes away.
    Stack { pane_id: PaneId, index: usize },
}

/// A tab's whole split tree, taken out of it by `Tab::take_tree` so that
/// `Tab::graft` can put it into another tab, or `Tab::restore_tree` back
/// where it came from.
pub struct DetachedTree {
    tree: Tree,
    /// What the split sizes in `tree` add up to: the tab size, or, while the
    /// tab was zoomed, its size before the zoom (zoom leaves the splits as
    /// they were).
    size: TerminalSize,
    /// The active leaf, counted within `tree`.
    active: usize,
    /// The zoomed pane, which `restore_tree` puts back.
    zoomed: Option<Arc<dyn Pane>>,
}

impl DetachedTree {
    /// Every member, leaf by leaf in tree order and in strip order within
    /// a leaf.
    pub fn panes(&self) -> Vec<Arc<dyn Pane>> {
        leaves(&self.tree)
            .iter()
            .flat_map(|stack| stack.panes().iter().cloned())
            .collect()
    }

    /// The pane that was active in the tab the tree was taken from.
    pub fn active_pane(&self) -> Option<Arc<dyn Pane>> {
        if let Some(zoomed) = &self.zoomed {
            return Some(Arc::clone(zoomed));
        }
        leaves(&self.tree)
            .get(self.active)
            .map(|stack| Arc::clone(stack.visible_pane()))
    }

    fn has_multi_member_stack(&self) -> bool {
        leaves(&self.tree).iter().any(|stack| stack.len() > 1)
    }
}

/// Whether both sides of `split_info` have room for a member row below
/// their header rows, within a tab of `tab_size`.
fn split_fits(
    split_info: &SplitDirectionAndSize,
    tab_size: &TerminalSize,
    header_rows: usize,
) -> bool {
    split_info.first.rows >= min_leaf_rows(header_rows)
        && split_info.first.cols > 0
        && split_info.second.rows >= min_leaf_rows(header_rows)
        && split_info.second.cols > 0
        && split_info.top_of_second() + split_info.second.rows <= tab_size.rows
        && split_info.left_of_second() + split_info.second.cols <= tab_size.cols
}

/// Splits `slot` as `request` asks; `min_rows` is the smallest height a
/// side may have and `cell_dims` the size of one cell.
fn split_slot(
    slot: &TerminalSize,
    request: SplitRequest,
    min_rows: usize,
    cell_dims: &TerminalSize,
) -> SplitDirectionAndSize {
    // `min` is the smallest size the new side may have.
    fn split_dimension(dim: usize, request: SplitRequest, min: usize) -> (usize, usize) {
        let target_size = match request.size {
            SplitSize::Cells(n) => n,
            SplitSize::Percent(n) => (dim * (n as usize)) / 100,
        }
        .max(min);

        let remain = dim.saturating_sub(target_size + 1);

        if request.target_is_second {
            (remain, target_size)
        } else {
            (target_size, remain)
        }
    }

    let ((width1, width2), (height1, height2)) = match request.direction {
        SplitDirection::Horizontal => (
            split_dimension(slot.cols, request, 1),
            (slot.rows, slot.rows),
        ),
        SplitDirection::Vertical => (
            (slot.cols, slot.cols),
            split_dimension(slot.rows, request, min_rows),
        ),
    };

    SplitDirectionAndSize {
        direction: request.direction,
        first: TerminalSize {
            rows: height1 as _,
            cols: width1 as _,
            pixel_height: cell_dims.pixel_height * height1,
            pixel_width: cell_dims.pixel_width * width1,
            dpi: cell_dims.dpi,
        },
        second: TerminalSize {
            rows: height2 as _,
            cols: width2 as _,
            pixel_height: cell_dims.pixel_height * height2,
            pixel_width: cell_dims.pixel_width * width2,
            dpi: cell_dims.dpi,
        },
    }
}

/// The `header_rows` that tabs created locally should use. Remote tabs keep
/// the value the server reports instead.
pub fn configured_header_rows() -> usize {
    if configuration().enable_pane_tab_bar {
        1
    } else {
        0
    }
}

impl Tab {
    pub fn new(size: &TerminalSize) -> Self {
        Self::with_header_rows(size, 0)
    }

    /// Creates a tab whose leaves reserve `header_rows` at their top for a
    /// tab strip. Values above `MAX_HEADER_ROWS` are clamped.
    pub fn with_header_rows(size: &TerminalSize, header_rows: usize) -> Self {
        let inner = TabInner::new(size, header_rows.min(MAX_HEADER_ROWS));
        let tab_id = inner.id;
        Self {
            inner: Mutex::new(inner),
            tab_id,
        }
    }

    pub fn header_rows(&self) -> usize {
        self.inner.lock().header_rows
    }

    /// Every pane in the tab, hidden stack members included, in leaf
    /// preorder and then stack order. Ignores zoom.
    pub fn iter_all_panes(&self) -> Vec<Arc<dyn Pane>> {
        self.inner.lock().iter_all_panes()
    }

    /// The index of the leaf whose stack holds `pane_id`, whether or not it
    /// is the visible member. Ignores zoom.
    pub fn leaf_index_of(&self, pane_id: PaneId) -> Option<usize> {
        self.inner.lock().leaf_index_of(pane_id)
    }

    pub fn get_title(&self) -> String {
        self.inner.lock().title.clone()
    }

    pub fn set_title(&self, title: &str) {
        let mut inner = self.inner.lock();
        if inner.title != title {
            inner.title = title.to_string();
            Mux::try_get().map(|mux| {
                mux.notify(MuxNotification::TabTitleChanged {
                    tab_id: inner.id,
                    title: title.to_string(),
                })
            });
        }
    }

    /// Called by the multiplexer client when building a local tab to
    /// mirror a remote tab.  The supplied `root` is the information
    /// about our counterpart in the remote server.
    /// This method builds a local tree based on the remote tree which
    /// then replaces the local tree structure.
    ///
    /// The `make_pane` function is provided by the caller, and its purpose
    /// is to lookup an existing Pane that corresponds to the provided
    /// PaneEntry, or to create a new Pane from that entry.
    /// make_pane is expected to add the pane to the mux if it creates
    /// a new pane, otherwise the pane won't poll/update in the GUI.
    pub fn sync_with_pane_tree<F>(&self, size: TerminalSize, root: PaneNode, make_pane: F)
    where
        F: FnMut(PaneEntry) -> Arc<dyn Pane>,
    {
        self.inner.lock().sync_with_pane_tree(size, root, make_pane)
    }

    pub fn codec_pane_tree(&self) -> PaneNode {
        self.inner.lock().codec_pane_tree()
    }

    /// Returns a count of how many panes are in this tab
    pub fn count_panes(&self) -> Option<usize> {
        self.inner.try_lock().map(|inner| inner.count_panes())
    }

    /// Sets the zoom state, returns the prior state
    pub fn set_zoomed(&self, zoomed: bool) -> bool {
        self.inner.lock().set_zoomed(zoomed)
    }

    pub fn toggle_zoom(&self) {
        self.inner.lock().toggle_zoom()
    }

    /// True if `pane_id` is a member, visible or hidden, of the zoomed
    /// leaf. False while not zoomed.
    pub fn zoomed_leaf_contains(&self, pane_id: PaneId) -> bool {
        self.inner.lock().zoomed_leaf_contains(pane_id)
    }

    /// Applies a request to zoom (`zoomed`) or unzoom `pane`. Zoom belongs
    /// to a leaf: asking to zoom a member of the zoomed leaf brings it to
    /// the front and keeps the zoom, and asking to unzoom any member of it
    /// unzooms. A request about a pane outside the zoomed leaf zooms that
    /// pane's leaf, or does nothing if it asks to unzoom.
    pub fn set_pane_zoomed(&self, pane: &Arc<dyn Pane>, zoomed: bool) {
        self.inner.lock().set_pane_zoomed(pane, zoomed)
    }

    pub fn contains_pane(&self, pane: PaneId) -> bool {
        self.inner.lock().contains_pane(pane)
    }

    /// True if `pane_id` is the visible member of one of the leaves.
    /// Ignores zoom, as `contains_pane` does.
    pub fn contains_visible_pane(&self, pane_id: PaneId) -> bool {
        self.inner.lock().contains_visible_pane(pane_id)
    }

    pub fn iter_panes(&self) -> Vec<PositionedPane> {
        self.inner.lock().iter_panes()
    }

    /// One entry per leaf, with the position and size of its slot. While
    /// zoomed, only the zoomed leaf is returned and its slot is the whole
    /// tab.
    pub fn iter_stacks(&self) -> Vec<PositionedStack> {
        self.inner.lock().iter_stacks()
    }

    pub fn iter_panes_ignoring_zoom(&self) -> Vec<PositionedPane> {
        self.inner.lock().iter_panes_ignoring_zoom()
    }

    pub fn rotate_counter_clockwise(&self) {
        self.inner.lock().rotate_counter_clockwise()
    }

    pub fn rotate_clockwise(&self) {
        self.inner.lock().rotate_clockwise()
    }

    pub fn iter_splits(&self) -> Vec<PositionedSplit> {
        self.inner.lock().iter_splits()
    }

    pub fn tab_id(&self) -> TabId {
        self.tab_id
    }

    pub fn get_size(&self) -> TerminalSize {
        self.inner.lock().get_size()
    }

    /// Apply the new size of the tab to the panes contained within.
    /// The delta between the current and the new size is computed,
    /// and is distributed between the splits.  For small resizes
    /// this algorithm biases towards adjusting the left/top nodes
    /// first.  For large resizes this tends to proportionally adjust
    /// the relative sizes of the elements in a split.
    pub fn resize(&self, size: TerminalSize) {
        self.inner.lock().resize(size)
    }

    /// Called when running in the mux server after an individual pane
    /// has been resized.
    /// Because the split manipulation happened on the GUI we "lost"
    /// the information that would have allowed us to call resize_split_by()
    /// and instead need to back-infer the split size information.
    /// We rely on the client to have resized (or be in the process
    /// of resizing) affected panes consistently with its own Tab
    /// tree model.
    /// This method does a simple tree walk to the leaves to back-propagate
    /// the size of the panes up to their containing node split data.
    /// Without this step, disconnecting and reconnecting would cause
    /// the GUI to use stale size information for the window it spawns
    /// to attach this tab.
    pub fn rebuild_splits_sizes_from_contained_panes(&self) {
        self.inner
            .lock()
            .rebuild_splits_sizes_from_contained_panes()
    }

    /// Given split_index, the topological index of a split returned by
    /// iter_splits() as PositionedSplit::index, revised the split position
    /// by the provided delta; positive values move the split to the right/bottom,
    /// and negative values to the left/top.
    /// The adjusted size is propogated downwards to contained children and
    /// their panes are resized accordingly.
    pub fn resize_split_by(&self, split_index: usize, delta: isize) {
        self.inner.lock().resize_split_by(split_index, delta)
    }

    /// Adjusts the size of the active pane in the specified direction
    /// by the specified amount.
    pub fn adjust_pane_size(&self, direction: PaneDirection, amount: usize) {
        self.inner.lock().adjust_pane_size(direction, amount)
    }

    /// Lays the whole tab out afresh so that panes side by side get the
    /// same width and panes one above the other the same height. Each pane
    /// whose size changes is resized once. Does nothing while zoomed, or
    /// if a pane refuses its new size; returns whether the layout changed.
    pub fn equalize_panes(&self) -> bool {
        self.inner.lock().equalize_panes()
    }

    /// Makes splits and closes in this tab even out the panes, or not,
    /// whatever `auto_equalize_panes` says.
    #[cfg(test)]
    pub fn set_auto_equalize(&self, enabled: bool) {
        self.inner.lock().auto_equalize = Some(enabled);
    }

    /// Activate an adjacent pane in the specified direction.
    /// In cases where there are multiple adjacent panes in the
    /// intended direction, we take the pane that has the largest
    /// edge intersection.
    pub fn activate_pane_direction(&self, direction: PaneDirection) {
        self.inner.lock().activate_pane_direction(direction)
    }

    /// Returns an adjacent pane in the specified direction.
    /// In cases where there are multiple adjacent panes in the
    /// intended direction, we take the pane that has the largest
    /// edge intersection.
    pub fn get_pane_direction(&self, direction: PaneDirection, ignore_zoom: bool) -> Option<usize> {
        self.inner.lock().get_pane_direction(direction, ignore_zoom)
    }

    pub fn prune_dead_panes(&self) -> bool {
        self.inner.lock().prune_dead_panes()
    }

    pub fn kill_pane(&self, pane_id: PaneId) -> bool {
        self.inner.lock().kill_pane(pane_id)
    }

    pub fn kill_panes_in_domain(&self, domain: DomainId) -> bool {
        self.inner.lock().kill_panes_in_domain(domain)
    }

    /// Remove pane from tab.
    /// The pane is still live in the mux; the intent is for the pane to
    /// be added to a different tab.
    pub fn remove_pane(&self, pane_id: PaneId) -> Option<Arc<dyn Pane>> {
        self.inner.lock().remove_pane(pane_id)
    }

    pub fn can_close_without_prompting(&self, reason: CloseReason) -> bool {
        self.inner.lock().can_close_without_prompting(reason)
    }

    pub fn is_dead(&self) -> bool {
        self.inner.lock().is_dead()
    }

    pub fn get_active_pane(&self) -> Option<Arc<dyn Pane>> {
        self.inner.lock().get_active_pane()
    }

    #[allow(unused)]
    pub fn get_active_idx(&self) -> usize {
        self.inner.lock().get_active_idx()
    }

    /// Activates the leaf holding `pane`, first making `pane` its visible
    /// member if it is hidden. Within the zoomed leaf the zoom stays and
    /// moves to `pane`.
    pub fn set_active_pane(&self, pane: &Arc<dyn Pane>) {
        self.inner.lock().set_active_pane(pane)
    }

    pub fn set_active_idx(&self, pane_index: usize) {
        self.inner.lock().set_active_idx(pane_index)
    }

    /// Activates the member `delta` places along from the visible one in
    /// the active leaf, wrapping around at either end. Does nothing for a
    /// single-member stack.
    pub fn activate_stack_relative(&self, delta: isize) {
        self.inner.lock().activate_stack_relative(delta)
    }

    /// Adds `pane` to the stack of the leaf holding `target_pane_id`, at
    /// `index` (clamped), or right after the visible member for `None`.
    /// The new member becomes visible and is sized to the leaf's members;
    /// in the zoomed leaf that is the zoom size, and the zoom moves to it.
    /// Fails, leaving the tab untouched, if the tab has no header rows,
    /// `target_pane_id` is not in it, `pane` already is, or `pane` refuses
    /// its size.
    pub fn add_pane_to_stack(
        &self,
        target_pane_id: PaneId,
        index: Option<usize>,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<()> {
        self.inner
            .lock()
            .add_pane_to_stack(target_pane_id, index, pane)
    }

    /// Moves `pane_id` into the stack of the leaf holding `target_pane_id`,
    /// at `index` as counted after `pane_id` has been taken out (clamped).
    /// The moved pane ends up visible. Within one leaf this just reorders;
    /// across leaves the target leaf becomes active and a source leaf left
    /// empty is unsplit. Fails if the tab has no header rows or either pane
    /// is not in it.
    pub fn move_pane_to_stack(
        &self,
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    ) -> anyhow::Result<()> {
        self.inner
            .lock()
            .move_pane_to_stack(pane_id, target_pane_id, index)
    }

    /// The stack that a pane moved from the active leaf in `direction` would
    /// join: the id of the neighbouring leaf's visible member, and the index
    /// right after it. None when there is no neighbour, for `Next`/`Prev`
    /// (which are not spatial), and while zoomed.
    pub fn neighbor_stack_target(&self, direction: PaneDirection) -> Option<(PaneId, usize)> {
        if matches!(direction, PaneDirection::Next | PaneDirection::Prev) {
            return None;
        }
        // Under one lock, so that the zoom, the neighbour and its stack are
        // all read from the same state.
        self.inner.lock().neighbor_stack_target(direction)
    }

    /// The visible member of the leaf with topological index `leaf`. The
    /// index is the real leaf number even while zoomed, but then only the
    /// zoomed leaf is found, as `iter_stacks` holds only that one.
    pub fn visible_pane_of_leaf(&self, leaf: usize) -> Option<Arc<dyn Pane>> {
        self.visible_member_of_leaf(leaf).map(|(pane, _)| pane)
    }

    /// `visible_pane_of_leaf`, along with its position in the stack.
    fn visible_member_of_leaf(&self, leaf: usize) -> Option<(Arc<dyn Pane>, usize)> {
        let stack = self
            .iter_stacks()
            .into_iter()
            .find(|stack| stack.index == leaf)?;
        let pane = Arc::clone(stack.panes.get(stack.visible)?);
        Some((pane, stack.visible))
    }

    /// Assigns the root pane.
    /// This is suitable when creating a new tab and then assigning
    /// the initial pane
    pub fn assign_pane(&self, pane: &Arc<dyn Pane>) {
        self.inner.lock().assign_pane(pane)
    }

    /// Swap the active pane with the specified pane_index
    pub fn swap_active_with_index(&self, pane_index: usize, keep_focus: bool) -> Option<()> {
        self.inner
            .lock()
            .swap_active_with_index(pane_index, keep_focus)
    }

    /// Computes the size of the pane that would result if the specified
    /// pane was split in a particular direction.
    /// The intent is to call this prior to spawning the new pane so that
    /// you can create it with the correct size.
    /// May return None if the specified pane_index is invalid.
    pub fn compute_split_size(
        &self,
        pane_index: usize,
        request: SplitRequest,
    ) -> Option<SplitDirectionAndSize> {
        self.inner.lock().compute_split_size(pane_index, request)
    }

    /// Split the pane that has pane_index in the given direction and assign
    /// the right/bottom pane of the newly created split to the provided Pane
    /// instance.  Returns the resultant index of the newly inserted pane.
    /// Both the split and the inserted pane will be resized.
    pub fn split_and_insert(
        &self,
        pane_index: usize,
        request: SplitRequest,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<usize> {
        self.inner
            .lock()
            .split_and_insert(pane_index, request, pane)
    }

    pub fn get_zoomed_pane(&self) -> Option<Arc<dyn Pane>> {
        self.inner.lock().get_zoomed_pane()
    }

    /// Whether `split_and_insert(pane_index, request, ..)` would find room,
    /// without changing anything (zoom included).
    pub fn check_split(&self, pane_index: usize, request: SplitRequest) -> anyhow::Result<()> {
        self.inner.lock().check_split(pane_index, request)
    }

    /// Takes the whole split tree out, leaving the tab without panes (and
    /// so dead). Nobody is told: either `graft` puts the tree into another
    /// tab, or `restore_tree` puts it back.
    pub fn take_tree(&self) -> Option<DetachedTree> {
        self.inner.lock().take_tree()
    }

    /// Puts back a tree that `take_tree` took out of this tab, as it was.
    pub fn restore_tree(&self, tree: DetachedTree) {
        self.inner.lock().restore_tree(tree)
    }

    /// Puts `tree` beside the leaf holding `target_pane_id`, the way
    /// `split_and_insert` puts a new pane there: `request` says on which
    /// side and how much of the leaf's slot it gets. The tree keeps its
    /// own splits, scaled to fit, and its active pane becomes this tab's.
    /// A zoomed tab is unzoomed first.
    ///
    /// Everything is checked before anything changes; on refusal, the tree
    /// is handed back, so that it can be restored where it came from, and
    /// this tab is as it was.
    pub fn graft(
        &self,
        target_pane_id: PaneId,
        request: SplitRequest,
        tree: DetachedTree,
    ) -> Result<(), (anyhow::Error, DetachedTree)> {
        self.inner.lock().graft(target_pane_id, request, tree)
    }

    /// Adds `panes`, in order, to the stack holding `target_pane_id`,
    /// starting at `index` (the end if `None`); `show` becomes the visible
    /// member and the active pane. All of them are sized before any joins,
    /// so a refusal leaves the tab as it was.
    pub fn add_panes_to_stack(
        &self,
        target_pane_id: PaneId,
        index: Option<usize>,
        panes: Vec<Arc<dyn Pane>>,
        show: PaneId,
    ) -> anyhow::Result<()> {
        self.inner
            .lock()
            .add_panes_to_stack(target_pane_id, index, panes, show)
    }

    /// Lays the members of the stack holding `pane_id` out side by side,
    /// left to right in strip order, in leaves of equal width that fill the
    /// stack's slot (`spread_widths`); each becomes a stack of its own. The
    /// focus stays on the pane that had it. A zoomed tab is unzoomed.
    ///
    /// Every pane is resized exactly once and the tab is notified once, so
    /// that a client sees one change and no intermediate layout. A refused
    /// resize leaves the tab as it was.
    ///
    /// Returns `Ok(false)`, changing nothing, if the stack has one member
    /// or a member would get fewer than `SPREAD_MIN_COLS` columns. Fails if
    /// the tab has no header rows (no stacks) or does not hold `pane_id`.
    pub fn spread_stack(&self, pane_id: PaneId) -> anyhow::Result<bool> {
        self.inner.lock().spread_stack(pane_id)
    }

    /// Takes every pane but `keep` out of the tab, which is left holding
    /// `keep` alone across its whole size, and returns all of the tab's
    /// panes, `keep` included, in `iter_all_panes` order, for
    /// `Mux::move_panes_to_new_tabs` to give the others tabs of their own.
    /// Only `keep` is resized, once; a refusal leaves the tab as it was. A
    /// zoomed tab is unzoomed. With a single pane nothing changes.
    pub fn break_up(&self, keep: PaneId) -> anyhow::Result<Vec<Arc<dyn Pane>>> {
        self.inner.lock().break_up(keep)
    }

    /// Reserves `rows` (at most `MAX_HEADER_ROWS`) at the top of every
    /// leaf for its strip, for when `enable_pane_tab_bar` changes while the
    /// tab exists. Every pane is resized once, by the rows that come or go,
    /// and the tab is notified once. Returns whether anything changed.
    ///
    /// Nothing changes if the tab already has `rows`, if taking the strip
    /// away would leave hidden stack members out of reach, or if a leaf has
    /// no room for a member below the new rows.
    pub fn set_header_rows(&self, rows: usize) -> bool {
        self.inner.lock().set_header_rows(rows)
    }
}

impl TabInner {
    fn new(size: &TerminalSize, header_rows: usize) -> Self {
        Self {
            id: TAB_ID.fetch_add(1, ::std::sync::atomic::Ordering::Relaxed),
            pane: Some(Tree::new()),
            size: *size,
            size_before_zoom: *size,
            active: 0,
            zoomed: None,
            title: String::new(),
            recency: Recency::default(),
            header_rows,
            auto_equalize: None,
        }
    }

    /// Whether splits and closes even out the panes, per
    /// `auto_equalize_panes`.
    fn auto_equalize(&self) -> bool {
        self.auto_equalize
            .unwrap_or_else(|| configuration().auto_equalize_panes)
    }

    /// Whether `request` evens out the run of panes it joins rather than
    /// halving the split pane: only a split at the default size does.
    fn splits_evenly(&self, request: &SplitRequest) -> bool {
        request.size == SplitSize::default() && self.auto_equalize()
    }

    fn sync_with_pane_tree<F>(&mut self, size: TerminalSize, root: PaneNode, mut make_pane: F)
    where
        F: FnMut(PaneEntry) -> Arc<dyn Pane>,
    {
        let mut active = None;
        let mut zoomed = None;

        log::debug!("sync_with_pane_tree with size {:?}", size);

        // Must be set before the tree is built and resized, because the
        // members' sizes are derived from it.
        let wire_header_rows = root.header_rows().unwrap_or(0);
        if wire_header_rows > MAX_HEADER_ROWS {
            log::warn!(
                "sync_with_pane_tree: header_rows {} out of range, using {}",
                wire_header_rows,
                MAX_HEADER_ROWS
            );
        }
        self.header_rows = wire_header_rows.min(MAX_HEADER_ROWS);

        let t = build_from_pane_tree(root.into_tree(), &mut active, &mut zoomed, &mut make_pane);
        let mut cursor = t.cursor();

        self.active = 0;
        if let Some(active) = active {
            // Resolve the active pane to its index
            let mut index = 0;
            loop {
                if let Some(stack) = cursor.leaf_mut() {
                    if stack.position_of(active.pane_id()).is_some() {
                        // Found it
                        self.active = index;
                        self.recency.tag(index);
                        break;
                    }
                    index += 1;
                }
                match cursor.preorder_next() {
                    Ok(c) => cursor = c,
                    Err(c) => {
                        // Didn't find it
                        cursor = c;
                        break;
                    }
                }
            }
        }
        self.pane.replace(cursor.tree());
        self.zoomed = zoomed;
        self.size = size;

        self.resize(size);

        log::debug!(
            "sync tab: {:#?} zoomed: {} {:#?}",
            size,
            self.zoomed.is_some(),
            self.iter_panes()
        );
        assert!(self.pane.is_some());
    }

    fn codec_pane_tree(&mut self) -> PaneNode {
        let mux = Mux::get();
        let tab_id = self.id;
        let window_id = match mux.window_containing_tab(tab_id) {
            Some(w) => w,
            None => {
                log::error!("no window contains tab {}", tab_id);
                return PaneNode::Empty;
            }
        };

        let workspace = match mux
            .get_window(window_id)
            .map(|w| w.get_workspace().to_string())
        {
            Some(ws) => ws,
            None => {
                log::error!("window id {} doesn't have a window!?", window_id);
                return PaneNode::Empty;
            }
        };

        let active = self.get_active_pane();
        let zoomed = self.zoomed.as_ref();
        if let Some(root) = self.pane.as_ref() {
            pane_tree(
                root,
                tab_id,
                window_id,
                active.as_ref(),
                zoomed,
                &workspace,
                0,
                0,
                self.header_rows,
            )
        } else {
            PaneNode::Empty
        }
    }

    /// Returns a count of how many panes are in this tab, hidden stack
    /// members included
    fn count_panes(&self) -> usize {
        match &self.pane {
            Some(root) => leaves(root).iter().map(|stack| stack.len()).sum(),
            None => 0,
        }
    }

    fn iter_all_panes(&self) -> Vec<Arc<dyn Pane>> {
        match &self.pane {
            Some(root) => leaves(root)
                .into_iter()
                .flat_map(|stack| stack.panes().iter().cloned())
                .collect(),
            None => vec![],
        }
    }

    fn leaf_index_of(&self, pane_id: PaneId) -> Option<usize> {
        let root = self.pane.as_ref()?;
        leaves(root)
            .iter()
            .position(|stack| stack.position_of(pane_id).is_some())
    }

    /// Runs `f` on the stack of leaf `leaf`; `None` if there is no such leaf.
    fn with_leaf_at<R>(&mut self, leaf: usize, f: impl FnOnce(&mut PaneStack) -> R) -> Option<R> {
        let root = self.pane.as_mut()?;
        leaves_mut(root).into_iter().nth(leaf).map(f)
    }

    /// The slot size of leaf `leaf` in the split layout, ignoring zoom.
    fn slot_of_leaf(&mut self, leaf: usize) -> Option<TerminalSize> {
        let root_size = self.size;
        let cursor = self.pane.take()?.cursor();
        match cursor.go_to_nth_leaf(leaf) {
            Ok(c) => {
                let (_, _, slot) = slot_geometry(&c, root_size);
                self.pane.replace(c.tree());
                Some(slot)
            }
            Err(c) => {
                self.pane.replace(c.tree());
                None
            }
        }
    }

    /// Makes `pane_id` the visible member of leaf `leaf`; does nothing if
    /// it is not a member there. Every change of a stack's visible member
    /// goes through here, so that whatever has to follow such a change is
    /// done in one place. The one exception is removal: `remove_where`
    /// picks the successor itself, and by the time this runs the removed
    /// member is gone from the tree, so `remove_pane_if` hands the zoom
    /// over on its own and only calls this afterwards for the focus rule.
    ///
    /// If `leaf` is the zoomed leaf, the zoom stays and moves to the new
    /// visible member, so that `zoomed` never names a hidden member. All
    /// members of that leaf already have the zoom size. Neither member is
    /// told about it through `Pane::set_zoomed`: on a `ClientPane` that
    /// sends the server a request to zoom or unzoom.
    ///
    /// The member pushed out of view, and the visible member of a leaf
    /// other than the active one, are told directly that they are not
    /// focused: a terminal starts out focused and would otherwise never
    /// flag unseen output. Nobody is told they gained focus and no
    /// `PaneFocused` is sent: the GUI's per-frame focus recording settles
    /// the foreground tab, and a `PaneFocused` from a background tab would
    /// make the GUI switch the window over to it. Callers that move focus
    /// on purpose follow up with `advise_focus_change`, and must set
    /// `self.active` before calling this so the pane they focus is not
    /// told the opposite first.
    fn show_member(&mut self, leaf: usize, pane_id: PaneId) {
        let active = self.active;
        // pane_id is a member of `leaf` (else nothing happens below), so this
        // is whether `leaf` is the zoomed leaf.
        let holds_zoom = self.zoomed_leaf_contains(pane_id);
        let shown = self
            .with_leaf_at(leaf, |stack| {
                let index = stack.position_of(pane_id)?;
                let before = Arc::clone(stack.visible_pane());
                stack.set_visible(index);
                Some((before, Arc::clone(stack.visible_pane())))
            })
            .flatten();
        let (before, now) = match shown {
            Some(shown) => shown,
            None => return,
        };
        if holds_zoom {
            self.zoomed.replace(Arc::clone(&now));
        }
        if before.pane_id() != now.pane_id() {
            before.focus_changed(false);
        }
        if leaf != active {
            now.focus_changed(false);
        }
    }

    /// Runs `f` on the stack of leaf `leaf`, then makes the member that was
    /// visible before visible again. `PaneStack::insert` and `take_at` pick
    /// a new visible member on their own; undoing that leaves the change to
    /// `show_member`, which needs to see the member being replaced.
    fn edit_stack<R>(&mut self, leaf: usize, f: impl FnOnce(&mut PaneStack) -> R) -> Option<R> {
        self.with_leaf_at(leaf, |stack| {
            let shown = stack.visible_pane().pane_id();
            let result = f(stack);
            if let Some(index) = stack.position_of(shown) {
                stack.set_visible(index);
            }
            result
        })
    }

    /// Zoom makes the whole tab the slot of the leaf holding `zoomed`, so
    /// every member of that leaf, hidden ones included, is sized for it.
    fn resize_zoomed_leaf(&mut self, zoomed: &Arc<dyn Pane>, size: TerminalSize) {
        let member = member_size(&size, self.header_rows);
        let resized = self.leaf_index_of(zoomed.pane_id()).and_then(|leaf| {
            self.with_leaf_at(leaf, |stack| {
                stack.resize_all(member).ok();
            })
        });
        if resized.is_none() {
            // Not in the tree; still resize it, as was done before stacks.
            zoomed.resize(member).ok();
        }
    }

    /// Sets the zoom state, returns the prior state
    fn set_zoomed(&mut self, zoomed: bool) -> bool {
        if self.zoomed.is_some() == zoomed {
            // Current zoom state matches intended zoom state,
            // so we have nothing to do.
            return zoomed;
        }
        self.toggle_zoom();
        !zoomed
    }

    fn toggle_zoom(&mut self) {
        let size = self.size;
        if self.zoomed.take().is_some() {
            // We were zoomed, but now we are not.
            // Re-apply the size to the panes
            if let Some(pane) = self.get_active_pane() {
                pane.set_zoomed(false);
            }
            self.size = self.size_before_zoom;
            self.resize(size);
        } else {
            // We weren't zoomed, but now we want to zoom.
            // Locate the active pane
            self.size_before_zoom = size;
            if let Some(pane) = self.get_active_pane() {
                // set_zoomed must reach a ClientPane's server before the
                // resize does: a Resize arriving while the server is not yet
                // zoomed gets written back into its splits as the whole tab
                // size, which then also poisons size_before_zoom.
                pane.set_zoomed(true);
                self.resize_zoomed_leaf(&pane, size);
                self.zoomed.replace(pane);
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn zoomed_leaf_contains(&self, pane_id: PaneId) -> bool {
        let (zoomed_id, root) = match (&self.zoomed, &self.pane) {
            (Some(zoomed), Some(root)) => (zoomed.pane_id(), root),
            _ => return false,
        };
        leaves(root).iter().any(|stack| {
            stack.position_of(zoomed_id).is_some() && stack.position_of(pane_id).is_some()
        })
    }

    fn set_pane_zoomed(&mut self, pane: &Arc<dyn Pane>, zoomed: bool) {
        // With no header rows every leaf holds a single pane, and these arms
        // do what the mux server's SetPaneZoomed handler did before zoom
        // went per leaf: the first arm is then a no-op, as set_active_pane
        // returns early for the pane that is already zoomed.
        match (self.zoomed_leaf_contains(pane.pane_id()), zoomed) {
            (true, true) => self.set_active_pane(pane),
            (true, false) => {
                self.set_zoomed(false);
            }
            (false, true) => {
                self.set_zoomed(false);
                self.set_active_pane(pane);
                self.set_zoomed(true);
            }
            (false, false) => {}
        }
    }

    /// True if any stack holds `pane`, as a visible or hidden member.
    fn contains_pane(&self, pane: PaneId) -> bool {
        self.leaf_index_of(pane).is_some()
    }

    fn contains_visible_pane(&self, pane_id: PaneId) -> bool {
        match &self.pane {
            Some(root) => leaves(root)
                .iter()
                .any(|stack| stack.visible_pane().pane_id() == pane_id),
            None => false,
        }
    }

    /// Walks the pane tree to produce the topologically ordered flattened
    /// list of PositionedPane instances along with their positioning information.
    fn iter_panes(&mut self) -> Vec<PositionedPane> {
        self.iter_panes_impl(true)
    }

    /// Like iter_panes, except that it will include all panes, regardless of
    /// whether one of them is currently zoomed.
    fn iter_panes_ignoring_zoom(&mut self) -> Vec<PositionedPane> {
        self.iter_panes_impl(false)
    }

    /// Each leaf takes the stack of the leaf after it, and the last leaf
    /// takes the first stack. Whole stacks move; the active leaf index stays.
    fn rotate_counter_clockwise(&mut self) {
        {
            let mut stacks = match self.pane.as_mut() {
                Some(root) => leaves_mut(root),
                None => return,
            };
            if stacks.is_empty() {
                return;
            }
            // Bubble the first stack along to the last leaf.
            for i in 1..stacks.len() {
                swap_stacks(&mut stacks, i - 1, i);
            }
        }
        let size = self.size;
        apply_sizes_from_splits(self.pane.as_ref().unwrap(), &size, self.header_rows);
    }

    /// Each leaf takes the stack of the leaf before it, and the first leaf
    /// takes the last stack. Whole stacks move; the active leaf index stays.
    fn rotate_clockwise(&mut self) {
        {
            let mut stacks = match self.pane.as_mut() {
                Some(root) => leaves_mut(root),
                None => return,
            };
            if stacks.is_empty() {
                return;
            }
            // Bubble the last stack back to the first leaf.
            for i in (1..stacks.len()).rev() {
                swap_stacks(&mut stacks, i - 1, i);
            }
        }
        let size = self.size;
        apply_sizes_from_splits(self.pane.as_ref().unwrap(), &size, self.header_rows);
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    /// One entry per leaf, describing its visible member. `top`/`height`
    /// are those of the member itself, below the leaf's header rows.
    fn iter_panes_impl(&mut self, respect_zoom_state: bool) -> Vec<PositionedPane> {
        let mut panes = vec![];
        let header_rows = self.header_rows;

        if respect_zoom_state {
            if let Some(zoomed) = self.zoomed.as_ref() {
                // The zoomed leaf's slot is the whole tab and it keeps its
                // header rows at the top.
                let size = member_size(&self.size, header_rows);
                panes.push(PositionedPane {
                    index: 0,
                    is_active: true,
                    is_zoomed: true,
                    left: 0,
                    top: header_rows,
                    width: size.cols.into(),
                    pixel_width: size.pixel_width.into(),
                    height: size.rows.into(),
                    pixel_height: size.pixel_height.into(),
                    pane: Arc::clone(zoomed),
                });
                return panes;
            }
        }

        let active_idx = self.active;
        let zoomed_id = self.zoomed.as_ref().map(|p| p.pane_id());
        let root_size = self.size;
        let mut cursor = self.pane.take().unwrap().cursor();

        loop {
            if cursor.is_leaf() {
                let index = panes.len();
                let (left, top, slot) = slot_geometry(&cursor, root_size);
                let pane = Arc::clone(cursor.leaf_mut().unwrap().visible_pane());
                let dims = member_size(&slot, header_rows);

                panes.push(PositionedPane {
                    index,
                    is_active: index == active_idx,
                    is_zoomed: zoomed_id == Some(pane.pane_id()),
                    left,
                    top: top + header_rows,
                    width: dims.cols as _,
                    height: dims.rows as _,
                    pixel_width: dims.pixel_width as _,
                    pixel_height: dims.pixel_height as _,
                    pane,
                });
            }

            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }

        panes
    }

    fn iter_stacks(&mut self) -> Vec<PositionedStack> {
        let root_size = self.size;

        if let Some(zoomed) = self.zoomed.as_ref() {
            let zoomed_id = zoomed.pane_id();
            let found = self.pane.as_ref().and_then(|root| {
                leaves(root)
                    .into_iter()
                    .enumerate()
                    .find(|(_, stack)| stack.position_of(zoomed_id).is_some())
                    .map(|(index, stack)| (index, stack.panes().to_vec(), stack.visible_index()))
            });
            if let Some((index, panes, visible)) = found {
                // The real leaf index is kept here, where iter_panes reports
                // 0 for the zoomed pane: the tab strip has to name its leaf.
                return vec![PositionedStack {
                    index,
                    is_active: true,
                    is_zoomed: true,
                    left: 0,
                    top: 0,
                    width: root_size.cols,
                    height: root_size.rows,
                    pixel_width: root_size.pixel_width,
                    pixel_height: root_size.pixel_height,
                    panes,
                    visible,
                }];
            }
        }

        let mut stacks = vec![];
        let active_idx = self.active;
        let mut cursor = match self.pane.take() {
            Some(root) => root.cursor(),
            None => return stacks,
        };

        loop {
            if cursor.is_leaf() {
                let index = stacks.len();
                let (left, top, slot) = slot_geometry(&cursor, root_size);
                if let Some(stack) = cursor.leaf_mut() {
                    stacks.push(PositionedStack {
                        index,
                        is_active: index == active_idx,
                        is_zoomed: false,
                        left,
                        top,
                        width: slot.cols,
                        height: slot.rows,
                        pixel_width: slot.pixel_width,
                        pixel_height: slot.pixel_height,
                        panes: stack.panes().to_vec(),
                        visible: stack.visible_index(),
                    });
                }
            }

            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }

        stacks
    }

    fn iter_splits(&mut self) -> Vec<PositionedSplit> {
        let mut dividers = vec![];
        if self.zoomed.is_some() {
            return dividers;
        }

        let mut cursor = self.pane.take().unwrap().cursor();
        let mut index = 0;

        loop {
            if !cursor.is_leaf() {
                let mut left = 0usize;
                let mut top = 0usize;
                for (branch, p) in cursor.path_to_root() {
                    if let Some(p) = p {
                        if branch == PathBranch::IsRight {
                            left += p.left_of_second();
                            top += p.top_of_second();
                        }
                    }
                }
                if let Ok(Some(node)) = cursor.node_mut() {
                    match node.direction {
                        SplitDirection::Horizontal => left += node.first.cols as usize,
                        SplitDirection::Vertical => top += node.first.rows as usize,
                    }

                    dividers.push(PositionedSplit {
                        index,
                        direction: node.direction,
                        left,
                        top,
                        size: if node.direction == SplitDirection::Horizontal {
                            node.height() as usize
                        } else {
                            node.width() as usize
                        },
                    })
                }
                index += 1;
            }

            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }

        dividers
    }

    fn get_size(&self) -> TerminalSize {
        self.size
    }

    fn resize(&mut self, size: TerminalSize) {
        if size.rows == 0 || size.cols == 0 {
            // Ignore "impossible" resize requests
            return;
        }

        if let Some(zoomed) = self.zoomed.clone() {
            self.size = size;
            self.resize_zoomed_leaf(&zoomed, size);
        } else {
            let size = self.fit_splits_to(size);

            // And then resize the individual panes to match
            apply_sizes_from_splits(self.pane.as_mut().unwrap(), &size, self.header_rows);
        }

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    /// Fits the split layout to `size`, raised to the layout's minimum, and
    /// makes that the tab's size, which it returns. No pane is resized.
    fn fit_splits_to(&mut self, size: TerminalSize) -> TerminalSize {
        let dims = cell_dimensions(&size);
        let header_rows = self.header_rows;
        let (min_x, min_y) = compute_min_size(self.pane.as_ref().unwrap(), header_rows);
        let current_size = self.size;

        // Constrain the new size to the minimum possible dimensions
        let cols = size.cols.max(min_x);
        let rows = size.rows.max(min_y);
        let size = TerminalSize {
            rows,
            cols,
            pixel_width: cols * dims.pixel_width,
            pixel_height: rows * dims.pixel_height,
            dpi: dims.dpi,
        };

        // Update the split nodes with adjusted sizes
        adjust_x_size(
            self.pane.as_mut().unwrap(),
            cols as isize - current_size.cols as isize,
            &dims,
            header_rows,
        );
        adjust_y_size(
            self.pane.as_mut().unwrap(),
            rows as isize - current_size.rows as isize,
            &dims,
            header_rows,
        );

        self.size = size;
        size
    }

    fn apply_pane_size(&mut self, pane_size: TerminalSize, cursor: &mut Cursor) {
        let cell_width = pane_size
            .pixel_width
            .checked_div(pane_size.cols)
            .unwrap_or(1);
        let cell_height = pane_size
            .pixel_height
            .checked_div(pane_size.rows)
            .unwrap_or(1);
        // Floors for the two sides, only enforced with header rows so that
        // header_rows = 0 keeps upstream's cascade exactly.
        let enforce_floors = self.header_rows > 0;
        let (min_first, min_second) = match cursor.subtree() {
            Tree::Node { left, right, .. } if enforce_floors => (
                compute_min_size(left, self.header_rows),
                compute_min_size(right, self.header_rows),
            ),
            _ => ((1, 1), (1, 1)),
        };
        if let Ok(Some(node)) = cursor.node_mut() {
            // Adjust the size of the node; we preserve the size of the first
            // child and adjust the second, so if we are split down the middle
            // and the window is made wider, the right column will grow in
            // size, leaving the left at its current width.
            if node.direction == SplitDirection::Horizontal {
                node.first.rows = pane_size.rows;
                node.second.rows = pane_size.rows;

                node.second.cols = pane_size.cols.saturating_sub(1 + node.first.cols);
            } else {
                node.first.cols = pane_size.cols;
                node.second.cols = pane_size.cols;

                if enforce_floors
                    && pane_size.rows.saturating_sub(1 + node.first.rows) < min_second.1
                {
                    // Keeping the first child would squeeze the second below
                    // its minimum, so give back rows from the first.
                    node.first.rows = min_first
                        .1
                        .max(pane_size.rows.saturating_sub(1 + min_second.1));
                }
                node.second.rows = pane_size.rows.saturating_sub(1 + node.first.rows);
            }
            node.first.pixel_width = node.first.cols * cell_width;
            node.first.pixel_height = node.first.rows * cell_height;

            node.second.pixel_width = node.second.cols * cell_width;
            node.second.pixel_height = node.second.rows * cell_height;
        }
    }

    fn rebuild_splits_sizes_from_contained_panes(&mut self) {
        if self.zoomed.is_some() {
            return;
        }

        fn compute_size(node: &mut Tree, header_rows: usize) -> Option<TerminalSize> {
            match node {
                Tree::Empty => None,
                Tree::Leaf(stack) => {
                    // All members share one size; the slot adds the header
                    // rows back on top of it.
                    let dims = stack.visible_pane().get_dimensions();
                    let size = TerminalSize {
                        cols: dims.cols,
                        rows: dims.viewport_rows,
                        pixel_height: dims.pixel_height,
                        pixel_width: dims.pixel_width,
                        dpi: dims.dpi,
                    };
                    Some(slot_size(&size, header_rows))
                }
                Tree::Node { left, right, data } => {
                    if let Some(data) = data {
                        if let Some(first) = compute_size(left, header_rows) {
                            data.first = first;
                        }
                        if let Some(second) = compute_size(right, header_rows) {
                            data.second = second;
                        }
                        Some(data.size())
                    } else {
                        None
                    }
                }
            }
        }

        let header_rows = self.header_rows;
        if let Some(root) = self.pane.as_mut() {
            if let Some(size) = compute_size(root, header_rows) {
                self.size = size;
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn resize_split_by(&mut self, split_index: usize, delta: isize) {
        if self.zoomed.is_some() {
            return;
        }

        let mut cursor = self.pane.take().unwrap().cursor();
        let mut index = 0;

        // Position cursor on the specified split
        loop {
            if !cursor.is_leaf() {
                if index == split_index {
                    // Found it
                    break;
                }
                index += 1;
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    // Didn't find it
                    self.pane.replace(c.tree());
                    return;
                }
            }
        }

        // Now cursor is looking at the split
        self.adjust_node_at_cursor(&mut cursor, delta);
        self.cascade_size_from_cursor(cursor);
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn adjust_node_at_cursor(&mut self, cursor: &mut Cursor, delta: isize) {
        let cell_dimensions = self.cell_dimensions();
        let header_rows = self.header_rows;
        // With header rows a side may itself be a nested split, so its floor
        // is the whole subtree's minimum; otherwise the fixed floor of one
        // row keeps upstream behaviour.
        let (min_first, min_second) = match cursor.subtree() {
            Tree::Node { left, right, .. } if header_rows > 0 => (
                compute_min_size(left, header_rows).1 as isize,
                compute_min_size(right, header_rows).1 as isize,
            ),
            _ => (
                min_leaf_rows(header_rows) as isize,
                min_leaf_rows(header_rows) as isize,
            ),
        };
        if let Ok(Some(node)) = cursor.node_mut() {
            match node.direction {
                SplitDirection::Horizontal => {
                    let width = node.width();

                    let mut cols = node.first.cols as isize;
                    cols = cols
                        .saturating_add(delta)
                        .max(1)
                        .min((width as isize).saturating_sub(2));
                    node.first.cols = cols as usize;
                    node.first.pixel_width =
                        node.first.cols.saturating_mul(cell_dimensions.pixel_width);

                    node.second.cols = width.saturating_sub(node.first.cols.saturating_add(1));
                    node.second.pixel_width =
                        node.second.cols.saturating_mul(cell_dimensions.pixel_width);
                }
                SplitDirection::Vertical => {
                    let height = node.height();

                    // Each side keeps at least one member row below its
                    // header rows.
                    let mut rows = node.first.rows as isize;
                    rows = rows
                        .saturating_add(delta)
                        .max(min_first)
                        .min((height as isize).saturating_sub(1 + min_second));
                    // The bound above goes negative only for a tree that is
                    // already too small for its floors; keep that from
                    // wrapping to a huge row count.
                    node.first.rows = rows.max(0) as usize;
                    node.first.pixel_height =
                        node.first.rows.saturating_mul(cell_dimensions.pixel_height);

                    node.second.rows = height.saturating_sub(node.first.rows.saturating_add(1));
                    node.second.pixel_height = node
                        .second
                        .rows
                        .saturating_mul(cell_dimensions.pixel_height);
                }
            }
        }
    }

    fn cascade_size_from_cursor(&mut self, mut cursor: Cursor) {
        // Now we need to cascade this down to children
        match cursor.preorder_next() {
            Ok(c) => cursor = c,
            Err(c) => {
                self.pane.replace(c.tree());
                return;
            }
        }
        let root_size = self.size;
        let header_rows = self.header_rows;

        loop {
            // Figure out the available size by looking at our immediate parent node.
            // If we are the root, look at the provided new size
            let pane_size = if let Some((branch, Some(parent))) = cursor.path_to_root().next() {
                if branch == PathBranch::IsRight {
                    parent.second
                } else {
                    parent.first
                }
            } else {
                root_size
            };

            if cursor.is_leaf() {
                // Apply our size to the tty
                cursor
                    .leaf_mut()
                    .map(|stack| stack.resize_all(member_size(&pane_size, header_rows)));
            } else {
                self.apply_pane_size(pane_size, &mut cursor);
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
    }

    fn adjust_pane_size(&mut self, direction: PaneDirection, amount: usize) {
        if self.zoomed.is_some() {
            return;
        }
        let active_index = self.active;
        let mut cursor = self.pane.take().unwrap().cursor();
        let mut index = 0;

        // Position cursor on the active leaf
        loop {
            if cursor.is_leaf() {
                if index == active_index {
                    // Found it
                    break;
                }
                index += 1;
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    // Didn't find it
                    self.pane.replace(c.tree());
                    return;
                }
            }
        }

        // We are on the active leaf.
        // Now we go up until we find the parent node that is
        // aligned with the desired direction.
        let split_direction = match direction {
            PaneDirection::Left | PaneDirection::Right => SplitDirection::Horizontal,
            PaneDirection::Up | PaneDirection::Down => SplitDirection::Vertical,
            PaneDirection::Next | PaneDirection::Prev => unreachable!(),
        };
        let delta = match direction {
            PaneDirection::Down | PaneDirection::Right => amount as isize,
            PaneDirection::Up | PaneDirection::Left => -(amount as isize),
            PaneDirection::Next | PaneDirection::Prev => unreachable!(),
        };
        loop {
            match cursor.go_up() {
                Ok(mut c) => {
                    if let Ok(Some(node)) = c.node_mut() {
                        if node.direction == split_direction {
                            self.adjust_node_at_cursor(&mut c, delta);
                            self.cascade_size_from_cursor(c);
                            return;
                        }
                    }

                    cursor = c;
                }

                Err(c) => {
                    self.pane.replace(c.tree());
                    return;
                }
            }
        }
    }

    fn activate_pane_direction(&mut self, direction: PaneDirection) {
        if self.zoomed.is_some() {
            if !configuration().unzoom_on_switch_pane {
                return;
            }
            self.toggle_zoom();
        }
        if let Some(panel_idx) = self.get_pane_direction(direction, false) {
            self.set_active_idx(panel_idx);
        }
        let mux = Mux::get();
        if let Some(window_id) = mux.window_containing_tab(self.id) {
            mux.notify(MuxNotification::WindowInvalidated(window_id));
        }
    }

    fn get_pane_direction(&mut self, direction: PaneDirection, ignore_zoom: bool) -> Option<usize> {
        let mut panes = if ignore_zoom {
            self.iter_panes_ignoring_zoom()
        } else {
            self.iter_panes()
        };

        // Adjacency is a property of the slots: a pane below another one
        // starts after the lower leaf's header rows, so compare the slots or
        // vertically stacked panes never find each other.
        let header_rows = self.header_rows;
        for pane in panes.iter_mut() {
            pane.top = pane.top.saturating_sub(header_rows);
            pane.height += header_rows;
        }

        let active = match panes.iter().find(|pane| pane.is_active) {
            Some(p) => p,
            None => {
                // No active pane somehow...
                return Some(0);
            }
        };

        if matches!(direction, PaneDirection::Next | PaneDirection::Prev) {
            let max_pane_id = panes.iter().map(|p| p.index).max().unwrap_or(active.index);

            return Some(if direction == PaneDirection::Next {
                if active.index == max_pane_id {
                    0
                } else {
                    active.index + 1
                }
            } else {
                if active.index == 0 {
                    max_pane_id
                } else {
                    active.index - 1
                }
            });
        }

        let mut best = None;

        let recency = &self.recency;

        fn edge_intersects(
            active_start: usize,
            active_size: usize,
            current_start: usize,
            current_size: usize,
        ) -> bool {
            intersects_range(
                &(active_start..active_start + active_size),
                &(current_start..current_start + current_size),
            )
        }

        for pane in &panes {
            let score = match direction {
                PaneDirection::Right => {
                    if pane.left == active.left + active.width + 1
                        && edge_intersects(active.top, active.height, pane.top, pane.height)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Left => {
                    if pane.left + pane.width + 1 == active.left
                        && edge_intersects(active.top, active.height, pane.top, pane.height)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Up => {
                    if pane.top + pane.height + 1 == active.top
                        && edge_intersects(active.left, active.width, pane.left, pane.width)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Down => {
                    if active.top + active.height + 1 == pane.top
                        && edge_intersects(active.left, active.width, pane.left, pane.width)
                    {
                        1 + recency.score(pane.index)
                    } else {
                        0
                    }
                }
                PaneDirection::Next | PaneDirection::Prev => unreachable!(),
            };

            if score > 0 {
                let target = match best.take() {
                    Some((best_score, best_pane)) if best_score > score => (best_score, best_pane),
                    _ => (score, pane),
                };
                best.replace(target);
            }
        }

        if let Some((_, target)) = best.take() {
            return Some(target.index);
        }
        None
    }

    fn prune_dead_panes(&mut self) -> bool {
        let mux = Mux::get();
        !self
            .remove_pane_if(
                |pane| {
                    // If the pane is no longer known to the mux, then its liveness
                    // state isn't guaranteed to be monitored or updated, so let's
                    // consider the pane effectively dead if it isn't in the mux.
                    // <https://github.com/wezterm/wezterm/issues/4030>
                    let in_mux = mux.get_pane(pane.pane_id()).is_some();
                    let dead = pane.is_dead();
                    log::trace!(
                        "prune_dead_panes: pane_id={} dead={} in_mux={}",
                        pane.pane_id(),
                        dead,
                        in_mux
                    );
                    dead || !in_mux
                },
                true,
            )
            .is_empty()
    }

    fn kill_pane(&mut self, pane_id: PaneId) -> bool {
        !self
            .remove_pane_if(|pane| pane.pane_id() == pane_id, true)
            .is_empty()
    }

    fn kill_panes_in_domain(&mut self, domain: DomainId) -> bool {
        !self
            .remove_pane_if(|pane| pane.domain_id() == domain, true)
            .is_empty()
    }

    fn remove_pane(&mut self, pane_id: PaneId) -> Option<Arc<dyn Pane>> {
        let panes = self.remove_pane_if(|pane| pane.pane_id() == pane_id, false);
        for pane in panes {
            return Some(pane);
        }
        None
    }

    /// Removes every pane, visible or hidden, for which `f` returns true.
    /// A leaf is only unsplit once its stack is empty.
    fn remove_pane_if<F>(&mut self, f: F, kill: bool) -> Vec<Arc<dyn Pane>>
    where
        F: Fn(&Arc<dyn Pane>) -> bool,
    {
        let mut dead_panes = vec![];
        let zoomed_pane = self.zoomed.as_ref().map(|p| p.pane_id());

        {
            let root_size = self.size;
            let header_rows = self.header_rows;
            // With auto_equalize_panes the walk below only lays the splits
            // out; afterwards the run each closed leaf left is evened out,
            // and each pane whose slot changed is resized once. Not while
            // zoomed: the splits then hold the size from before the zoom.
            let even = self.zoomed.is_none() && self.auto_equalize();
            let before = match self.pane.as_ref() {
                Some(root) if even => slots_by_pane(root, &root_size),
                _ => HashMap::new(),
            };
            // Where each closed leaf's sibling took its parent's place: the
            // path there and the direction of the parent split.
            let mut even_spots: Vec<(Vec<PathStep>, SplitDirection)> = vec![];
            let mut cursor = self.pane.take().unwrap().cursor();
            let mut pane_index = 0;
            let mut removed_indices = vec![];
            let cell_dims = self.cell_dimensions();
            // Set once a leaf has been unsplit; from then on the layout of
            // the rest of the tree has to be re-applied as we walk it.
            let mut layout_changed = false;
            // Members that took over from a removed visible member.
            let mut successors = vec![];

            loop {
                // Figure out the available size by looking at our immediate parent node.
                // If we are the root, look at the tab size
                let pane_size = if let Some((branch, Some(parent))) = cursor.path_to_root().next() {
                    if branch == PathBranch::IsRight {
                        parent.second
                    } else {
                        parent.first
                    }
                } else {
                    root_size
                };

                if cursor.is_leaf() {
                    let stack = cursor.leaf_mut().unwrap();
                    let shown_before = stack.visible_pane().pane_id();
                    let removed = stack.remove_where(&f);
                    let emptied = stack.is_empty();
                    if !emptied && stack.visible_pane().pane_id() != shown_before {
                        successors.push(stack.visible_pane().pane_id());
                    }
                    if let Some(zoomed_id) = zoomed_pane {
                        if removed.iter().any(|p| p.pane_id() == zoomed_id) {
                            if emptied {
                                // The zoomed leaf is going away, and the
                                // zoom with it.
                                self.zoomed.take();
                            } else {
                                // The leaf stays zoomed and the zoom passes
                                // to the member that took over, which already
                                // has the zoom size. This has to happen here:
                                // show_member, run below, no longer finds the
                                // removed pane in the tree to see it go.
                                // Pane::set_zoomed is left alone, as in
                                // show_member.
                                self.zoomed.replace(Arc::clone(stack.visible_pane()));
                            }
                        }
                    }
                    dead_panes.extend(removed);

                    if emptied {
                        removed_indices.push(pane_index);
                        if even {
                            let mut up = cursor.path_to_root();
                            if let Some((_, Some(parent))) = up.next() {
                                let mut path: Vec<PathStep> = up
                                    .filter_map(|(branch, node)| {
                                        node.as_ref().map(|node| {
                                            (node.direction, branch == PathBranch::IsRight)
                                        })
                                    })
                                    .collect();
                                path.reverse();
                                even_spots.push((path, parent.direction));
                            }
                        }
                        let parent;
                        match cursor.unsplit_leaf() {
                            Ok((c, _empty_stack, p)) => {
                                parent = p.unwrap();
                                cursor = c;
                            }
                            Err(c) => {
                                // We might be the root, for example
                                if c.is_top() && c.is_leaf() {
                                    self.pane.replace(Tree::Empty);
                                } else {
                                    self.pane.replace(c.tree());
                                }
                                break;
                            }
                        };
                        layout_changed = true;

                        // Now we need to increase the size of the current node
                        // and propagate the revised size to its children.
                        let size = TerminalSize {
                            rows: parent.height(),
                            cols: parent.width(),
                            pixel_width: cell_dims.pixel_width * parent.width(),
                            pixel_height: cell_dims.pixel_height * parent.height(),
                            dpi: cell_dims.dpi,
                        };

                        if let Some(unsplit) = cursor.leaf_mut() {
                            if !even {
                                unsplit.resize_all(member_size(&size, header_rows)).ok();
                            }
                        } else {
                            self.apply_pane_size(size, &mut cursor);
                        }
                    } else if layout_changed && !even {
                        // Apply our revised size to the tty
                        stack.resize_all(member_size(&pane_size, header_rows)).ok();
                    }

                    pane_index += 1;
                } else if layout_changed {
                    self.apply_pane_size(pane_size, &mut cursor);
                }
                match cursor.preorder_next() {
                    Ok(c) => cursor = c,
                    Err(c) => {
                        self.pane.replace(c.tree());
                        break;
                    }
                }
            }

            if even && layout_changed {
                if let Some(root) = self.pane.as_mut() {
                    for (path, direction) in &even_spots {
                        even_out_run_at(
                            root,
                            &root_size,
                            path,
                            *direction,
                            &cell_dims,
                            header_rows,
                        );
                    }
                    // Panes that refuse keep their old size, as above.
                    resize_changed_leaves(root, &root_size, &before, header_rows).ok();
                }
            }

            // Figure out which pane should now be active.
            // If panes earlier than the active pane were closed, then we
            // need to shift the active pane down
            let active_idx = self.active;
            removed_indices.retain(|&idx| idx <= active_idx);
            self.active = active_idx.saturating_sub(removed_indices.len());

            // remove_where already made each successor visible, and the zoom
            // was handed over above; show_member still runs for its focus
            // rule, which can only be applied once the tree is back in place
            // and the active leaf is settled. Header-less tabs have
            // single-member stacks and never get here.
            for pane_id in successors {
                if let Some(leaf) = self.leaf_index_of(pane_id) {
                    self.show_member(leaf, pane_id);
                }
            }

            // Re-laying the splits out above gave the zoomed leaf its slot's
            // size, while the zoom stays: give it the whole tab back. Left as
            // upstream has it without header rows.
            if layout_changed && header_rows > 0 {
                if let Some(zoomed) = self.zoomed.clone() {
                    self.resize_zoomed_leaf(&zoomed, self.size);
                }
            }
        }

        if !dead_panes.is_empty() && kill {
            let to_kill: Vec<_> = dead_panes.iter().map(|p| p.pane_id()).collect();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                for pane_id in to_kill.into_iter() {
                    mux.remove_pane(pane_id);
                }
            })
            .detach();
        }
        dead_panes
    }

    fn can_close_without_prompting(&mut self, reason: CloseReason) -> bool {
        // Hidden stack members count too: closing the tab closes them.
        self.iter_all_panes()
            .iter()
            .all(|pane| pane.can_close_without_prompting(reason))
    }

    fn is_dead(&mut self) -> bool {
        // Make sure we account for all panes, so that we don't
        // kill the whole tab if the zoomed pane is dead!
        // Hidden stack members keep the tab alive just the same.
        self.iter_all_panes().iter().all(|pane| pane.is_dead())
    }

    /// The zoomed pane if any, else the visible member of the active leaf.
    fn get_active_pane(&mut self) -> Option<Arc<dyn Pane>> {
        if let Some(zoomed) = self.zoomed.as_ref() {
            return Some(Arc::clone(zoomed));
        }

        let root = self.pane.as_ref()?;
        leaves(root)
            .get(self.active)
            .map(|stack| Arc::clone(stack.visible_pane()))
    }

    fn get_active_idx(&self) -> usize {
        self.active
    }

    fn set_active_pane(&mut self, pane: &Arc<dyn Pane>) {
        let prior = self.get_active_pane();

        if is_pane(pane, &prior.as_ref()) {
            return;
        }

        let pane_id = pane.pane_id();
        // Switching to another member of the zoomed leaf is not switching
        // panes: show_member below hands the zoom over to it. Without
        // header rows the only member is the zoomed pane itself, which
        // returned above, so this behaves as before.
        if self.zoomed.is_some() && !self.zoomed_leaf_contains(pane_id) {
            if !configuration().unzoom_on_switch_pane {
                return;
            }
            self.toggle_zoom();
        }

        if let Some(leaf) = self.leaf_index_of(pane_id) {
            self.active = leaf;
            self.recency.tag(leaf);
            // Bring a hidden target forward. The leaf is already active, so
            // the target is not told it lost focus just before gaining it;
            // for a visible target this changes nothing.
            self.show_member(leaf, pane_id);
            self.advise_focus_change(prior);
        }
    }

    fn activate_stack_relative(&mut self, delta: isize) {
        let next = self
            .with_leaf_at(self.active, |stack| {
                let len = stack.len();
                if len < 2 {
                    return None;
                }
                // Reduce delta first so that adding it cannot overflow.
                let step = delta.rem_euclid(len as isize) as usize;
                let index = (stack.visible_index() + step) % len;
                stack.panes().get(index).cloned()
            })
            .flatten();
        if let Some(pane) = next {
            self.set_active_pane(&pane);
        }
    }

    /// See `Tab::neighbor_stack_target`.
    fn neighbor_stack_target(&mut self, direction: PaneDirection) -> Option<(PaneId, usize)> {
        if self.zoomed.is_some() {
            return None;
        }
        let leaf = self.get_pane_direction(direction, false)?;
        let stack = self
            .iter_stacks()
            .into_iter()
            .find(|stack| stack.index == leaf)?;
        let visible = stack.panes.get(stack.visible)?;
        Some((visible.pane_id(), stack.visible + 1))
    }

    /// The header rows, which a stacking operation needs: without them a
    /// tab has no strip to show its members in.
    fn require_header_rows(&self) -> anyhow::Result<usize> {
        match self.header_rows {
            0 => anyhow::bail!(
                "tab {} has no header rows, so it cannot stack panes",
                self.id
            ),
            header_rows => Ok(header_rows),
        }
    }

    /// The leaf holding `pane_id`, or an error naming the pane and the tab.
    fn leaf_of(&self, pane_id: PaneId) -> anyhow::Result<usize> {
        self.leaf_index_of(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} is not in tab {}", pane_id, self.id))
    }

    fn add_pane_to_stack(
        &mut self,
        target_pane_id: PaneId,
        index: Option<usize>,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<()> {
        let header_rows = self.require_header_rows()?;
        let leaf = self.leaf_of(target_pane_id)?;
        let pane_id = pane.pane_id();
        if self.contains_pane(pane_id) {
            // A pane in two stacks would confuse leaf_index_of and closing.
            anyhow::bail!("pane {} is already in tab {}", pane_id, self.id);
        }
        // The zoomed leaf's slot is the whole tab, whatever the splits say.
        let slot = if self.zoomed_leaf_contains(target_pane_id) {
            self.size
        } else {
            self.slot_of_leaf(leaf)
                .ok_or_else(|| anyhow::anyhow!("tab {} has no leaf {}", self.id, leaf))?
        };
        // Every member of a stack has the same size. Size it before it joins,
        // so that a refusal leaves the tab as it was, as in split_and_insert.
        pane.resize(member_size(&slot, header_rows))?;

        self.edit_stack(leaf, |stack| {
            let index = index.unwrap_or(stack.visible_index() + 1);
            stack.insert(index, pane);
        });
        self.show_member(leaf, pane_id);

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(())
    }

    fn move_pane_to_stack(
        &mut self,
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    ) -> anyhow::Result<()> {
        let header_rows = self.require_header_rows()?;
        let from_leaf = self.leaf_of(pane_id)?;
        let to_leaf = self.leaf_of(target_pane_id)?;

        if from_leaf == to_leaf {
            // A reorder: sizes and the active leaf stay as they are, and the
            // moved pane ends up as the visible member.
            self.edit_stack(to_leaf, |stack| {
                if let Some(pane) = stack.position_of(pane_id).and_then(|i| stack.take_at(i)) {
                    stack.insert(index, pane);
                }
            });
            self.show_member(to_leaf, pane_id);
        } else {
            self.set_zoomed(false);
            // When other members stay behind, taking the pane out leaves the
            // splits as they are, so its new size is known now: size it
            // before anything moves, and a refusal leaves the tab as it was,
            // as in add_pane_to_stack. Otherwise its leaf goes away and the
            // target's slot is only known afterwards (see below).
            let sized_up_front =
                self.with_leaf_at(from_leaf, |stack| stack.len() > 1) == Some(true);
            if sized_up_front {
                let slot = self
                    .slot_of_leaf(to_leaf)
                    .ok_or_else(|| anyhow::anyhow!("tab {} has no leaf {}", self.id, to_leaf))?;
                let pane = self
                    .with_leaf_at(from_leaf, |stack| {
                        stack
                            .position_of(pane_id)
                            .map(|i| Arc::clone(&stack.panes()[i]))
                    })
                    .flatten()
                    .ok_or_else(|| {
                        anyhow::anyhow!("pane {} vanished from tab {}", pane_id, self.id)
                    })?;
                pane.resize(member_size(&slot, header_rows))?;
            }
            // The pane being moved may be the active one; take this before
            // it leaves, so that moving the active pane notifies nobody.
            let prior = self.get_active_pane();
            let pane = self
                .remove_pane(pane_id)
                .ok_or_else(|| anyhow::anyhow!("pane {} vanished from tab {}", pane_id, self.id))?;
            // Taking the pane out may have unsplit its leaf and renumbered
            // the leaves after it.
            let to_leaf = self.leaf_index_of(target_pane_id).ok_or_else(|| {
                anyhow::anyhow!("pane {} vanished from tab {}", target_pane_id, self.id)
            })?;
            // The pane has already left its old leaf, so failing to land it
            // must be reported rather than silently dropping the pane.
            self.edit_stack(to_leaf, |stack| {
                stack.insert(index, Arc::clone(&pane));
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no stack at leaf {} to receive pane {} in tab {}",
                    to_leaf,
                    pane_id,
                    self.id
                )
            })?;
            if !sized_up_front {
                if let Some(slot) = self.slot_of_leaf(to_leaf) {
                    // The pane has already left its old leaf, so a refusal
                    // can't undo the move any more; it keeps its old size
                    // instead.
                    if let Err(err) = pane.resize(member_size(&slot, header_rows)) {
                        log::error!("move_pane_to_stack: resizing pane {}: {:#}", pane_id, err);
                    }
                }
            }
            // Activate before showing: otherwise show_member would tell the
            // moved pane, which may be the focused one, that it lost focus,
            // and advise_focus_change sees no change to correct that.
            self.active = to_leaf;
            self.recency.tag(to_leaf);
            self.show_member(to_leaf, pane_id);
            self.advise_focus_change(prior);
        }

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(())
    }

    fn advise_focus_change(&mut self, prior: Option<Arc<dyn Pane>>) {
        // There is no Mux in unit tests; the panes are still told.
        let mux = Mux::try_get();
        let current = self.get_active_pane();
        match (prior, current) {
            (Some(prior), Some(current)) if prior.pane_id() != current.pane_id() => {
                prior.focus_changed(false);
                current.focus_changed(true);
                if let Some(mux) = &mux {
                    mux.notify(MuxNotification::PaneFocused(current.pane_id()));
                }
            }
            (None, Some(current)) => {
                current.focus_changed(true);
                if let Some(mux) = &mux {
                    mux.notify(MuxNotification::PaneFocused(current.pane_id()));
                }
            }
            (Some(prior), None) => {
                prior.focus_changed(false);
            }
            (Some(_), Some(_)) | (None, None) => {
                // no change
            }
        }
    }

    fn set_active_idx(&mut self, pane_index: usize) {
        let prior = self.get_active_pane();
        self.active = pane_index;
        self.recency.tag(pane_index);
        self.advise_focus_change(prior);
    }

    fn assign_pane(&mut self, pane: &Arc<dyn Pane>) {
        match Tree::new()
            .cursor()
            .assign_top(PaneStack::new(Arc::clone(pane)))
        {
            Ok(c) => self.pane = Some(c.tree()),
            Err(_) => panic!("tried to assign root pane to non-empty tree"),
        }
        // The caller sized the pane for the whole tab; make room for the
        // header rows. Header-less tabs skip this to keep the resize count
        // unchanged (a tmux pane forwards every resize to tmux).
        if self.header_rows > 0 {
            pane.resize(member_size(&self.size, self.header_rows)).ok();
        }
    }

    fn cell_dimensions(&self) -> TerminalSize {
        cell_dimensions(&self.size)
    }

    /// Swaps the whole stack of the active leaf with that of leaf
    /// `pane_index`.
    fn swap_active_with_index(&mut self, pane_index: usize, keep_focus: bool) -> Option<()> {
        let active_idx = self.get_active_idx();
        let prior = self.get_active_pane()?;
        log::trace!(
            "swap_active_with_index: pane_index {} active {}",
            pane_index,
            active_idx
        );

        {
            let mut stacks = leaves_mut(self.pane.as_mut()?);
            if pane_index >= stacks.len() {
                log::trace!("didn't find pane {pane_index}");
                return None;
            }
            if active_idx >= stacks.len() {
                log::trace!("didn't find active {active_idx}");
                return None;
            }
            swap_stacks(&mut stacks, pane_index, active_idx);
        }

        // Advise the panes of their new sizes
        let size = self.size;
        apply_sizes_from_splits(self.pane.as_ref().unwrap(), &size, self.header_rows);

        // And update focus
        if keep_focus {
            self.set_active_idx(pane_index);
        } else {
            self.advise_focus_change(Some(prior));
        }
        None
    }

    fn compute_split_size(
        &mut self,
        pane_index: usize,
        request: SplitRequest,
    ) -> Option<SplitDirectionAndSize> {
        let cell_dims = self.cell_dimensions();

        // A leaf needs a member row below its header rows.
        let min_rows = min_leaf_rows(self.header_rows);

        if self.splits_evenly(&request) && !(request.top_level && self.zoomed.is_some()) {
            if !request.top_level {
                // As below.
                self.set_zoomed(false);
            }
            // Any stack does to stand in for the new pane's while laying
            // the split out.
            let leaf = if request.top_level { 0 } else { pane_index };
            if let Some(stand_in) = self.with_leaf_at(leaf, |stack| stack.clone()) {
                if let Ok((_, _, split)) = self.plan_even_split(pane_index, request, stand_in) {
                    return Some(split);
                }
            }
            // Fall through: split_and_insert will refuse as before.
        }

        if request.top_level {
            return Some(split_slot(&self.size, request, min_rows, &cell_dims));
        }

        // Ensure that we're not zoomed, otherwise we'll end up in
        // a bogus split state (https://github.com/wezterm/wezterm/issues/723)
        self.set_zoomed(false);

        // Split the leaf's slot, header rows included, not just its member.
        self.slot_of_leaf(pane_index)
            .map(|slot| split_slot(&slot, request, min_rows, &cell_dims))
    }

    fn check_split(&mut self, pane_index: usize, request: SplitRequest) -> anyhow::Result<()> {
        if request.top_level && self.zoomed.is_some() {
            anyhow::bail!("cannot split while zoomed");
        }
        let min_rows = min_leaf_rows(self.header_rows);
        let cell_dims = self.cell_dimensions();
        let slot = if request.top_level {
            self.size
        } else {
            self.slot_of_leaf(pane_index).ok_or_else(|| {
                anyhow::anyhow!("invalid pane_index {}; cannot split!", pane_index)
            })?
        };
        let split_info = split_slot(&slot, request, min_rows, &cell_dims);
        if !split_fits(&split_info, &self.size, self.header_rows) {
            anyhow::bail!("No space for split!");
        }
        Ok(())
    }

    /// Lays out the split that `split_and_insert` makes for a request that
    /// `splits_evenly`, on a copy of the tree with `stack` in the new leaf:
    /// the run of splits along the request's direction that the new split
    /// joins is evened out. Nothing in the tab changes and no pane is
    /// resized. Returns the laid out tree, the index of the new leaf and
    /// the sizes of the new split.
    fn plan_even_split(
        &mut self,
        pane_index: usize,
        request: SplitRequest,
        stack: PaneStack,
    ) -> anyhow::Result<(Tree, usize, SplitDirectionAndSize)> {
        let cell = self.cell_dimensions();
        let header_rows = self.header_rows;
        let size = self.size;
        let mut tree = self
            .pane
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("tab {} has no panes", self.id))?
            .clone();
        let new = Tree::Leaf(stack);
        // The new split starts with both sides the size of what it splits,
        // which leaves the existing side as it is; evening the run out below
        // sizes the split, stretching or shrinking the existing side once.
        let before_evening = |slot: TerminalSize| SplitDirectionAndSize {
            direction: request.direction,
            first: slot,
            second: slot,
        };

        let new_leaf = if request.top_level && !matches!(tree, Tree::Leaf(_)) {
            let leaves = tree.num_leaves();
            let (left, right) = if request.target_is_second {
                (tree, new)
            } else {
                (new, tree)
            };
            tree = Tree::Node {
                left: Box::new(left),
                right: Box::new(right),
                data: Some(before_evening(size)),
            };
            if request.target_is_second {
                leaves
            } else {
                0
            }
        } else {
            let slot = self.slot_of_leaf(pane_index).ok_or_else(|| {
                anyhow::anyhow!("invalid pane_index {}; cannot split!", pane_index)
            })?;
            let leaf = nth_leaf_mut(&mut tree, pane_index).ok_or_else(|| {
                anyhow::anyhow!("invalid pane_index {}; cannot split!", pane_index)
            })?;
            let existing = std::mem::replace(leaf, Tree::Empty);
            let (left, right) = if request.target_is_second {
                (existing, new)
            } else {
                (new, existing)
            };
            *leaf = Tree::Node {
                left: Box::new(left),
                right: Box::new(right),
                data: Some(before_evening(slot)),
            };
            if request.target_is_second {
                pane_index + 1
            } else {
                pane_index
            }
        };

        // The new split is the new leaf's parent; even out from there.
        // Whether there is room is a matter of the whole run, not of
        // halving the split pane: after a pane of the run was moved away to
        // go beside it, say, the split pane may be too small to halve while
        // the run still has room to share out.
        let mut above = path_to_leaf(&tree, new_leaf)
            .ok_or_else(|| anyhow::anyhow!("tab {} lost its new leaf", self.id))?;
        above.pop();
        if !even_out_run_at(
            &mut tree,
            &size,
            &above,
            request.direction,
            &cell,
            header_rows,
        ) {
            anyhow::bail!("No space for split!");
        }
        let split = *split_at(&tree, &above)
            .ok_or_else(|| anyhow::anyhow!("tab {} lost its new split", self.id))?;
        Ok((tree, new_leaf, split))
    }

    /// `split_and_insert` for a request that `splits_evenly`: as there,
    /// but the panes whose slot the evened out run changes are resized,
    /// each once, and the existing leaf only if it moved.
    fn split_and_insert_evenly(
        &mut self,
        pane_index: usize,
        request: SplitRequest,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<usize> {
        let top_level =
            request.top_level && !matches!(self.pane.as_ref(), Some(Tree::Leaf(_)) | None);
        let (tree, new_leaf, _) =
            self.plan_even_split(pane_index, request, PaneStack::new(pane))?;
        let before = match self.pane.as_ref() {
            Some(root) => slots_by_pane(root, &self.size),
            None => HashMap::new(),
        };
        resize_changed_leaves(&tree, &self.size, &before, self.header_rows)?;
        self.pane.replace(tree);

        // Focus as split_and_insert gives it.
        if top_level || request.target_is_second {
            self.active = new_leaf;
            self.recency.tag(new_leaf);
        }
        log::debug!("split info after even split: {:#?}", self.iter_splits());
        Ok(new_leaf)
    }

    fn equalize_panes(&mut self) -> bool {
        if self.zoomed.is_some() {
            return false;
        }
        let cell = self.cell_dimensions();
        let header_rows = self.header_rows;
        let size = self.size;
        let root = match self.pane.as_ref() {
            Some(root) => root,
            None => return false,
        };
        let mut tree = root.clone();
        if !even_out_all(&mut tree, &size, &cell, header_rows) {
            log::warn!("equalize_panes: tab {} is too small to even out", self.id);
            return false;
        }
        let before = slots_by_pane(root, &size);
        if let Err(err) = resize_changed_leaves(&tree, &size, &before, header_rows) {
            log::warn!("equalize_panes: tab {} left as it was: {:#}", self.id, err);
            return false;
        }
        self.pane.replace(tree);
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        true
    }

    fn take_tree(&mut self) -> Option<DetachedTree> {
        let tree = self.pane.take()?;
        let zoomed = self.zoomed.take();
        let size = if zoomed.is_some() {
            self.size_before_zoom
        } else {
            self.size
        };
        Some(DetachedTree {
            tree,
            size,
            active: self.active,
            zoomed,
        })
    }

    fn restore_tree(&mut self, tree: DetachedTree) {
        self.pane.replace(tree.tree);
        self.zoomed = tree.zoomed;
        self.active = tree.active;
    }

    fn graft(
        &mut self,
        target_pane_id: PaneId,
        request: SplitRequest,
        tree: DetachedTree,
    ) -> Result<(), (anyhow::Error, DetachedTree)> {
        let leaf = match self.leaf_of(target_pane_id) {
            Ok(leaf) => leaf,
            Err(err) => return Err((err, tree)),
        };
        if self.header_rows == 0 && tree.has_multi_member_stack() {
            return Err((
                anyhow::anyhow!(
                    "tab {} has no header rows, so it cannot hold the stacks being moved into it",
                    self.id
                ),
                tree,
            ));
        }
        // The split works on the layout without zoom; a refusal puts the
        // zoom back, so that it leaves the tab as it was.
        let was_zoomed = self.set_zoomed(false);
        let result = self.graft_unzoomed(leaf, request, tree);
        if result.is_err() && was_zoomed {
            self.set_zoomed(true);
        }
        result
    }

    fn graft_unzoomed(
        &mut self,
        leaf: usize,
        request: SplitRequest,
        tree: DetachedTree,
    ) -> Result<(), (anyhow::Error, DetachedTree)> {
        let header_rows = self.header_rows;
        let min_rows = min_leaf_rows(header_rows);
        let slot = match self.slot_of_leaf(leaf) {
            Some(slot) => slot,
            None => {
                return Err((
                    anyhow::anyhow!("tab {} has no leaf {}", self.id, leaf),
                    tree,
                ))
            }
        };
        let request = SplitRequest {
            top_level: false,
            ..request
        };
        let cell_dims = self.cell_dimensions();
        let split = split_slot(&slot, request, min_rows, &cell_dims);
        let (new_slot, kept_slot) = if request.target_is_second {
            (split.second, split.first)
        } else {
            (split.first, split.second)
        };
        let (min_x, min_y) = compute_min_size(&tree.tree, header_rows);
        if new_slot.cols < min_x
            || new_slot.rows < min_y
            || kept_slot.cols == 0
            || kept_slot.rows < min_rows
        {
            return Err((
                anyhow::anyhow!(
                    "No space for {} panes beside leaf {} of tab {}: {}x{} needed, {}x{} free",
                    tree.panes().len(),
                    leaf,
                    self.id,
                    min_x,
                    min_y,
                    new_slot.cols,
                    new_slot.rows
                ),
                tree,
            ));
        }
        // The new split takes the leaf's place, so the path to the leaf
        // leads to it.
        let even_path = match self.pane.as_ref() {
            Some(root) if self.splits_evenly(&request) => path_to_leaf(root, leaf),
            _ => None,
        };
        let cursor = match self
            .pane
            .take()
            .map(|root| root.cursor().go_to_nth_leaf(leaf))
        {
            Some(Ok(cursor)) => cursor,
            Some(Err(cursor)) => {
                self.pane.replace(cursor.tree());
                return Err((
                    anyhow::anyhow!("tab {} has no leaf {}", self.id, leaf),
                    tree,
                ));
            }
            None => return Err((anyhow::anyhow!("tab {} is empty", self.id), tree)),
        };

        // Nothing below can fail.
        let DetachedTree {
            tree: mut grafted,
            size: grafted_size,
            active: grafted_active,
            zoomed: grafted_zoomed,
        } = tree;
        adjust_x_size(
            &mut grafted,
            new_slot.cols as isize - grafted_size.cols as isize,
            &cell_dims,
            header_rows,
        );
        adjust_y_size(
            &mut grafted,
            new_slot.rows as isize - grafted_size.rows as isize,
            &cell_dims,
            header_rows,
        );
        let cursor = cursor.map_subtree(|existing| {
            let (left, right) = if request.target_is_second {
                (existing, grafted)
            } else {
                (grafted, existing)
            };
            Tree::Node {
                left: Box::new(left),
                right: Box::new(right),
                data: Some(split),
            }
        });
        self.pane.replace(cursor.tree());
        if let Some(path) = even_path {
            let size = self.size;
            even_out_run_at(
                self.pane.as_mut().unwrap(),
                &size,
                &path,
                request.direction,
                &cell_dims,
                header_rows,
            );
        }
        apply_sizes_from_splits(self.pane.as_ref().unwrap(), &self.size, header_rows);

        let first_grafted = if request.target_is_second {
            leaf + 1
        } else {
            leaf
        };
        let prior = self.get_active_pane();
        self.active = first_grafted + grafted_active;
        self.recency.tag(self.active);
        self.advise_focus_change(prior);
        if let Some(zoomed) = grafted_zoomed {
            // It was zoomed in the tab it came from, which is gone.
            zoomed.set_zoomed(false);
        }

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(())
    }

    fn add_panes_to_stack(
        &mut self,
        target_pane_id: PaneId,
        index: Option<usize>,
        panes: Vec<Arc<dyn Pane>>,
        show: PaneId,
    ) -> anyhow::Result<()> {
        let header_rows = self.require_header_rows()?;
        let leaf = self.leaf_of(target_pane_id)?;
        if !panes.iter().any(|pane| pane.pane_id() == show) {
            anyhow::bail!("pane {} is not among the panes being added", show);
        }
        for pane in &panes {
            if self.contains_pane(pane.pane_id()) {
                anyhow::bail!("pane {} is already in tab {}", pane.pane_id(), self.id);
            }
        }
        // The zoomed leaf's slot is the whole tab, whatever the splits say.
        let slot = if self.zoomed_leaf_contains(target_pane_id) {
            self.size
        } else {
            self.slot_of_leaf(leaf)
                .ok_or_else(|| anyhow::anyhow!("tab {} has no leaf {}", self.id, leaf))?
        };
        // Size them all before any of them joins, so that a refusal leaves
        // the tab as it was.
        let member = member_size(&slot, header_rows);
        for pane in &panes {
            pane.resize(member)?;
        }

        self.edit_stack(leaf, |stack| {
            let mut at = index.unwrap_or(stack.len()).min(stack.len());
            for pane in panes {
                stack.insert(at, pane);
                at += 1;
            }
        });
        // Activate before showing, as in move_pane_to_stack.
        let prior = self.get_active_pane();
        self.active = leaf;
        self.recency.tag(leaf);
        self.show_member(leaf, show);
        self.advise_focus_change(prior);

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(())
    }

    /// The slot of every leaf of the split layout, in leaf order.
    fn leaf_slots(&mut self) -> Vec<TerminalSize> {
        let root_size = self.size;
        let mut slots = vec![];
        let mut cursor = match self.pane.take() {
            Some(tree) => tree.cursor(),
            None => return slots,
        };
        loop {
            if cursor.is_leaf() {
                let (_, _, slot) = slot_geometry(&cursor, root_size);
                slots.push(slot);
            }
            match cursor.preorder_next() {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    break;
                }
            }
        }
        slots
    }

    fn set_header_rows(&mut self, rows: usize) -> bool {
        let rows = rows.min(MAX_HEADER_ROWS);
        if rows == self.header_rows {
            return false;
        }
        match self.pane.as_ref() {
            None => return false,
            // Without a strip, the hidden members of a stack could no longer
            // be reached.
            Some(root) if rows == 0 && leaves(root).iter().any(|stack| stack.len() > 1) => {
                return false
            }
            Some(_) => {}
        }
        let zoomed_leaf = self
            .zoomed
            .as_ref()
            .and_then(|zoomed| self.leaf_index_of(zoomed.pane_id()));
        // The zoomed leaf's slot is the whole tab, whatever the splits say.
        let slots: Vec<TerminalSize> = self
            .leaf_slots()
            .into_iter()
            .enumerate()
            .map(|(leaf, slot)| {
                if Some(leaf) == zoomed_leaf {
                    self.size
                } else {
                    slot
                }
            })
            .collect();
        if slots.iter().any(|slot| slot.rows < min_leaf_rows(rows)) {
            return false;
        }

        self.header_rows = rows;
        for (leaf, slot) in slots.iter().enumerate() {
            self.with_leaf_at(leaf, |stack| {
                stack.resize_all(member_size(slot, rows)).ok();
            });
        }
        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        true
    }

    fn break_up(&mut self, keep: PaneId) -> anyhow::Result<Vec<Arc<dyn Pane>>> {
        let all = self.iter_all_panes();
        let kept = all
            .iter()
            .find(|pane| pane.pane_id() == keep)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("pane {} is not in tab {}", keep, self.id))?;
        if all.len() < 2 {
            return Ok(all);
        }

        // While zoomed, self.size is already the size of the whole tab.
        // Resize first, so that a refusal leaves the tab as it was.
        kept.resize(member_size(&self.size, self.header_rows))?;

        if let Some(zoomed) = self.zoomed.take() {
            // As toggle_zoom does on unzooming; the splits it would restore
            // are about to go.
            zoomed.set_zoomed(false);
        }
        let prior = self.get_active_pane();
        self.pane
            .replace(Tree::Leaf(PaneStack::new(Arc::clone(&kept))));
        self.active = 0;
        self.recency = Recency::default();
        self.recency.tag(0);
        self.advise_focus_change(prior);

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(all)
    }

    fn spread_stack(&mut self, pane_id: PaneId) -> anyhow::Result<bool> {
        let header_rows = self.require_header_rows()?;
        let leaf = self.leaf_of(pane_id)?;
        let (n, visible) = self
            .with_leaf_at(leaf, |stack| (stack.len(), stack.visible_index()))
            .ok_or_else(|| anyhow::anyhow!("tab {} has no leaf {}", self.id, leaf))?;
        if n < 2 {
            return Ok(false);
        }

        // While zoomed the splits still describe the size the tab had when
        // it was zoomed, and only the zoomed leaf has been resized since.
        // Fit the splits to the tab's size without resizing any pane, so
        // that every pane is resized once, below, to its final size.
        let zoomed = self.zoomed.clone();
        let zoom_size = self.size;
        if zoomed.is_some() {
            self.size = self.size_before_zoom;
            self.fit_splits_to(zoom_size);
        }

        let slot = self
            .slot_of_leaf(leaf)
            .ok_or_else(|| anyhow::anyhow!("tab {} has no leaf {}", self.id, leaf))?;
        let widths = match spread_widths(slot.cols, n, SPREAD_MIN_COLS) {
            Some(widths) => widths,
            None => {
                log::info!(
                    "spread_stack: leaf {} of tab {} is {} columns, too narrow for {} \
                     panes of at least {} columns",
                    leaf,
                    self.id,
                    slot.cols,
                    n,
                    SPREAD_MIN_COLS
                );
                if zoomed.is_some() {
                    // Still zoomed: the splits now describe the current size.
                    self.size_before_zoom = self.size;
                    self.size = zoom_size;
                }
                return Ok(false);
            }
        };
        let cell_width = slot.pixel_width.checked_div(slot.cols).unwrap_or(0);
        let slot_of = |cols: usize| TerminalSize {
            cols,
            pixel_width: cols * cell_width,
            ..slot
        };

        let was_zoomed = zoomed.is_some();
        match zoomed {
            Some(zoomed) => {
                // As toggle_zoom does on unzooming.
                self.zoomed = None;
                zoomed.set_zoomed(false);
            }
            None => {
                // Size the members before the tree changes, so that a refusal
                // leaves the tab as it was, as in add_panes_to_stack.
                let members = self
                    .with_leaf_at(leaf, |stack| stack.panes().to_vec())
                    .unwrap_or_default();
                for (i, (pane, &width)) in members.iter().zip(&widths).enumerate() {
                    if let Err(err) = pane.resize(member_size(&slot_of(width), header_rows)) {
                        let old = member_size(&slot, header_rows);
                        for pane in &members[..i] {
                            pane.resize(old).ok();
                        }
                        return Err(err.context(format!(
                            "spread_stack: pane {} refuses its new size",
                            pane.pane_id()
                        )));
                    }
                }
            }
        }

        // Replace the leaf by a chain of horizontal splits, each holding one
        // member on its left and the rest of the row on its right.
        let mut cursor = self
            .pane
            .take()
            .ok_or_else(|| anyhow::anyhow!("tab {} has no panes", self.id))?
            .cursor();
        cursor = match cursor.go_to_nth_leaf(leaf) {
            Ok(c) => c,
            Err(c) => {
                self.pane.replace(c.tree());
                anyhow::bail!("tab {} has no leaf {}", self.id, leaf);
            }
        };
        let members = cursor
            .leaf_mut()
            .map(|stack| stack.panes().to_vec())
            .unwrap_or_default();
        if let Some(stack) = cursor.leaf_mut() {
            *stack = PaneStack::new(Arc::clone(&members[0]));
        }
        let mut row = slot.cols;
        for i in 1..n {
            let pane = &members[i];
            let first = widths[i - 1];
            let second = row - first - 1;
            let node = SplitDirectionAndSize {
                direction: SplitDirection::Horizontal,
                first: slot_of(first),
                second: slot_of(second),
            };
            // The cursor is on a leaf, so neither of these can fail.
            cursor = match cursor.split_leaf_and_insert_right(PaneStack::new(Arc::clone(pane))) {
                Ok(c) | Err(c) => c,
            };
            cursor = match cursor.assign_node(Some(node)) {
                Ok(c) | Err(c) => c,
            };
            cursor = match cursor.go_right() {
                Ok(c) | Err(c) => c,
            };
            row = second;
        }
        debug_assert_eq!(row, widths[n - 1]);
        self.pane.replace(cursor.tree());

        // The leaf became n leaves: the leaves after it move along, and the
        // one that showed the visible member keeps the focus if it had it.
        let renumber = |idx: usize| {
            if idx > leaf {
                idx + n - 1
            } else if idx == leaf {
                leaf + visible
            } else {
                idx
            }
        };
        self.active = renumber(self.active);
        self.recency.renumber(renumber);

        if was_zoomed {
            // Unzoomed above: every leaf gets its slot, each pane once.
            apply_sizes_from_splits(self.pane.as_ref().unwrap(), &self.size, header_rows);
        }

        Mux::try_get().map(|mux| mux.notify(MuxNotification::TabResized(self.id)));
        Ok(true)
    }

    fn split_and_insert(
        &mut self,
        pane_index: usize,
        request: SplitRequest,
        pane: Arc<dyn Pane>,
    ) -> anyhow::Result<usize> {
        if self.zoomed.is_some() {
            anyhow::bail!("cannot split while zoomed");
        }

        if self.splits_evenly(&request) {
            return self.split_and_insert_evenly(pane_index, request, pane);
        }

        {
            let split_info = self
                .compute_split_size(pane_index, request)
                .ok_or_else(|| {
                    anyhow::anyhow!("invalid pane_index {}; cannot split!", pane_index)
                })?;

            let tab_size = self.size;
            let header_rows = self.header_rows;
            if !split_fits(&split_info, &tab_size, header_rows) {
                log::error!(
                    "No space for split!!! {:#?} height={} width={} top_of_second={} left_of_second={} tab_size={:?}",
                    split_info,
                    split_info.height(),
                    split_info.width(),
                    split_info.top_of_second(),
                    split_info.left_of_second(),
                    tab_size
                );
                anyhow::bail!("No space for split!");
            }

            let needs_resize = if request.top_level {
                self.pane.as_ref().unwrap().num_leaves() > 1
            } else {
                false
            };

            if needs_resize {
                // Pre-emptively resize the tab contents down to
                // match the target size; it's easier to reuse
                // existing resize logic that way
                if request.target_is_second {
                    self.resize(split_info.first.clone());
                } else {
                    self.resize(split_info.second.clone());
                }
            }

            let mut cursor = self.pane.take().unwrap().cursor();

            if request.top_level && !cursor.is_leaf() {
                let result = if request.target_is_second {
                    cursor.split_node_and_insert_right(PaneStack::new(Arc::clone(&pane)))
                } else {
                    cursor.split_node_and_insert_left(PaneStack::new(Arc::clone(&pane)))
                };
                cursor = match result {
                    Ok(c) => {
                        cursor = match c.assign_node(Some(split_info)) {
                            Err(c) | Ok(c) => c,
                        };

                        // The caller sized the new pane for its whole slot.
                        // Header-less tabs skip this to keep the resize count
                        // unchanged.
                        if header_rows > 0 {
                            let slot = if request.target_is_second {
                                &split_info.second
                            } else {
                                &split_info.first
                            };
                            pane.resize(member_size(slot, header_rows)).ok();
                        }

                        self.pane.replace(cursor.tree());

                        let pane_index = if request.target_is_second {
                            self.pane.as_ref().unwrap().num_leaves().saturating_sub(1)
                        } else {
                            0
                        };

                        self.active = pane_index;
                        self.recency.tag(pane_index);
                        return Ok(pane_index);
                    }
                    Err(cursor) => cursor,
                };
            }

            match cursor.go_to_nth_leaf(pane_index) {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    anyhow::bail!("invalid pane_index {}; cannot split!", pane_index);
                }
            };

            let new_stack = PaneStack::new(pane);
            let first_member = member_size(&split_info.first, header_rows);
            let second_member = member_size(&split_info.second, header_rows);
            {
                // The whole existing stack moves into its new slot.
                let existing_stack = cursor.leaf_mut().unwrap();
                let (stack1, stack2) = if request.target_is_second {
                    (&*existing_stack, &new_stack)
                } else {
                    (&new_stack, &*existing_stack)
                };
                let resized = stack1
                    .resize_all(first_member)
                    .and_then(|()| stack2.resize_all(second_member));
                if let Err(err) = resized {
                    // The tree was taken out of self.pane above; put it back
                    // unsplit before failing, or the next take().unwrap()
                    // on this tab panics (in the mux server, that takes down
                    // every session).
                    self.pane.replace(cursor.tree());
                    return Err(err);
                }
            }

            let result = if request.target_is_second {
                cursor.split_leaf_and_insert_right(new_stack)
            } else {
                cursor.split_leaf_and_insert_left(new_stack)
            };
            match result {
                Ok(c) => cursor = c,
                Err(c) => {
                    self.pane.replace(c.tree());
                    anyhow::bail!("invalid pane_index {}; cannot split!", pane_index);
                }
            };

            // cursor now points to the newly created split node;
            // we need to populate its split information
            match cursor.assign_node(Some(split_info)) {
                Err(c) | Ok(c) => self.pane.replace(c.tree()),
            };

            if request.target_is_second {
                self.active = pane_index + 1;
                self.recency.tag(pane_index + 1);
            }
        }

        log::debug!("split info after split: {:#?}", self.iter_splits());
        log::debug!("pane info after split: {:#?}", self.iter_panes());

        Ok(if request.target_is_second {
            pane_index + 1
        } else {
            pane_index
        })
    }

    fn get_zoomed_pane(&self) -> Option<Arc<dyn Pane>> {
        self.zoomed.clone()
    }
}

/// This type is used directly by the codec, take care to bump
/// the codec version if you change this
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub enum PaneNode {
    Empty,
    Split {
        left: Box<PaneNode>,
        right: Box<PaneNode>,
        node: SplitDirectionAndSize,
    },
    Leaf(PaneStackEntry),
}

/// One leaf of the wire layout: every member of a stack, in stack order.
///
/// This type is used directly by the codec, take care to bump
/// the codec version if you change this
#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct PaneStackEntry {
    pub panes: Vec<PaneEntry>,
    /// Index into `panes`; untrusted, so readers must clamp it
    pub visible: usize,
    pub header_rows: usize,
}

impl PaneNode {
    pub fn into_tree(self) -> bintree::Tree<PaneStackEntry, SplitDirectionAndSize> {
        match self {
            PaneNode::Empty => bintree::Tree::Empty,
            PaneNode::Split { left, right, node } => bintree::Tree::Node {
                left: Box::new((*left).into_tree()),
                right: Box::new((*right).into_tree()),
                data: Some(node),
            },
            PaneNode::Leaf(e) => bintree::Tree::Leaf(e),
        }
    }

    /// All entries in preorder leaf order, then stack order. For callers
    /// that only look panes up by id and don't care about the layout.
    pub fn into_pane_entries(self) -> Vec<PaneEntry> {
        fn walk(node: PaneNode, out: &mut Vec<PaneEntry>) {
            match node {
                PaneNode::Empty => {}
                PaneNode::Split { left, right, .. } => {
                    walk(*left, out);
                    walk(*right, out);
                }
                PaneNode::Leaf(stack) => out.extend(stack.panes),
            }
        }
        let mut out = vec![];
        walk(self, &mut out);
        out
    }

    pub fn root_size(&self) -> Option<TerminalSize> {
        match self {
            PaneNode::Empty => None,
            PaneNode::Split { node, .. } => Some(node.size()),
            PaneNode::Leaf(stack) => {
                // A bad `visible` falls back to the first member, as
                // `PaneStack::from_parts` does when the tree is built.
                let entry = stack.panes.get(stack.visible).or(stack.panes.first())?;
                // Clamped so that wire data cannot overflow the arithmetic.
                Some(slot_size(
                    &entry.size,
                    stack.header_rows.min(MAX_HEADER_ROWS),
                ))
            }
        }
    }

    pub fn window_and_tab_ids(&self) -> Option<(WindowId, TabId)> {
        match self {
            PaneNode::Empty => None,
            PaneNode::Split { left, right, .. } => match left.window_and_tab_ids() {
                Some(res) => Some(res),
                None => right.window_and_tab_ids(),
            },
            PaneNode::Leaf(stack) => stack
                .panes
                .first()
                .map(|entry| (entry.window_id, entry.tab_id)),
        }
    }

    /// The `header_rows` of the first leaf; all leaves of a tab agree.
    pub fn header_rows(&self) -> Option<usize> {
        match self {
            PaneNode::Empty => None,
            PaneNode::Split { left, right, .. } => left.header_rows().or(right.header_rows()),
            PaneNode::Leaf(stack) => Some(stack.header_rows),
        }
    }
}

/// This type is used directly by the codec, take care to bump
/// the codec version if you change this
#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct PaneEntry {
    pub window_id: WindowId,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub title: String,
    pub size: TerminalSize,
    pub working_dir: Option<SerdeUrl>,
    pub is_active_pane: bool,
    pub is_zoomed_pane: bool,
    pub workspace: String,
    pub cursor_pos: StableCursorPosition,
    pub physical_top: StableRowIndex,
    pub top_row: usize,
    pub left_col: usize,
    pub tty_name: Option<String>,
}

#[derive(Deserialize, Clone, Serialize, PartialEq, Debug)]
#[serde(try_from = "String", into = "String")]
pub struct SerdeUrl {
    pub url: Url,
}

impl std::convert::TryFrom<String> for SerdeUrl {
    type Error = url::ParseError;
    fn try_from(s: String) -> Result<SerdeUrl, url::ParseError> {
        let url = Url::parse(&s)?;
        Ok(SerdeUrl { url })
    }
}

impl From<Url> for SerdeUrl {
    fn from(url: Url) -> SerdeUrl {
        SerdeUrl { url }
    }
}

impl Into<Url> for SerdeUrl {
    fn into(self) -> Url {
        self.url
    }
}

impl Into<String> for SerdeUrl {
    fn into(self) -> String {
        self.url.as_str().into()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_pane::*;
    #[test]
    fn tab_splitting() {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 800,
            pixel_height: 600,
            dpi: 96,
        };

        let tab = Tab::new(&size);
        tab.assign_pane(&FakePane::new(1, size));

        let panes = tab.iter_panes();
        assert_eq!(1, panes.len());
        assert_eq!(0, panes[0].index);
        assert_eq!(true, panes[0].is_active);
        assert_eq!(0, panes[0].left);
        assert_eq!(0, panes[0].top);
        assert_eq!(80, panes[0].width);
        assert_eq!(24, panes[0].height);

        assert!(tab
            .compute_split_size(
                1,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    ..Default::default()
                }
            )
            .is_none());

        let horz_size = tab
            .compute_split_size(
                0,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            horz_size,
            SplitDirectionAndSize {
                direction: SplitDirection::Horizontal,
                second: TerminalSize {
                    rows: 24,
                    cols: 40,
                    pixel_width: 400,
                    pixel_height: 600,
                    dpi: 96,
                },
                first: TerminalSize {
                    rows: 24,
                    cols: 39,
                    pixel_width: 390,
                    pixel_height: 600,
                    dpi: 96,
                },
            }
        );

        let vert_size = tab
            .compute_split_size(
                0,
                SplitRequest {
                    direction: SplitDirection::Vertical,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            vert_size,
            SplitDirectionAndSize {
                direction: SplitDirection::Vertical,
                second: TerminalSize {
                    rows: 12,
                    cols: 80,
                    pixel_width: 800,
                    pixel_height: 300,
                    dpi: 96,
                },
                first: TerminalSize {
                    rows: 11,
                    cols: 80,
                    pixel_width: 800,
                    pixel_height: 275,
                    dpi: 96,
                }
            }
        );

        let new_index = tab
            .split_and_insert(
                0,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    ..Default::default()
                },
                FakePane::new(2, horz_size.second),
            )
            .unwrap();
        assert_eq!(new_index, 1);

        let panes = tab.iter_panes();
        assert_eq!(2, panes.len());

        assert_eq!(0, panes[0].index);
        assert_eq!(false, panes[0].is_active);
        assert_eq!(0, panes[0].left);
        assert_eq!(0, panes[0].top);
        assert_eq!(39, panes[0].width);
        assert_eq!(24, panes[0].height);
        assert_eq!(390, panes[0].pixel_width);
        assert_eq!(600, panes[0].pixel_height);
        assert_eq!(1, panes[0].pane.pane_id());

        assert_eq!(1, panes[1].index);
        assert_eq!(true, panes[1].is_active);
        assert_eq!(40, panes[1].left);
        assert_eq!(0, panes[1].top);
        assert_eq!(40, panes[1].width);
        assert_eq!(24, panes[1].height);
        assert_eq!(400, panes[1].pixel_width);
        assert_eq!(600, panes[1].pixel_height);
        assert_eq!(2, panes[1].pane.pane_id());

        let vert_size = tab
            .compute_split_size(
                0,
                SplitRequest {
                    direction: SplitDirection::Vertical,
                    ..Default::default()
                },
            )
            .unwrap();
        let new_index = tab
            .split_and_insert(
                0,
                SplitRequest {
                    direction: SplitDirection::Vertical,
                    top_level: false,
                    target_is_second: true,
                    size: Default::default(),
                },
                FakePane::new(3, vert_size.second),
            )
            .unwrap();
        assert_eq!(new_index, 1);

        let panes = tab.iter_panes();
        assert_eq!(3, panes.len());

        assert_eq!(0, panes[0].index);
        assert_eq!(false, panes[0].is_active);
        assert_eq!(0, panes[0].left);
        assert_eq!(0, panes[0].top);
        assert_eq!(39, panes[0].width);
        assert_eq!(11, panes[0].height);
        assert_eq!(390, panes[0].pixel_width);
        assert_eq!(275, panes[0].pixel_height);
        assert_eq!(1, panes[0].pane.pane_id());

        assert_eq!(1, panes[1].index);
        assert_eq!(true, panes[1].is_active);
        assert_eq!(0, panes[1].left);
        assert_eq!(12, panes[1].top);
        assert_eq!(39, panes[1].width);
        assert_eq!(12, panes[1].height);
        assert_eq!(390, panes[1].pixel_width);
        assert_eq!(300, panes[1].pixel_height);
        assert_eq!(3, panes[1].pane.pane_id());

        assert_eq!(2, panes[2].index);
        assert_eq!(false, panes[2].is_active);
        assert_eq!(40, panes[2].left);
        assert_eq!(0, panes[2].top);
        assert_eq!(40, panes[2].width);
        assert_eq!(24, panes[2].height);
        assert_eq!(400, panes[2].pixel_width);
        assert_eq!(600, panes[2].pixel_height);
        assert_eq!(2, panes[2].pane.pane_id());

        tab.resize_split_by(1, 1);
        let panes = tab.iter_panes();
        assert_eq!(39, panes[0].width);
        assert_eq!(12, panes[0].height);
        assert_eq!(390, panes[0].pixel_width);
        assert_eq!(300, panes[0].pixel_height);

        assert_eq!(39, panes[1].width);
        assert_eq!(11, panes[1].height);
        assert_eq!(390, panes[1].pixel_width);
        assert_eq!(275, panes[1].pixel_height);

        assert_eq!(40, panes[2].width);
        assert_eq!(24, panes[2].height);
        assert_eq!(400, panes[2].pixel_width);
        assert_eq!(600, panes[2].pixel_height);
    }

    /// An 80x24 tab with `h` header rows, split once vertically at the
    /// default 50%: pane 1 on top, pane 2 (active) below. With `h = 1` the
    /// slots are 11 and 12 rows.
    fn vertical_pair(h: usize) -> Tab {
        let tab = Tab::with_header_rows(&size(24, 80), h);
        tab.assign_pane(&FakePane::new(1, size(24, 80)));
        let vert = SplitRequest {
            direction: SplitDirection::Vertical,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, vert).unwrap();
        assert_eq!(
            tab.split_and_insert(0, vert, FakePane::new(2, split.second))
                .unwrap(),
            1
        );
        tab
    }

    #[test]
    fn header_row_geometry() {
        let tab = Tab::with_header_rows(&size(24, 80), 1);
        let p1 = FakePane::new(1, size(24, 80));
        tab.assign_pane(&p1);
        assert_eq!(current_size(&p1), size(23, 80));
        let panes = tab.iter_panes();
        assert_eq!(
            (panes[0].top, panes[0].height, panes[0].pixel_height),
            (1, 23, 575)
        );

        let vert = SplitRequest {
            direction: SplitDirection::Vertical,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, vert).unwrap();
        assert_eq!((split.first.rows, split.second.rows), (11, 12)); // slots
        assert_eq!(
            tab.split_and_insert(0, vert, FakePane::new(2, split.second))
                .unwrap(),
            1
        );

        let panes = tab.iter_panes();
        assert_eq!(
            (panes[0].top, panes[0].height, panes[0].pixel_height),
            (1, 10, 250)
        );
        assert_eq!(
            (panes[1].top, panes[1].height, panes[1].pixel_height),
            (13, 11, 275)
        );
        assert_eq!(tab.get_pane_direction(PaneDirection::Up, false), Some(0));
        tab.set_active_idx(0);
        assert_eq!(tab.get_pane_direction(PaneDirection::Down, false), Some(1));
    }

    #[test]
    fn header_row_min_size() {
        let tab = vertical_pair(1); // helper: h=1, 80x24, one vertical split (slots 11/12)
        tab.resize(size(3, 80));
        assert_eq!(tab.get_size().rows, 5); // 2 + 1 + 2
        assert!(tab.iter_panes().iter().all(|p| p.height >= 1));
    }

    #[test]
    fn header_row_min_size_nested() {
        // slots 11 / (5 / 6): the lower subtree reaches its minimum first.
        let tab = vertical_pair(1);
        let vert = SplitRequest {
            direction: SplitDirection::Vertical,
            ..Default::default()
        };
        let split = tab.compute_split_size(1, vert).unwrap();
        tab.split_and_insert(1, vert, FakePane::new(3, split.second))
            .unwrap();
        tab.resize(size(3, 80));
        assert_eq!(tab.get_size().rows, 8); // 2 + 1 + 2 + 1 + 2
        assert!(tab.iter_panes().iter().all(|p| p.height == 1));
    }

    #[test]
    fn header_row_split_needs_two_rows() {
        let vert = SplitRequest {
            direction: SplitDirection::Vertical,
            ..Default::default()
        };
        for (h, ok) in [(0, true), (1, false)] {
            let tab = Tab::with_header_rows(&size(4, 80), h);
            tab.assign_pane(&FakePane::new(1, size(4, 80)));
            let split = tab.compute_split_size(0, vert).unwrap();
            assert_eq!(
                tab.split_and_insert(0, vert, FakePane::new(2, split.second))
                    .is_ok(),
                ok
            );
        }
    }

    #[test]
    fn header_row_split_drag_keeps_two_rows() {
        let tab = vertical_pair(1);
        tab.resize_split_by(0, -100);
        let p = tab.iter_panes();
        assert_eq!((p[0].height, p[1].height), (1, 20));
        tab.resize_split_by(0, 100);
        let p = tab.iter_panes();
        assert_eq!((p[0].height, p[1].height), (20, 1));
    }

    #[test]
    fn header_row_rebuild_is_fixed_point() {
        let tab = vertical_pair(1);
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(3, split.second))
            .unwrap();
        let geometry = |t: &Tab| -> Vec<_> {
            t.iter_panes()
                .iter()
                .map(|p| (p.index, p.left, p.top, p.width, p.height))
                .collect()
        };
        let (before, splits, sz) = (geometry(&tab), tab.iter_splits(), tab.get_size());
        tab.rebuild_splits_sizes_from_contained_panes();
        assert_eq!(
            (geometry(&tab), tab.iter_splits(), tab.get_size()),
            (before, splits, sz)
        );
    }

    #[test]
    fn failed_split_resize_keeps_the_tab_usable() {
        // The refusing new pane is resized second when it goes right and
        // first when it goes left, so both early returns are covered.
        for target_is_second in [true, false] {
            let tab = Tab::new(&size(24, 80));
            tab.assign_pane(&FakePane::new(1, size(24, 80)));
            let vert = SplitRequest {
                direction: SplitDirection::Vertical,
                target_is_second,
                ..Default::default()
            };
            let split = tab.compute_split_size(0, vert).unwrap();
            let refusing = FakePane::with_failing_resize(2, split.second);
            assert!(tab.split_and_insert(0, vert, refusing).is_err());

            let panes = tab.iter_panes();
            assert_eq!(panes.len(), 1);
            assert_eq!(panes[0].pane.pane_id(), 1);
        }
    }

    /// An 80x24 tab with one header row whose single leaf stacks panes
    /// 1, 2 and 3, with pane 3 visible.
    fn stacked_tab() -> (Tab, [Arc<dyn Pane>; 3]) {
        let tab = Tab::with_header_rows(&size(24, 80), 1);
        let p1 = FakePane::new(1, size(24, 80));
        let p2 = FakePane::new(2, size(24, 80));
        let p3 = FakePane::new(3, size(24, 80));
        tab.assign_pane(&p1);
        tab.add_pane_to_stack(1, None, Arc::clone(&p2)).unwrap();
        tab.add_pane_to_stack(2, None, Arc::clone(&p3)).unwrap();
        (tab, [p1, p2, p3])
    }

    #[test]
    fn neighbor_stack_target_points_after_the_visible_member() {
        let (tab, [_, p2, _]) = stacked_tab(); // leaf 0: [1, 2, 3], pane 3 visible
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p4 = FakePane::new(4, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p4)).unwrap();
        // Show pane 2 in leaf 0, which is not its last member, so that
        // "after the visible member" and "at the end" differ.
        tab.set_active_pane(&p2);
        tab.set_active_pane(&p4); // leaf 1 active again
        assert_eq!(tab.neighbor_stack_target(PaneDirection::Left), Some((2, 2)));
        assert_eq!(tab.neighbor_stack_target(PaneDirection::Right), None);
        assert_eq!(tab.neighbor_stack_target(PaneDirection::Next), None);
        assert_eq!(tab.neighbor_stack_target(PaneDirection::Prev), None);
        tab.set_zoomed(true);
        assert_eq!(tab.neighbor_stack_target(PaneDirection::Left), None);
    }

    fn entry(
        pane_id: PaneId,
        top_row: usize,
        left_col: usize,
        rows: usize,
        cols: usize,
    ) -> PaneEntry {
        PaneEntry {
            window_id: 0,
            tab_id: 0,
            pane_id,
            title: String::new(),
            size: size(rows, cols),
            working_dir: None,
            is_active_pane: false,
            is_zoomed_pane: false,
            workspace: "default".to_string(),
            cursor_pos: Default::default(),
            physical_top: 0,
            top_row,
            left_col,
            tty_name: None,
        }
    }

    #[test]
    fn pane_tree_round_trip_keeps_stacks() {
        let (tab, _) = stacked_tab(); // leaf 0: [1, 2, 3], pane 3 visible
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(4, split.second))
            .unwrap(); // leaf 1 active
        let node = {
            let mut inner = tab.inner.lock();
            let active = inner.get_active_pane();
            pane_tree(
                inner.pane.as_ref().unwrap(),
                tab.tab_id(),
                7,
                active.as_ref(),
                None,
                "default",
                0,
                0,
                1,
            )
        };
        assert_eq!(node.header_rows(), Some(1));
        assert_eq!(node.root_size(), Some(size(24, 80)));

        let mirror = Tab::new(&size(24, 80));
        mirror.sync_with_pane_tree(size(24, 80), node, |e| {
            FakePane::new(e.pane_id + 100, e.size)
        });
        assert_eq!(mirror.header_rows(), 1);
        let s = mirror.iter_stacks();
        assert_eq!(
            (ids(&s[0].panes), s[0].visible, ids(&s[1].panes)),
            (vec![101, 102, 103], 2, vec![104])
        );
        assert_eq!(mirror.get_active_pane().unwrap().pane_id(), 104);
        let geo = |t: &Tab| -> Vec<_> {
            t.iter_panes()
                .iter()
                .map(|p| (p.left, p.top, p.width, p.height))
                .collect()
        };
        assert_eq!(geo(&mirror), geo(&tab));
    }

    #[test]
    fn pane_node_entries_and_sizes() {
        let node = PaneNode::Leaf(PaneStackEntry {
            panes: vec![entry(1, 1, 0, 23, 80), entry(2, 1, 0, 23, 80)],
            visible: 1,
            header_rows: 1,
        });
        assert_eq!(
            node.root_size().map(|s| (s.rows, s.pixel_height)),
            Some((24, 600))
        );
        assert_eq!(
            node.into_pane_entries()
                .iter()
                .map(|e| e.pane_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn pane_node_tolerates_bad_stack_entry() {
        let bad = PaneNode::Leaf(PaneStackEntry {
            panes: vec![entry(1, 1, 0, 23, 80), entry(2, 1, 0, 23, 80)],
            visible: 5,
            header_rows: 7,
        });
        let tab = Tab::new(&size(24, 80));
        tab.sync_with_pane_tree(size(24, 80), bad, |e| FakePane::new(e.pane_id, e.size));
        assert_eq!((tab.header_rows(), tab.iter_stacks()[0].visible), (1, 0));

        let empty = PaneNode::Leaf(PaneStackEntry {
            panes: vec![],
            visible: 0,
            header_rows: 1,
        });
        let tab = Tab::new(&size(24, 80));
        tab.sync_with_pane_tree(size(24, 80), empty, |e| FakePane::new(e.pane_id, e.size));
        assert!(tab.iter_all_panes().is_empty());
    }

    #[test]
    fn empty_stack_under_split_collapses_the_split() {
        // Malformed wire data: an empty stack on one side of a split must not
        // leave an Empty under a Node, which would hide the siblings to its
        // right from the preorder walk behind `iter_panes`.
        let node = PaneNode::Split {
            left: Box::new(PaneNode::Leaf(PaneStackEntry {
                panes: vec![],
                visible: 0,
                header_rows: 1,
            })),
            right: Box::new(PaneNode::Leaf(PaneStackEntry {
                panes: vec![entry(2, 1, 40, 23, 40)],
                visible: 0,
                header_rows: 1,
            })),
            node: SplitDirectionAndSize {
                direction: SplitDirection::Horizontal,
                first: size(24, 39),
                second: size(24, 40),
            },
        };
        let tab = Tab::new(&size(24, 80));
        tab.sync_with_pane_tree(size(24, 80), node, |e| FakePane::new(e.pane_id, e.size));
        assert_eq!(
            tab.iter_panes()
                .iter()
                .map(|p| p.pane.pane_id())
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(ids(&tab.iter_all_panes()), vec![2]);
    }

    #[test]
    fn stack_add_shows_new_pane() {
        let (tab, [p1, p2, p3]) = stacked_tab();
        let panes = tab.iter_panes();
        assert_eq!((panes.len(), panes[0].pane.pane_id()), (1, 3));
        assert_eq!(ids(&tab.iter_all_panes()), vec![1, 2, 3]);
        assert_eq!(
            (tab.leaf_index_of(1), tab.count_panes()),
            (Some(0), Some(3))
        );
        assert!(
            tab.contains_pane(1) && !tab.contains_visible_pane(1) && tab.contains_visible_pane(3)
        );
        assert_eq!(current_size(&p2), size(23, 80));
        // Newly hidden members are told directly; the new visible one gets focus
        // from the GUI's per-frame focus recording, not from the mux.
        assert_eq!(
            (last_focus(&p1), last_focus(&p2), last_focus(&p3)),
            (Some(false), Some(false), None)
        );
        assert!(tab.add_pane_to_stack(1, None, Arc::clone(&p2)).is_err()); // already in this tab
        assert_eq!(tab.iter_all_panes().len(), 3);
    }

    #[test]
    fn stack_add_requires_header_row() {
        let tab = Tab::new(&size(24, 80));
        tab.assign_pane(&FakePane::new(1, size(24, 80)));
        assert!(tab
            .add_pane_to_stack(1, None, FakePane::new(2, size(24, 80)))
            .is_err());
        assert_eq!(tab.iter_all_panes().len(), 1);
    }

    #[test]
    fn stack_activate_hidden_pane() {
        let (tab, [p1, _p2, p3]) = stacked_tab();
        tab.set_active_pane(&p1);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 1);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 1);
        assert_eq!(
            (last_focus(&p3), last_focus(&p1)),
            (Some(false), Some(true))
        );
        assert_eq!(current_size(&p1), size(23, 80)); // switching does not resize
    }

    #[test]
    fn stack_close_visible_takes_right_neighbor() {
        let (tab, [_p1, p2, p3]) = stacked_tab();
        tab.set_active_pane(&p2);
        assert_eq!(tab.remove_pane(2).unwrap().pane_id(), 2);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 3);
        // Removal never hands out focus: a background tab must not steal the window.
        assert_eq!(last_focus(&p3), Some(false));
        tab.remove_pane(3);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 1);
        assert_eq!(ids(&tab.iter_all_panes()), vec![1]);
    }

    #[test]
    fn pane_added_to_inactive_leaf_is_unfocused() {
        let (tab, _) = stacked_tab();
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(4, split.second))
            .unwrap(); // leaf 1 active
        let p5 = FakePane::new(5, size(23, 39));
        tab.add_pane_to_stack(1, None, Arc::clone(&p5)).unwrap(); // into inactive leaf 0
        assert_eq!(last_focus(&p5), Some(false));
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 4);
    }

    #[test]
    fn stack_split_targets_hidden_member() {
        let (tab, _) = stacked_tab();
        let leaf = tab.leaf_index_of(1).unwrap(); // pane 1 is hidden
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(leaf, horz).unwrap();
        tab.split_and_insert(leaf, horz, FakePane::new(4, split.second))
            .unwrap();
        let stacks = tab.iter_stacks();
        assert_eq!(
            (ids(&stacks[0].panes), ids(&stacks[1].panes)),
            (vec![1, 2, 3], vec![4])
        );
    }

    #[test]
    fn stack_move_into_neighbor_collapses_leaf() {
        let tab = Tab::with_header_rows(&size(24, 80), 1);
        tab.assign_pane(&FakePane::new(1, size(24, 80)));
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p2 = FakePane::new(2, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p2)).unwrap();
        tab.move_pane_to_stack(2, 1, 1).unwrap();
        let stacks = tab.iter_stacks();
        assert_eq!(
            (stacks.len(), ids(&stacks[0].panes), stacks[0].visible),
            (1, vec![1, 2], 1)
        );
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 2);
        assert_eq!(current_size(&p2), size(23, 80));
    }

    #[test]
    fn moving_the_focused_pane_keeps_its_focus() {
        let tab = Tab::with_header_rows(&size(24, 80), 1);
        let p1 = FakePane::new(1, size(24, 80));
        tab.assign_pane(&p1);
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p2 = FakePane::new(2, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p2)).unwrap();
        let p3 = FakePane::new(3, size(24, 80));
        tab.add_pane_to_stack(2, None, Arc::clone(&p3)).unwrap();
        tab.set_active_pane(&p1);
        tab.set_active_pane(&p3); // p3 focused, in leaf 1 with hidden p2
        tab.move_pane_to_stack(3, 1, 0).unwrap();
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 3);
        // The focused pane changed leaves, not focus: nobody may tell it
        // otherwise, as advise_focus_change sees nothing to correct.
        assert_eq!(
            (last_focus(&p3), last_focus(&p1)),
            (Some(true), Some(false))
        );
    }

    #[test]
    fn stack_move_from_earlier_leaf_into_later_leaf() {
        // Source leaf before the target leaf: removing the pane collapses
        // leaf 0, so the target moves from leaf index 1 to 0 and has to be
        // looked up again.
        let tab = Tab::with_header_rows(&size(24, 80), 1);
        let p1 = FakePane::new(1, size(24, 80));
        tab.assign_pane(&p1);
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(2, split.second))
            .unwrap();
        assert_eq!(tab.iter_stacks().len(), 2);

        tab.move_pane_to_stack(1, 2, 1).unwrap();

        let stacks = tab.iter_stacks();
        assert_eq!(
            (stacks.len(), ids(&stacks[0].panes), stacks[0].visible),
            (1, vec![2, 1], 1)
        );
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 1);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 1);
        assert_eq!(
            current_size(&p1),
            member_size(&size(24, 80), 1),
            "moved pane is sized for the whole tab"
        );
    }

    #[test]
    fn stack_move_reorders_within_stack() {
        let (tab, _) = stacked_tab();
        tab.move_pane_to_stack(1, 3, 2).unwrap();
        assert_eq!(ids(&tab.iter_stacks()[0].panes), vec![2, 3, 1]);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 1);
        tab.move_pane_to_stack(1, 1, 99).unwrap(); // clamps to the end
        assert_eq!(ids(&tab.iter_stacks()[0].panes), vec![2, 3, 1]);
        tab.move_pane_to_stack(1, 1, 0).unwrap();
        assert_eq!(ids(&tab.iter_stacks()[0].panes), vec![1, 2, 3]);
    }

    #[test]
    fn stack_move_rejects_bad_ids() {
        let (tab, _) = stacked_tab();
        assert!(tab.move_pane_to_stack(99, 1, 0).is_err());
        assert!(tab.move_pane_to_stack(1, 99, 0).is_err());
        let flat = Tab::new(&size(24, 80));
        flat.assign_pane(&FakePane::new(7, size(24, 80)));
        assert!(flat.move_pane_to_stack(7, 7, 0).is_err());
    }

    #[test]
    fn stack_activate_relative_wraps() {
        let (tab, _) = stacked_tab(); // visible: 3
        tab.activate_stack_relative(1);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 1);
        tab.activate_stack_relative(-1);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 3);
    }

    #[test]
    fn stack_positions_are_slots() {
        let (tab, _) = stacked_tab();
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(4, split.second))
            .unwrap();
        let s = tab.iter_stacks();
        assert_eq!(
            (s[0].left, s[0].top, s[0].width, s[0].height, s[0].is_active),
            (0, 0, 39, 24, false)
        );
        assert_eq!(
            (s[1].left, s[1].top, s[1].width, s[1].height, s[1].is_active),
            (40, 0, 40, 24, true)
        );
    }

    #[test]
    fn swap_moves_whole_stack() {
        let (tab, _) = stacked_tab();
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(4, split.second))
            .unwrap();
        tab.swap_active_with_index(0, true);
        let s = tab.iter_stacks();
        assert_eq!(
            (ids(&s[0].panes), ids(&s[1].panes)),
            (vec![4], vec![1, 2, 3])
        );
    }

    /// `stacked_tab` split horizontally, so that leaf 1 holds pane 4; then
    /// leaf 0 (panes 1, 2 and 3, with pane 3 visible) is activated and
    /// zoomed.
    fn zoomable_tab() -> (Tab, [Arc<dyn Pane>; 4]) {
        let (tab, [p1, p2, p3]) = stacked_tab();
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p4 = FakePane::new(4, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p4)).unwrap();
        tab.set_active_pane(&p3);
        tab.set_zoomed(true);
        (tab, [p1, p2, p3, p4])
    }

    #[test]
    fn zoom_covers_leaf_and_keeps_header() {
        let (tab, [p1, p2, p3, p4]) = zoomable_tab();
        let panes = tab.iter_panes();
        assert_eq!(
            (
                panes.len(),
                panes[0].pane.pane_id(),
                panes[0].top,
                panes[0].height,
                panes[0].width
            ),
            (1, 3, 1, 23, 80)
        );
        for p in [&p1, &p2, &p3] {
            assert_eq!(current_size(p), size(23, 80));
        }
        assert_eq!(current_size(&p4).cols, 40);
        assert_eq!(tab.iter_stacks().len(), 1);
    }

    #[test]
    fn zoom_survives_switch_inside_leaf() {
        let (tab, [p1, ..]) = zoomable_tab();
        tab.set_active_pane(&p1);
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 1);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 1);
    }

    #[test]
    fn zoom_survives_closing_visible() {
        let (tab, [p1, ..]) = zoomable_tab();
        tab.set_active_pane(&p1);
        tab.remove_pane(1);
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 2);
    }

    #[test]
    fn zoom_ends_when_leaf_goes() {
        let (tab, _) = zoomable_tab();
        for id in [1, 2, 3] {
            tab.remove_pane(id);
        }
        assert!(tab.get_zoomed_pane().is_none());
        let panes = tab.iter_panes();
        assert_eq!(
            (
                panes.len(),
                panes[0].pane.pane_id(),
                panes[0].width,
                panes[0].height
            ),
            (1, 4, 80, 23)
        );
    }

    #[test]
    fn set_pane_zoomed_semantics() {
        let (tab, [p1, p2, _p3, p4]) = zoomable_tab();
        assert!(tab.zoomed_leaf_contains(1) && !tab.zoomed_leaf_contains(4));
        tab.set_pane_zoomed(&p1, true); // hidden member: brought to front, zoom kept
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 1);
        tab.set_pane_zoomed(&p4, false); // other leaf: nothing
        assert!(tab.get_zoomed_pane().is_some());
        tab.set_pane_zoomed(&p2, false); // hidden member of the zoomed leaf: unzoom
        assert!(tab.get_zoomed_pane().is_none());
        tab.set_pane_zoomed(&p4, true);
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 4);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 4);
    }

    #[test]
    fn switch_to_other_leaf_unzooms() {
        let (tab, [.., p4]) = zoomable_tab();
        tab.set_active_pane(&p4); // unzoom_on_switch_pane defaults to true
        assert!(tab.get_zoomed_pane().is_none());
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 4);
    }

    #[test]
    fn zoom_follows_pane_added_to_zoomed_leaf() {
        let (tab, _) = zoomable_tab();
        let p5 = FakePane::new(5, size(23, 39));
        tab.add_pane_to_stack(1, None, Arc::clone(&p5)).unwrap();
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 5);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 5);
        assert_eq!(current_size(&p5), size(23, 80)); // zoom size, not the leaf's slot
    }

    #[test]
    fn zoom_follows_reorder_inside_zoomed_leaf() {
        let (tab, _) = zoomable_tab(); // zoomed leaf [1, 2, 3], pane 3 visible
        tab.move_pane_to_stack(1, 3, 0).unwrap(); // pane 1 becomes visible
        assert_eq!(tab.get_zoomed_pane().unwrap().pane_id(), 1);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), 1);
    }

    #[test]
    fn h0_adds_no_resize_calls() {
        // With header_rows = 0 every pane must see exactly the resize calls
        // the upstream algorithm makes (tmux panes turn each one into a
        // command). Expected counts, derived by reading upstream tab.rs at
        // d962d4eb2 for panes p1 (left) and p2 (right, active):
        //  - assign_pane: upstream assigns the root without resizing: p1 0.
        //  - split_and_insert: pane1.resize(first), pane2.resize(second):
        //    p1 1, p2 1.
        //  - resize_split_by: cascade_size_from_cursor resizes each leaf
        //    below the split once: p1 2, p2 2.
        //  - set_zoomed(true): toggle_zoom resizes only the active pane
        //    (p2) to the tab size: p2 3.
        //  - set_zoomed(false): Tab::resize -> apply_sizes_from_splits
        //    resizes every leaf once: p1 3, p2 4.
        //  - remove_pane(2): the pane removed is not resized; the leaf that
        //    takes over the parent's slot is resized once (`unsplit.resize`):
        //    p1 4, p2 4.
        let tab = Tab::new(&size(24, 80));
        let p1 = FakePane::new(1, size(24, 80));
        tab.assign_pane(&p1);
        assert_eq!(resize_count(&p1), 0);

        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p2 = FakePane::new(2, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p2)).unwrap();
        assert_eq!((resize_count(&p1), resize_count(&p2)), (1, 1));

        tab.resize_split_by(0, 5);
        assert_eq!((resize_count(&p1), resize_count(&p2)), (2, 2));

        tab.set_zoomed(true);
        assert_eq!((resize_count(&p1), resize_count(&p2)), (2, 3));

        tab.set_zoomed(false);
        assert_eq!((resize_count(&p1), resize_count(&p2)), (3, 4));

        tab.remove_pane(2);
        assert_eq!((resize_count(&p1), resize_count(&p2)), (4, 4));
    }

    #[test]
    fn nested_drag_keeps_every_member_row() {
        // slots 11 / (5 / 6) on an h = 1 tab: drag the root split far down.
        let tab = vertical_pair(1);
        let vert = SplitRequest {
            direction: SplitDirection::Vertical,
            ..Default::default()
        };
        let split = tab.compute_split_size(1, vert).unwrap();
        tab.split_and_insert(1, vert, FakePane::new(3, split.second))
            .unwrap();
        tab.resize_split_by(0, 100);
        let p = tab.iter_panes();
        assert_eq!(
            p.iter().map(|p| p.height).collect::<Vec<_>>(),
            vec![17, 1, 1]
        );
        assert_eq!(p.iter().map(|p| p.top).collect::<Vec<_>>(), vec![1, 20, 23]);
    }

    #[test]
    fn nested_drag_is_unchanged_without_header_rows() {
        // h = 0 must keep upstream's (overflowing) result, derived from mux/src/tab.rs at
        // d962d4eb2: slots 11 / (5 / 6); the root's first becomes min(11+100, 24-2) = 22 and
        // its second 1; apply_pane_size keeps the inner first at 5 and saturates the inner
        // second to 0. So heights 22 / 5 / 0 at tops 0 / 23 / 29.
        let tab = vertical_pair(0);
        // Upstream halves the split pane.
        tab.set_auto_equalize(false);
        let vert = SplitRequest {
            direction: SplitDirection::Vertical,
            ..Default::default()
        };
        let split = tab.compute_split_size(1, vert).unwrap();
        tab.split_and_insert(1, vert, FakePane::new(3, split.second))
            .unwrap();
        tab.resize_split_by(0, 100);
        let p = tab.iter_panes();
        assert_eq!(
            p.iter().map(|p| p.height).collect::<Vec<_>>(),
            vec![22, 5, 0]
        );
        assert_eq!(p.iter().map(|p| p.top).collect::<Vec<_>>(), vec![0, 23, 29]);
    }

    #[test]
    fn zoomed_iter_stacks_reports_real_leaf() {
        let (tab, [.., p4]) = zoomable_tab();
        let s = tab.iter_stacks();
        assert_eq!((s.len(), s[0].index), (1, 0));
        tab.set_pane_zoomed(&p4, true);
        let s = tab.iter_stacks();
        assert_eq!((s.len(), s[0].index), (1, 1));
    }

    #[test]
    fn add_refused_resize_leaves_tab_unchanged() {
        let (tab, _) = stacked_tab();
        let before = ids(&tab.iter_all_panes());
        let visible_before = tab.iter_panes()[0].pane.pane_id();
        let refusing = FakePane::with_failing_resize(9, size(23, 80));
        assert!(tab.add_pane_to_stack(1, None, refusing).is_err());
        assert_eq!(ids(&tab.iter_all_panes()), before);
        assert_eq!(tab.iter_panes()[0].pane.pane_id(), visible_before);
    }

    #[test]
    fn zoom_handover_never_calls_set_zoomed() {
        let (tab, [p1, p2, p3, p4]) = zoomable_tab();
        let counts = |ps: &[&Arc<dyn Pane>]| -> Vec<usize> {
            ps.iter().map(|p| set_zoomed_count(p)).collect()
        };
        let all = [&p1, &p2, &p3, &p4];
        let base = counts(&all);
        // Zooming pane 3 in zoomable_tab is counted, so the counter is wired.
        assert_eq!(base, vec![0, 0, 1, 0]);

        tab.set_active_pane(&p1); // switch inside the stack
        assert_eq!(counts(&all), base);

        tab.remove_pane(1); // close the visible member
        assert_eq!(counts(&all), base);

        let p5 = FakePane::new(5, size(23, 39));
        tab.add_pane_to_stack(2, None, Arc::clone(&p5)).unwrap(); // add a new member
        assert_eq!(counts(&all), base);
        assert_eq!(set_zoomed_count(&p5), 0);

        tab.move_pane_to_stack(5, 2, 0).unwrap(); // reorder inside the zoomed stack
        assert_eq!(counts(&all), base);
        assert_eq!(set_zoomed_count(&p5), 0);
    }

    fn layout_of(tab: &Tab) -> Vec<(Vec<PaneId>, usize)> {
        tab.iter_stacks()
            .iter()
            .map(|s| (ids(&s.panes), s.visible))
            .collect()
    }

    #[test]
    fn move_refused_resize_leaves_tab_unchanged() {
        // Leaf 0 holds [1, 2], so taking 1 out leaves the splits alone and the
        // move can be checked before anything changes.
        let tab = three_leaf_tab();
        let before = layout_of(&tab);
        let p1 = tab
            .iter_all_panes()
            .into_iter()
            .find(|p| p.pane_id() == 1)
            .unwrap();
        set_fail_resize(&p1, true);
        assert!(tab.move_pane_to_stack(1, 3, 0).is_err());
        assert_eq!(layout_of(&tab), before);
    }

    #[test]
    fn removing_other_leaf_keeps_zoom_size() {
        let tab = three_leaf_tab();
        let p3 = tab
            .iter_all_panes()
            .into_iter()
            .find(|p| p.pane_id() == 3)
            .unwrap();
        tab.set_pane_zoomed(&p3, true);
        assert_eq!(current_size(&p3), size(23, 80));

        // Closing another leaf re-lays the splits out under the zoom.
        tab.remove_pane(4);
        assert_eq!(
            tab.get_zoomed_pane().map(|p| p.pane_id()),
            Some(3),
            "still zoomed"
        );
        assert_eq!(current_size(&p3), size(23, 80));
    }

    #[test]
    fn removing_other_leaf_h0_keeps_upstream_sizes() {
        // Without header rows this stays as upstream has it: the zoomed pane
        // takes its slot's size while the zoom stays.
        let tab = Tab::new(&size(24, 80));
        let p1 = FakePane::new(1, size(24, 80));
        tab.assign_pane(&p1);
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let mut panes = vec![];
        for (leaf, id) in [(0, 3), (1, 4)] {
            let split = tab.compute_split_size(leaf, horz).unwrap();
            let pane = FakePane::new(id, split.second);
            tab.split_and_insert(leaf, horz, Arc::clone(&pane)).unwrap();
            panes.push(pane);
        }
        let p3 = Arc::clone(&panes[0]);
        tab.set_pane_zoomed(&p3, true);
        assert_eq!(current_size(&p3), size(24, 80));
        tab.remove_pane(4);
        assert_eq!(tab.get_zoomed_pane().map(|p| p.pane_id()), Some(3));
        assert!(current_size(&p3).cols < 80, "{:?}", current_size(&p3));
    }

    /// An 80x24 tab with one header row and leaves [1, 2] (pane 2 visible),
    /// [3] and [4], split side by side.
    fn three_leaf_tab() -> Tab {
        let tab = Tab::with_header_rows(&size(24, 80), 1);
        tab.assign_pane(&FakePane::new(1, size(24, 80)));
        tab.add_pane_to_stack(1, None, FakePane::new(2, size(24, 80)))
            .unwrap();
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        for (leaf, id) in [(0, 3), (1, 4)] {
            let split = tab.compute_split_size(leaf, horz).unwrap();
            tab.split_and_insert(leaf, horz, FakePane::new(id, split.second))
                .unwrap();
        }
        tab
    }

    #[test]
    fn rotate_moves_whole_stacks() {
        let layout = |tab: &Tab| -> Vec<(Vec<PaneId>, usize)> {
            tab.iter_stacks()
                .iter()
                .map(|s| (ids(&s.panes), s.visible))
                .collect()
        };
        let (s0, s1, s2) = ((vec![1, 2], 1), (vec![3], 0), (vec![4], 0));
        let tab = three_leaf_tab();
        assert_eq!(layout(&tab), vec![s0.clone(), s1.clone(), s2.clone()]);

        // Same movement as upstream applies to single panes.
        tab.rotate_counter_clockwise();
        assert_eq!(layout(&tab), vec![s1.clone(), s2.clone(), s0.clone()]);

        let tab = three_leaf_tab();
        tab.rotate_clockwise();
        assert_eq!(layout(&tab), vec![s2, s0, s1]);
    }

    /// An 80x24 tab with `h` header rows split left/right at the default
    /// 50%: pane `a` on the left, pane `b` (active) on the right.
    fn horizontal_pair(h: usize, a: PaneId, b: PaneId) -> Tab {
        let tab = Tab::with_header_rows(&size(24, 80), h);
        tab.assign_pane(&FakePane::new(a, size(24, 80)));
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        tab.split_and_insert(0, horz, FakePane::new(b, split.second))
            .unwrap();
        tab
    }

    fn single(h: usize, id: PaneId, sz: TerminalSize) -> Tab {
        let tab = Tab::with_header_rows(&sz, h);
        tab.assign_pane(&FakePane::new(id, sz));
        tab
    }

    /// (members, visible, left, top, width, height) of every stack.
    fn stack_layout(tab: &Tab) -> Vec<(Vec<PaneId>, usize, usize, usize, usize, usize)> {
        tab.iter_stacks()
            .iter()
            .map(|s| (ids(&s.panes), s.visible, s.left, s.top, s.width, s.height))
            .collect()
    }

    fn beside(direction: SplitDirection, after: bool) -> SplitRequest {
        SplitRequest {
            direction,
            target_is_second: after,
            ..Default::default()
        }
    }

    #[test]
    fn graft_puts_a_whole_tree_beside_the_target() {
        let target = single(1, 1, size(24, 80));
        // The halving layout; graft_evens_out_the_run covers the even one.
        target.set_auto_equalize(false);
        let source = horizontal_pair(1, 2, 3); // [2 | 3], 3 active
        let tree = source.take_tree().unwrap();
        assert!(source.is_dead(), "a tab whose tree was taken has no panes");

        target
            .graft(1, beside(SplitDirection::Horizontal, true), tree)
            .map_err(|(err, _)| err)
            .unwrap();

        let stacks = target.iter_stacks();
        assert_eq!(
            stacks.iter().map(|s| ids(&s.panes)).collect::<Vec<_>>(),
            vec![vec![1], vec![2], vec![3]]
        );
        // The target keeps the left half; the grafted tree fills the right
        // half, its own split kept.
        assert_eq!((stacks[0].left, stacks[0].width), (0, 39));
        assert_eq!(stacks[1].left, 40);
        assert_eq!(stacks[1].width + 1 + stacks[2].width, 40);
        assert_eq!(stacks[2].left, stacks[1].left + stacks[1].width + 1);
        assert!(stacks.iter().all(|s| s.height == 24));
        // Every member is sized for its new slot.
        for s in &stacks {
            for p in &s.panes {
                assert_eq!(
                    current_size(p),
                    member_size(&slot_of(s), 1),
                    "pane {}",
                    p.pane_id()
                );
            }
        }
        assert_eq!(
            target.get_active_pane().unwrap().pane_id(),
            3,
            "the grafted tree's active pane becomes the active pane"
        );
    }

    fn slot_of(s: &PositionedStack) -> TerminalSize {
        TerminalSize {
            rows: s.height,
            cols: s.width,
            pixel_width: s.pixel_width,
            pixel_height: s.pixel_height,
            dpi: 96,
        }
    }

    #[test]
    fn graft_before_the_target_puts_the_tree_first() {
        let target = single(1, 1, size(24, 80));
        // The halving layout, which rounds towards the new side.
        target.set_auto_equalize(false);
        let source = single(1, 2, size(24, 80));
        target
            .graft(
                1,
                beside(SplitDirection::Horizontal, false),
                source.take_tree().unwrap(),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        assert_eq!(
            target
                .iter_stacks()
                .iter()
                .map(|s| (ids(&s.panes), s.left))
                .collect::<Vec<_>>(),
            vec![(vec![2], 0), (vec![1], 41)]
        );
        assert_eq!(target.get_active_pane().unwrap().pane_id(), 2);

        let target = single(1, 1, size(24, 80));
        let source = single(1, 2, size(24, 80));
        target
            .graft(
                1,
                beside(SplitDirection::Vertical, false),
                source.take_tree().unwrap(),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        let stacks = target.iter_stacks();
        assert_eq!(
            (ids(&stacks[0].panes), ids(&stacks[1].panes)),
            (vec![2], vec![1])
        );
        assert!(stacks[0].top < stacks[1].top, "the tree goes on top");
    }

    #[test]
    fn graft_targets_a_leaf_inside_a_split() {
        let target = horizontal_pair(1, 1, 2); // [1 | 2]
        let source = single(1, 3, size(24, 80));
        target
            .graft(
                1,
                beside(SplitDirection::Vertical, true),
                source.take_tree().unwrap(),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        let stacks = target.iter_stacks();
        assert_eq!(
            stacks.iter().map(|s| ids(&s.panes)).collect::<Vec<_>>(),
            vec![vec![1], vec![3], vec![2]],
            "pane 3 goes below pane 1, in the left column"
        );
        assert_eq!((stacks[1].left, stacks[1].width), (0, 39));
        assert!(stacks[1].top > stacks[0].top);
        assert_eq!(stacks[2].height, 24, "the right column is untouched");
    }

    #[test]
    fn graft_refuses_a_tree_that_does_not_fit_and_hands_it_back() {
        // Two stacked leaves need 2 + 1 + 2 rows; this tab has 4.
        let target = single(1, 1, size(4, 80));
        let before = stack_layout(&target);
        let source = horizontal_pair(1, 2, 3);
        let source_before = stack_layout(&source);
        let tree = source.take_tree().unwrap();

        let (err, tree) = target
            .graft(1, beside(SplitDirection::Vertical, true), tree)
            .unwrap_err();
        assert!(err.to_string().contains("space"), "{:#}", err);
        assert_eq!(stack_layout(&target), before);

        source.restore_tree(tree);
        assert_eq!(stack_layout(&source), source_before);
        assert_eq!(source.get_active_pane().unwrap().pane_id(), 3);
    }

    #[test]
    fn graft_refuses_a_stack_into_a_tab_without_header_rows() {
        let target = single(0, 1, size(24, 80));
        let source = single(1, 5, size(24, 80)); // one leaf holding 5 and 6
        source
            .add_pane_to_stack(5, None, FakePane::new(6, size(24, 80)))
            .unwrap();
        let (err, _tree) = target
            .graft(
                1,
                beside(SplitDirection::Horizontal, true),
                source.take_tree().unwrap(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("header rows"), "{:#}", err);
        assert_eq!(ids(&target.iter_all_panes()), vec![1]);

        // Single-member leaves are fine: they lose nothing.
        let source = horizontal_pair(1, 2, 3);
        target
            .graft(
                1,
                beside(SplitDirection::Horizontal, true),
                source.take_tree().unwrap(),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        let stacks = target.iter_stacks();
        assert_eq!(stacks.len(), 3);
        for s in &stacks {
            assert_eq!(current_size(&s.panes[0]), member_size(&slot_of(s), 0));
        }
    }

    #[test]
    fn graft_into_a_zoomed_tab_unzooms_it_first() {
        let target = horizontal_pair(1, 1, 2);
        target.set_zoomed(true);
        target
            .graft(
                1,
                beside(SplitDirection::Vertical, true),
                single(1, 3, size(24, 80)).take_tree().unwrap(),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        assert!(target.get_zoomed_pane().is_none());
        assert_eq!(target.iter_stacks().len(), 3);
    }

    #[test]
    fn a_failed_graft_leaves_a_zoomed_tab_zoomed() {
        let target = Tab::with_header_rows(&size(4, 80), 1);
        target.assign_pane(&FakePane::new(1, size(4, 80)));
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = target.compute_split_size(0, horz).unwrap();
        target
            .split_and_insert(0, horz, FakePane::new(2, split.second))
            .unwrap();
        target.set_zoomed(true);
        let (_err, _tree) = target
            .graft(
                2,
                beside(SplitDirection::Vertical, true),
                single(1, 3, size(24, 80)).take_tree().unwrap(),
            )
            .unwrap_err();
        assert_eq!(target.get_zoomed_pane().unwrap().pane_id(), 2);
        assert_eq!(target.iter_stacks().len(), 1, "zoomed: one stack shown");
    }

    #[test]
    fn take_and_restore_tree_round_trips() {
        let source = horizontal_pair(1, 2, 3);
        let p2 = source.iter_all_panes()[0].clone();
        source.set_active_pane(&p2);
        let before = stack_layout(&source);
        let tree = source.take_tree().unwrap();
        assert_eq!(ids(&tree.panes()), vec![2, 3]);
        assert_eq!(tree.active_pane().unwrap().pane_id(), 2);
        source.restore_tree(tree);
        assert_eq!(stack_layout(&source), before);
        assert_eq!(source.get_active_pane().unwrap().pane_id(), 2);
        assert!(!source.is_dead());
    }

    #[test]
    fn add_panes_to_stack_inserts_in_order_and_shows_one() {
        let target = horizontal_pair(1, 1, 4); // [1 | 4], 4 active
        let p2 = FakePane::new(2, size(24, 80));
        let p3 = FakePane::new(3, size(24, 80));
        target
            .add_panes_to_stack(1, Some(1), vec![Arc::clone(&p2), Arc::clone(&p3)], 3)
            .unwrap();
        let stacks = target.iter_stacks();
        assert_eq!(
            (ids(&stacks[0].panes), stacks[0].visible),
            (vec![1, 2, 3], 2)
        );
        assert_eq!(target.get_active_pane().unwrap().pane_id(), 3);
        assert_eq!(current_size(&p2), member_size(&slot_of(&stacks[0]), 1));
        assert_eq!(current_size(&p3), member_size(&slot_of(&stacks[0]), 1));

        // No index means at the end.
        target
            .add_panes_to_stack(4, None, vec![FakePane::new(5, size(24, 80))], 5)
            .unwrap();
        assert_eq!(ids(&target.iter_stacks()[1].panes), vec![4, 5]);
    }

    #[test]
    fn add_panes_to_stack_is_all_or_nothing() {
        let target = horizontal_pair(1, 1, 4);
        let before = stack_layout(&target);
        let err = target
            .add_panes_to_stack(
                1,
                None,
                vec![
                    FakePane::new(2, size(24, 80)),
                    FakePane::with_failing_resize(3, size(24, 80)),
                ],
                2,
            )
            .unwrap_err();
        assert!(err.to_string().contains("refuses"), "{:#}", err);
        assert_eq!(stack_layout(&target), before);

        let headerless = single(0, 1, size(24, 80));
        assert!(headerless
            .add_panes_to_stack(1, None, vec![FakePane::new(2, size(24, 80))], 2)
            .is_err());
        assert_eq!(ids(&headerless.iter_all_panes()), vec![1]);
    }

    /// A `rows` x `cols` tab with one header row whose single leaf stacks
    /// panes 1..=n in that order, with pane `visible` shown and focused.
    fn one_stack(n: usize, rows: usize, cols: usize, visible: PaneId) -> (Tab, Vec<Arc<dyn Pane>>) {
        let tab = Tab::with_header_rows(&size(rows, cols), 1);
        let member = size(rows - 1, cols);
        let panes: Vec<Arc<dyn Pane>> = (1..=n).map(|id| FakePane::new(id, member)).collect();
        tab.assign_pane(&panes[0]);
        for pane in &panes[1..] {
            tab.add_pane_to_stack(pane.pane_id() - 1, None, Arc::clone(pane))
                .unwrap();
        }
        tab.set_active_pane(&panes[visible - 1]);
        (tab, panes)
    }

    /// The widths `spread_stack` gives `n` members of a `total` column slot.
    fn even_widths(total: usize, n: usize) -> Vec<usize> {
        let avail = total - (n - 1);
        (0..n)
            .map(|i| avail / n + usize::from(i < avail % n))
            .collect()
    }

    fn resize_counts(panes: &[Arc<dyn Pane>]) -> Vec<usize> {
        panes.iter().map(resize_count).collect()
    }

    #[test]
    fn spread_lays_members_side_by_side_in_equal_widths() {
        let (tab, panes) = one_stack(4, 24, 80, 2);
        let before = resize_counts(&panes);

        assert!(tab.spread_stack(3).unwrap());

        let stacks = tab.iter_stacks();
        assert_eq!(stacks.len(), 4);
        assert!(stacks.iter().all(|s| s.panes.len() == 1));
        let positioned = tab.iter_panes();
        assert_eq!(ids(&tab.iter_all_panes()), vec![1, 2, 3, 4]);
        // 80 columns less 3 dividers is 77: 20 + 19 + 19 + 19.
        assert_eq!(even_widths(80, 4), vec![20, 19, 19, 19]);
        assert_eq!(
            positioned
                .iter()
                .map(|p| (p.pane.pane_id(), p.left, p.width, p.top, p.height))
                .collect::<Vec<_>>(),
            vec![
                (1, 0, 20, 1, 23),
                (2, 21, 19, 1, 23),
                (3, 41, 19, 1, 23),
                (4, 61, 19, 1, 23),
            ]
        );
        for (pane, width) in panes.iter().zip(even_widths(80, 4)) {
            assert_eq!(current_size(pane), size(23, width));
        }
        // Every member is resized exactly once.
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![1, 1, 1, 1]
        );
        // The pane that was shown keeps the focus.
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 2);
    }

    #[test]
    fn spread_refuses_when_a_member_would_be_too_narrow() {
        // 30 columns less 2 dividers leaves 9 columns each: too narrow.
        let (tab, panes) = one_stack(3, 24, 30, 1);
        let before = resize_counts(&panes);
        assert!(!tab.spread_stack(1).unwrap());
        assert_eq!(tab.iter_stacks().len(), 1);
        assert_eq!(ids(&tab.iter_stacks()[0].panes), vec![1, 2, 3]);
        assert_eq!(resize_counts(&panes), before);

        // 32 columns leave exactly 10 each, which is enough.
        let (tab, _) = one_stack(3, 24, 32, 1);
        assert!(tab.spread_stack(1).unwrap());
        assert_eq!(tab.iter_stacks().len(), 3);
    }

    #[test]
    fn spread_of_a_single_member_does_nothing() {
        let (tab, panes) = one_stack(1, 24, 80, 1);
        let before = resize_counts(&panes);
        assert!(!tab.spread_stack(1).unwrap());
        assert_eq!(tab.iter_stacks().len(), 1);
        assert_eq!(resize_counts(&panes), before);
    }

    #[test]
    fn spread_requires_header_rows() {
        let tab = Tab::new(&size(24, 80));
        tab.assign_pane(&FakePane::new(1, size(24, 80)));
        assert!(tab.spread_stack(1).is_err());
        let (tab, _) = one_stack(2, 24, 80, 1);
        assert!(tab.spread_stack(9).is_err());
    }

    #[test]
    fn spread_renumbers_later_leaves_and_keeps_their_focus() {
        let (tab, [_, _, p3]) = stacked_tab(); // leaf 0: [1, 2, 3], pane 3 shown
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p4 = FakePane::new(4, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p4)).unwrap();
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 4);
        let slot = tab.iter_stacks()[0].width;
        let p4_before = resize_count(&p4);
        let p4_size = current_size(&p4);

        assert!(tab.spread_stack(3).unwrap());

        let positioned = tab.iter_panes();
        assert_eq!(
            positioned
                .iter()
                .map(|p| (p.pane.pane_id(), p.width))
                .collect::<Vec<_>>(),
            even_widths(slot, 3)
                .into_iter()
                .enumerate()
                .map(|(i, w)| (i + 1, w))
                .chain(std::iter::once((4, p4_size.cols)))
                .collect::<Vec<_>>()
        );
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 4);
        assert!(positioned[3].is_active);
        assert_eq!(resize_count(&p4), p4_before); // untouched
        assert_eq!(tab.leaf_index_of(3), Some(2));
        assert_eq!(current_size(&p3).cols, even_widths(slot, 3)[2]);
    }

    #[test]
    fn spread_while_zoomed_unzooms_and_resizes_each_pane_once() {
        let (tab, panes) = zoomable_tab(); // zoomed leaf [1, 2, 3] (3 shown), leaf [4]
        let slot = {
            // The leaf's slot once unzoomed: the tab is 80 wide, split at 50%.
            let horz = SplitRequest {
                direction: SplitDirection::Horizontal,
                ..Default::default()
            };
            let unzoomed = Tab::with_header_rows(&size(24, 80), 1);
            unzoomed.assign_pane(&FakePane::new(9, size(23, 80)));
            unzoomed.compute_split_size(0, horz).unwrap().first.cols
        };
        let before = resize_counts(&panes);

        assert!(tab.spread_stack(3).unwrap());

        assert!(tab.get_zoomed_pane().is_none());
        let positioned = tab.iter_panes();
        assert_eq!(
            positioned
                .iter()
                .map(|p| p.pane.pane_id())
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            positioned
                .iter()
                .take(3)
                .map(|p| p.width)
                .collect::<Vec<_>>(),
            even_widths(slot, 3)
        );
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 3);
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![1, 1, 1, 1]
        );
        for p in &positioned {
            assert_eq!(current_size(&p.pane).cols, p.width);
            assert_eq!(current_size(&p.pane).rows, p.height);
        }
    }

    #[test]
    fn break_into_tabs_keeps_one_pane_and_hands_back_all_in_order() {
        let (tab, [p1, p2, p3]) = stacked_tab(); // leaf 0: [1, 2, 3], pane 3 shown
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p4 = FakePane::new(4, split.second);
        tab.split_and_insert(0, horz, Arc::clone(&p4)).unwrap();
        let panes = vec![p1, p2, p3, Arc::clone(&p4)];
        let before = resize_counts(&panes);

        let all = tab.break_up(4).unwrap();

        assert_eq!(ids(&all), vec![1, 2, 3, 4]);
        assert_eq!(leaves_of_tab(&tab), vec![vec![4]]);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 4);
        assert_eq!(current_size(&p4), size(23, 80));
        let after = resize_counts(&panes);
        // Only the pane that stays is resized; the tab's new owner sizes the rest.
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![0, 0, 0, 1]
        );
    }

    #[test]
    fn break_into_tabs_unzooms() {
        let (tab, panes) = zoomable_tab(); // zoomed leaf [1, 2, 3] (3 shown), leaf [4]
        let before = resize_counts(&panes);
        let all = tab.break_up(3).unwrap();
        assert_eq!(ids(&all), vec![1, 2, 3, 4]);
        assert!(tab.get_zoomed_pane().is_none());
        assert_eq!(leaves_of_tab(&tab), vec![vec![3]]);
        assert_eq!(current_size(&panes[2]), size(23, 80));
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![0, 0, 1, 0]
        );
    }

    #[test]
    fn break_into_tabs_of_a_single_pane_changes_nothing() {
        let (tab, panes) = one_stack(1, 24, 80, 1);
        let before = resize_counts(&panes);
        assert_eq!(ids(&tab.break_up(1).unwrap()), vec![1]);
        assert_eq!(resize_counts(&panes), before);
        assert!(tab.break_up(7).is_err());
    }

    #[test]
    fn break_into_tabs_refused_resize_changes_nothing() {
        let (tab, [_, _, p3]) = stacked_tab();
        set_fail_resize(&p3, true);
        assert!(tab.break_up(3).is_err());
        assert_eq!(leaves_of_tab(&tab), vec![vec![1, 2, 3]]);
    }

    /// A `rows` x 80 tab with `h` header rows split once at 50%, left and
    /// right, pane 2 (right) active.
    fn side_by_side(h: usize, rows: usize) -> (Tab, Vec<Arc<dyn Pane>>) {
        let tab = Tab::with_header_rows(&size(rows, 80), h);
        let p1 = FakePane::new(1, member_size(&size(rows, 80), h));
        tab.assign_pane(&p1);
        let horz = SplitRequest {
            direction: SplitDirection::Horizontal,
            ..Default::default()
        };
        let split = tab.compute_split_size(0, horz).unwrap();
        let p2 = FakePane::new(2, member_size(&split.second, h));
        tab.split_and_insert(0, horz, Arc::clone(&p2)).unwrap();
        (tab, vec![p1, p2])
    }

    #[test]
    fn header_rows_follow_turning_on_gives_every_leaf_a_strip_row() {
        let (tab, panes) = side_by_side(0, 24);
        let before = resize_counts(&panes);
        assert!(tab.set_header_rows(1));
        assert_eq!(tab.header_rows(), 1);
        for p in tab.iter_panes() {
            assert_eq!((p.top, p.height), (1, 23));
            assert_eq!(current_size(&p.pane).rows, 23);
            assert_eq!(current_size(&p.pane).cols, p.width);
        }
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
        // Asking again changes nothing.
        assert!(!tab.set_header_rows(1));
        assert_eq!(resize_counts(&panes), after);
    }

    #[test]
    fn header_rows_follow_turning_off_without_stacks_takes_the_row_back() {
        let (tab, panes) = side_by_side(1, 24);
        let before = resize_counts(&panes);
        assert!(tab.set_header_rows(0));
        assert_eq!(tab.header_rows(), 0);
        for p in tab.iter_panes() {
            assert_eq!((p.top, p.height), (0, 24));
            assert_eq!(current_size(&p.pane).rows, 24);
        }
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
    }

    #[test]
    fn header_rows_follow_turning_off_keeps_the_strip_of_a_tab_with_a_stack() {
        let (tab, panes) = stacked_tab();
        let before = resize_counts(&panes);
        assert!(!tab.set_header_rows(0));
        assert_eq!(tab.header_rows(), 1);
        assert_eq!(resize_counts(&panes), before);
    }

    #[test]
    fn header_rows_follow_skips_a_tab_with_no_room_for_the_row() {
        let tab = Tab::new(&size(1, 80));
        let p1 = FakePane::new(1, size(1, 80));
        tab.assign_pane(&p1);
        assert!(!tab.set_header_rows(1));
        assert_eq!(tab.header_rows(), 0);
        assert_eq!(resize_count(&p1), 0);
    }

    #[test]
    fn header_rows_follow_in_a_zoomed_tab_resizes_each_pane_once() {
        let (tab, panes) = side_by_side(0, 24);
        tab.set_zoomed(true); // pane 2 fills the tab
        let before = resize_counts(&panes);
        assert!(tab.set_header_rows(1));
        // The zoomed pane is the whole tab less the strip row.
        assert_eq!(current_size(&panes[1]), size(23, 80));
        assert_eq!(current_size(&panes[0]).rows, 23);
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
        tab.set_zoomed(false);
        for p in tab.iter_panes() {
            assert_eq!((p.top, p.height), (1, 23));
        }
    }

    fn leaves_of_tab(tab: &Tab) -> Vec<Vec<PaneId>> {
        tab.iter_stacks().iter().map(|s| ids(&s.panes)).collect()
    }

    fn is_send_and_sync<T: Send + Sync>() -> bool {
        true
    }

    #[test]
    fn tab_is_send_and_sync() {
        assert!(is_send_and_sync::<Tab>());
    }

    /// Splits the leaf holding `pane_id` as `request` asks, putting a new
    /// pane `new_id` there, sized as compute_split_size says.
    fn split_beside(tab: &Tab, pane_id: PaneId, request: SplitRequest, new_id: PaneId) {
        let leaf = tab.leaf_index_of(pane_id).unwrap();
        let split = tab.compute_split_size(leaf, request).unwrap();
        tab.split_and_insert(leaf, request, FakePane::new(new_id, split.second))
            .unwrap();
    }

    /// (pane id, left, width) of every visible pane, in leaf order.
    fn columns(tab: &Tab) -> Vec<(PaneId, usize, usize)> {
        tab.iter_panes()
            .iter()
            .map(|p| (p.pane.pane_id(), p.left, p.width))
            .collect()
    }

    /// Every pane is sized for the slot it is in.
    fn assert_panes_fit(tab: &Tab) {
        let h = tab.header_rows();
        for s in tab.iter_stacks() {
            let slot = TerminalSize {
                rows: s.height,
                cols: s.width,
                pixel_width: s.pixel_width,
                pixel_height: s.pixel_height,
                dpi: 96,
            };
            for p in &s.panes {
                let have = current_size(p);
                let want = member_size(&slot, h);
                assert_eq!(
                    (have.rows, have.cols),
                    (want.rows, want.cols),
                    "pane {}",
                    p.pane_id()
                );
            }
        }
    }

    #[test]
    fn split_even_spreads_a_row_evenly() {
        for h in [0, 1] {
            let tab = single(h, 1, size(24, 80));
            tab.set_auto_equalize(true);
            let right = beside(SplitDirection::Horizontal, true);
            split_beside(&tab, 1, right, 2);
            split_beside(&tab, 2, right, 3);
            split_beside(&tab, 3, right, 4);
            // 80 columns less 3 dividers is 77: 19 each, the spare one last.
            assert_eq!(
                columns(&tab),
                vec![(1, 0, 19), (2, 20, 19), (3, 40, 19), (4, 60, 20)],
                "h = {}",
                h
            );
            assert_panes_fit(&tab);
        }
    }

    #[test]
    fn split_even_resizes_each_moved_pane_once() {
        let tab = single(1, 1, size(24, 80));
        tab.set_auto_equalize(true);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        let panes = tab.iter_all_panes();
        let before = resize_counts(&panes);
        split_beside(&tab, 2, right, 3);
        // 1 and 2 both narrow to a third, once each.
        let after = resize_counts(&panes);
        assert_eq!(
            after
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
        // The new pane was created at its final width and resized once
        // into its slot, as split_and_insert always did.
        let new = tab.iter_all_panes().pop().unwrap();
        assert_eq!(resize_count(&new), 1);
        assert_eq!(current_size(&new).cols, 26);
    }

    #[test]
    fn split_even_leaves_other_rows_alone() {
        // [1 | (2 / 3)], then 3 split to the right: only the bottom right
        // row changes; 1 keeps its half.
        let tab = horizontal_pair(0, 1, 2);
        tab.set_auto_equalize(true);
        split_beside(&tab, 2, beside(SplitDirection::Vertical, true), 3);
        split_beside(&tab, 3, beside(SplitDirection::Horizontal, true), 4);
        let p = tab.iter_panes();
        let by_id = |id: PaneId| p.iter().find(|p| p.pane.pane_id() == id).unwrap();
        assert_eq!((by_id(1).left, by_id(1).width), (0, 39));
        assert_eq!((by_id(2).left, by_id(2).width), (40, 40));
        assert_eq!((by_id(3).left, by_id(3).width), (40, 19));
        assert_eq!((by_id(4).left, by_id(4).width), (60, 20));
        // 24 rows less the divider: 11 above, 12 below.
        assert_eq!(
            (by_id(2).height, by_id(3).height, by_id(4).height),
            (11, 12, 12)
        );
        assert_panes_fit(&tab);
    }

    #[test]
    fn split_even_counts_a_split_across_as_its_widest_row() {
        // [1 | (2 / (3 | 4))]: splitting 1 to the right makes four columns
        // of a quarter each, with 2 spanning the right two.
        let tab = horizontal_pair(0, 1, 2);
        tab.set_auto_equalize(true);
        split_beside(&tab, 2, beside(SplitDirection::Vertical, true), 3);
        split_beside(&tab, 3, beside(SplitDirection::Horizontal, true), 4);
        split_beside(&tab, 1, beside(SplitDirection::Horizontal, true), 5);
        let p = tab.iter_panes();
        let width = |id: PaneId| p.iter().find(|p| p.pane.pane_id() == id).unwrap().width;
        assert_eq!([1, 5, 2, 3, 4].map(width), [19, 19, 40, 19, 20]);
        assert_panes_fit(&tab);
    }

    #[test]
    fn split_even_top_level_joins_the_row() {
        let tab = horizontal_pair(0, 1, 2);
        tab.set_auto_equalize(true);
        let request = SplitRequest {
            top_level: true,
            ..beside(SplitDirection::Horizontal, true)
        };
        split_beside(&tab, 2, request, 3);
        assert_eq!(columns(&tab), vec![(1, 0, 26), (2, 27, 26), (3, 54, 26)]);
        assert_eq!(tab.get_active_pane().unwrap().pane_id(), 3);
        assert_panes_fit(&tab);
    }

    #[test]
    fn split_even_off_halves_the_split_pane() {
        let tab = single(0, 1, size(24, 80));
        tab.set_auto_equalize(false);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        split_beside(&tab, 2, right, 3);
        assert_eq!(columns(&tab), vec![(1, 0, 39), (2, 40, 19), (3, 60, 20)]);
    }

    #[test]
    fn split_even_skips_an_explicit_size() {
        let tab = single(0, 1, size(24, 80));
        tab.set_auto_equalize(true);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        let request = SplitRequest {
            size: SplitSize::Cells(10),
            ..right
        };
        split_beside(&tab, 2, request, 3);
        assert_eq!(columns(&tab), vec![(1, 0, 39), (2, 40, 29), (3, 70, 10)]);
    }

    #[test]
    fn split_even_refused_resize_leaves_the_tab_as_it_was() {
        let tab = single(0, 1, size(24, 80));
        tab.set_auto_equalize(true);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        let before = columns(&tab);
        let first = tab.iter_all_panes().remove(0);
        set_fail_resize(&first, true);
        let leaf = tab.leaf_index_of(2).unwrap();
        assert!(tab
            .split_and_insert(leaf, right, FakePane::new(3, size(24, 26)))
            .is_err());
        set_fail_resize(&first, false);
        assert_eq!(columns(&tab), before);
        assert_panes_fit(&tab);
    }

    #[test]
    fn close_even_spreads_the_rest_of_the_row() {
        let tab = single(1, 1, size(24, 80));
        tab.set_auto_equalize(true);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        split_beside(&tab, 2, right, 3);
        let panes = tab.iter_all_panes();
        let before = resize_counts(&panes);
        tab.remove_pane(2);
        assert_eq!(columns(&tab), vec![(1, 0, 39), (3, 40, 40)]);
        assert_panes_fit(&tab);
        let after = resize_counts(&panes);
        assert_eq!(
            [0, 2].map(|i| after[i] - before[i]),
            [1, 1],
            "each pane left is resized once"
        );
    }

    #[test]
    fn close_even_leaves_other_rows_alone() {
        // [1 | (2 / (3 | 4 | 5))]: closing 4 spreads 3 and 5 over the
        // bottom right; 1 and 2 keep their size and are not resized.
        let tab = horizontal_pair(0, 1, 2);
        tab.set_auto_equalize(true);
        split_beside(&tab, 2, beside(SplitDirection::Vertical, true), 3);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 3, right, 4);
        split_beside(&tab, 4, right, 5);
        let panes = tab.iter_all_panes();
        let before = resize_counts(&panes);
        tab.remove_pane(4);
        let p = tab.iter_panes();
        let width = |id: PaneId| p.iter().find(|p| p.pane.pane_id() == id).unwrap().width;
        assert_eq!([1, 2, 3, 5].map(width), [39, 40, 19, 20]);
        let after = resize_counts(&panes);
        assert_eq!([0, 1].map(|i| after[i] - before[i]), [0, 0]);
        assert_panes_fit(&tab);
    }

    #[test]
    fn close_even_off_gives_the_room_to_the_neighbor() {
        let tab = single(0, 1, size(24, 80));
        tab.set_auto_equalize(true);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        split_beside(&tab, 2, right, 3);
        tab.set_auto_equalize(false);
        tab.remove_pane(2);
        assert_eq!(columns(&tab), vec![(1, 0, 26), (3, 27, 53)]);
        assert_panes_fit(&tab);
    }

    #[test]
    fn equalize_evens_out_the_whole_tab() {
        // Built halving: ([1 | (2 | 3)] / 4), then the row of three made
        // taller.
        let tab = single(1, 1, size(24, 80));
        tab.set_auto_equalize(false);
        split_beside(&tab, 1, beside(SplitDirection::Vertical, true), 4);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        split_beside(&tab, 2, right, 3);
        tab.set_active_idx(0);
        tab.adjust_pane_size(PaneDirection::Down, 5);
        assert_ne!(columns(&tab)[0].2, 26);

        assert!(tab.equalize_panes());
        let p = tab.iter_panes();
        let get = |id: PaneId| p.iter().find(|p| p.pane.pane_id() == id).unwrap();
        assert_eq!([1, 2, 3].map(|id| get(id).width), [26, 26, 26]);
        assert_eq!(get(4).width, 80);
        // 24 rows less the divider: slots of 11 and 12, each with a header
        // row on top.
        assert_eq!(
            (get(1).top, get(1).height, get(4).top, get(4).height),
            (1, 10, 13, 11)
        );
        assert_panes_fit(&tab);

        // Already even: nothing is resized.
        let panes = tab.iter_all_panes();
        let before = resize_counts(&panes);
        assert!(tab.equalize_panes());
        assert_eq!(resize_counts(&panes), before);
    }

    #[test]
    fn equalize_does_nothing_while_zoomed() {
        let tab = single(0, 1, size(24, 80));
        tab.set_auto_equalize(false);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        split_beside(&tab, 2, right, 3);
        let before = columns(&tab);
        tab.set_zoomed(true);
        assert!(!tab.equalize_panes());
        tab.set_zoomed(false);
        assert_eq!(columns(&tab), before);
    }

    #[test]
    fn equalize_refused_resize_leaves_the_tab_as_it_was() {
        let tab = single(0, 1, size(24, 80));
        tab.set_auto_equalize(false);
        let right = beside(SplitDirection::Horizontal, true);
        split_beside(&tab, 1, right, 2);
        split_beside(&tab, 2, right, 3);
        let before = columns(&tab);
        let third = tab.iter_all_panes().pop().unwrap();
        set_fail_resize(&third, true);
        assert!(!tab.equalize_panes());
        set_fail_resize(&third, false);
        assert_eq!(columns(&tab), before);
        assert_panes_fit(&tab);
    }

    #[test]
    fn graft_evens_out_the_run() {
        let target = horizontal_pair(1, 1, 2); // [1 | 2]
        target.set_auto_equalize(true);
        let source = horizontal_pair(1, 3, 4); // [3 | 4]
        target
            .graft(
                2,
                beside(SplitDirection::Horizontal, true),
                source.take_tree().unwrap(),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        // Four columns: 77 cells once the dividers are out, 19 each, the
        // spare one last.
        assert_eq!(
            columns(&target),
            vec![(1, 0, 19), (2, 20, 19), (3, 40, 19), (4, 60, 20)]
        );
        assert_panes_fit(&target);
    }

    #[test]
    fn split_even_fits_where_halving_would_not() {
        // A pane moved beside another of its own column is taken out first,
        // which evens the column out: that can leave the target too short to
        // halve while the column still has room for one more pane.
        let tab = single(1, 1, size(24, 80));
        tab.set_auto_equalize(true);
        let below = beside(SplitDirection::Vertical, true);
        for id in 2..=6 {
            split_beside(&tab, id - 1, below, id);
        }
        // Pane 1 as tall as the others allow.
        tab.resize_split_by(0, 24);
        let height = |id: PaneId| {
            tab.iter_stacks()
                .iter()
                .find(|s| s.panes.iter().any(|p| p.pane_id() == id))
                .unwrap()
                .height
        };
        assert_eq!(height(1), 9);
        tab.check_split(0, below).unwrap();

        tab.remove_pane(6);
        assert_eq!(height(1), 4, "a 4 row slot cannot be halved");
        split_beside(&tab, 1, below, 7);
        let heights: Vec<usize> = tab.iter_stacks().iter().map(|s| s.height).collect();
        assert_eq!(heights, vec![3, 3, 3, 3, 3, 4]);
        assert_panes_fit(&tab);
    }
}
