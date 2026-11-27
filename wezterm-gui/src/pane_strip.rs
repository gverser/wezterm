//! Pure layout of one pane stack's tab strip: titles and states in,
//! one `Line` of cells plus hit regions out. Rendering and mouse
//! registration live elsewhere; keeping this free of GUI state makes the
//! width arithmetic unit-testable.
use finl_unicode::grapheme_clusters::Graphemes;
use mux::pane::PaneId;
use termwiz::cell::{Cell, CellAttributes};
use termwiz::color::ColorAttribute;
use termwiz::surface::SEQ_ZERO;
use wezterm_term::Line;

pub struct StripTab {
    pub pane_id: PaneId,
    pub title: String,
    pub unseen: bool,
    pub is_visible: bool,
}

pub struct StripStyle {
    pub background: CellAttributes,
    pub active: CellAttributes,
    pub visible: CellAttributes,
    pub hidden: CellAttributes,
    /// The unseen-output dot, on its tab's background.
    pub marker: ColorAttribute,
    /// The close cross, on its tab's background; None draws it like the
    /// rest of its tab.
    pub close: Option<ColorAttribute>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripHitKind {
    Tab(PaneId),
    Close(PaneId),
    /// The button that spreads the stack out side by side.
    Spread,
}

/// `x` and `width` are in cells, measured from the left edge of the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripHit {
    pub kind: StripHitKind,
    pub x: usize,
    pub width: usize,
}

pub struct StripLayout {
    pub line: Line,
    pub hits: Vec<StripHit>,
}

/// The spread button: a blank, then this glyph, at the right end of the
/// strip of a stack with more than one member. JetBrains Mono, the default
/// font, has it, so drawing it needs no fallback font.
const SPREAD_GLYPH: &str = "◫";
const SPREAD_WIDTH: usize = 2;

pub fn layout_strip(
    tabs: &[StripTab],
    leaf_is_active: bool,
    width: usize,
    style: &StripStyle,
) -> StripLayout {
    let mut cells: Vec<Cell> = Vec::with_capacity(width);
    let mut hits = vec![];
    let n = tabs.len();
    // Nothing to spread with one member; and a strip too narrow for the
    // button and one squeezed tab keeps all its room for the tabs.
    let spread = n > 1 && width >= SPREAD_WIDTH + MIN_TAB;
    let tabs_width = if spread { width - SPREAD_WIDTH } else { width };

    if tabs_width > 0 && n > 0 {
        let naturals: Vec<usize> = tabs.iter().map(natural_width).collect();
        let (first, widths): (usize, Vec<usize>) = if naturals.iter().sum::<usize>() <= tabs_width {
            (0, naturals)
        } else if n * MIN_TAB <= tabs_width {
            let cap = MIN_TAB.max(tabs_width / n);
            (0, naturals.iter().map(|&w| w.min(cap)).collect())
        } else {
            // Not even MIN_TAB per tab fits: show a window of equal-width
            // tabs that contains the visible one, centred where possible.
            let tab_w = MIN_TAB.min(tabs_width);
            let k = (tabs_width / MIN_TAB).max(1).min(n);
            let visible = tabs.iter().position(|t| t.is_visible).unwrap_or(0);
            let first = visible.saturating_sub((k - 1) / 2).min(n - k);
            (first, vec![tab_w; k])
        };

        let mut x = 0;
        for (tab, &w) in tabs[first..].iter().zip(widths.iter()) {
            let attrs = if !tab.is_visible {
                &style.hidden
            } else if leaf_is_active {
                &style.active
            } else {
                &style.visible
            };
            cells.extend(tab_cells(tab, w, attrs, style));
            hits.push(StripHit {
                kind: StripHitKind::Tab(tab.pane_id),
                x,
                width: w,
            });
            if w >= 4 + marker_width(tab) {
                hits.push(StripHit {
                    kind: StripHitKind::Close(tab.pane_id),
                    x: x + w - 2,
                    width: 1,
                });
            }
            x += w;
        }

        let hidden_left = first > 0;
        let hidden_right = first + widths.len() < n;
        cells.resize(tabs_width, Cell::blank_with_attrs(style.background.clone()));
        if hidden_left {
            cells[0] = Cell::new('‹', style.hidden.clone());
        }
        if hidden_right {
            cells[tabs_width - 1] = Cell::new('›', style.hidden.clone());
        }
    }

    if spread {
        cells.resize(tabs_width, Cell::blank_with_attrs(style.background.clone()));
        let mut glyph = style.background.clone();
        if let Some(colour) = style.close {
            glyph.set_foreground(colour);
        }
        push_text(&mut cells, " ", &style.background);
        push_text(&mut cells, SPREAD_GLYPH, &glyph);
        hits.push(StripHit {
            kind: StripHitKind::Spread,
            x: tabs_width,
            width: SPREAD_WIDTH,
        });
    }

    cells.resize(width, Cell::blank_with_attrs(style.background.clone()));
    StripLayout {
        line: Line::from_cells(cells, SEQ_ZERO),
        hits,
    }
}

/// The tabs drawn on one strip, as (position in the stack, left x, width)
/// sorted by x. `items` are (pane id, left x, width) of the strip's tab hit
/// regions. A narrow strip draws only a window of its stack, so a tab's
/// place on screen is not its place in the stack; ids not in `stack` are
/// dropped, as a stale frame may still show a pane that has since moved.
/// None when none of them is in `stack`: the frame drew some other stack
/// there, and gives no place to drop into (rather than the start of it).
pub fn drawn_tabs(
    items: &[(PaneId, f32, f32)],
    stack: &[PaneId],
) -> Option<Vec<(usize, f32, f32)>> {
    let mut drawn: Vec<(usize, f32, f32)> = items
        .iter()
        .filter_map(|&(pane_id, x, width)| {
            stack
                .iter()
                .position(|&id| id == pane_id)
                .map(|index| (index, x, width))
        })
        .collect();
    if drawn.is_empty() {
        return None;
    }
    drawn.sort_by(|a, b| a.1.total_cmp(&b.1));
    Some(drawn)
}

/// The gap a tab dropped at `pointer_x` goes into, as (position in the
/// stack, x of the insertion line). `drawn` comes from `drawn_tabs`. The
/// pointer picks the gap before the first tab whose middle is to its right,
/// so each tab's halves belong to the gaps on either side of it.
pub fn drop_gap(drawn: &[(usize, f32, f32)], strip_left: f32, pointer_x: f32) -> (usize, f32) {
    for &(index, left, width) in drawn {
        if left + width / 2. > pointer_x {
            return (index, left);
        }
    }
    match drawn.last() {
        Some(&(index, left, width)) => (index + 1, left + width),
        None => (0, strip_left),
    }
}

/// The `index` to pass to `Mux::move_pane_to_stack` for a drop into `gap`,
/// or None if the drop would leave the pane where it is. `from` is the
/// dragged pane's position in the target stack, None if it comes from
/// another stack. `gap` counts the dragged pane, but `index` counts from
/// after the pane is taken out, so gaps past it shift down by one; the gaps
/// on either side of it are where it already is.
pub fn move_index_for_drop(from: Option<usize>, gap: usize) -> Option<usize> {
    match from {
        Some(i) if gap == i || gap == i + 1 => None,
        Some(i) if gap > i => Some(gap - 1),
        _ => Some(gap),
    }
}

/// Smallest width a tab is squeezed to before tabs start scrolling off.
const MIN_TAB: usize = 8;

/// Only hidden tabs with unseen output get the marker; a visible tab is
/// being looked at, so flagging it would be noise.
fn marker_width(tab: &StripTab) -> usize {
    if tab.unseen && !tab.is_visible {
        2
    } else {
        0
    }
}

/// " " + marker + title + " × " — the fixed parts are 4 cells.
fn natural_width(tab: &StripTab) -> usize {
    Graphemes::new(&tab.title)
        .map(grapheme_width)
        .sum::<usize>()
        + 4
        + marker_width(tab)
}

/// Columns that `push_text` writes for a grapheme: 2 for a wide one and 1
/// for anything else. Measuring with anything else (e.g.
/// `unicode_column_width`) disagrees for zero-width graphemes and control
/// chars, and that would push the trailing " × " out of its hit region.
/// Even `Cell::width` reports 0 for a zero-width grapheme of 8 bytes or
/// more, which it keeps on the heap with its raw width, so it is only
/// asked whether the grapheme is wide; that width is capped at 2.
fn grapheme_width(g: &str) -> usize {
    let w = Cell::new_grapheme(g, CellAttributes::default(), None).width();
    if w == 2 {
        2
    } else {
        1
    }
}

/// Append `s` grapheme by grapheme. A wide grapheme is followed by a blank
/// cell so that `Line` sees the same layout the terminal model produces.
fn push_text(cells: &mut Vec<Cell>, s: &str, attrs: &CellAttributes) {
    for g in Graphemes::new(s) {
        let cell = Cell::new_grapheme(g, attrs.clone(), None);
        let w = cell.width();
        cells.push(cell);
        if w == 2 {
            cells.push(Cell::blank_with_attrs(attrs.clone()));
        }
    }
}

/// Render one tab into exactly `w` cells.
fn tab_cells(tab: &StripTab, w: usize, attrs: &CellAttributes, style: &StripStyle) -> Vec<Cell> {
    let in_colour = |colour: ColorAttribute| {
        let mut attrs = attrs.clone();
        attrs.set_foreground(colour);
        attrs
    };
    let fixed = 4 + marker_width(tab);
    let mut cells = Vec::with_capacity(w);
    push_text(&mut cells, " ", attrs);
    if marker_width(tab) > 0 {
        push_text(&mut cells, "•", &in_colour(style.marker));
        push_text(&mut cells, " ", attrs);
    }

    // Titles are cut on grapheme boundaries by cell width, so a wide char
    // that does not fit is dropped whole and replaced by padding.
    let budget = w.saturating_sub(fixed);
    let mut used = 0;
    for g in Graphemes::new(&tab.title) {
        let gw = grapheme_width(g);
        if used + gw > budget {
            break;
        }
        push_text(&mut cells, g, attrs);
        used += gw;
    }
    for _ in used..budget {
        push_text(&mut cells, " ", attrs);
    }
    push_text(&mut cells, " ", attrs);
    match style.close {
        Some(colour) => push_text(&mut cells, "×", &in_colour(colour)),
        None => push_text(&mut cells, "×", attrs),
    }
    push_text(&mut cells, " ", attrs);

    // Only reachable when w < fixed; the fixed parts are all single-cell.
    cells.truncate(w);
    cells
}

#[cfg(test)]
mod test {
    use super::*;
    use termwiz::cell::unicode_column_width;
    use termwiz::color::AnsiColor;

    fn attrs(color: AnsiColor) -> CellAttributes {
        let mut a = CellAttributes::default();
        a.set_foreground(color);
        a
    }

    fn style() -> StripStyle {
        StripStyle {
            background: attrs(AnsiColor::Black),
            active: attrs(AnsiColor::Red),
            visible: attrs(AnsiColor::Green),
            hidden: attrs(AnsiColor::Blue),
            marker: AnsiColor::Yellow.into(),
            close: None,
        }
    }

    #[test]
    fn the_unseen_marker_has_its_own_colour() {
        let st = style();
        let s = layout_strip(
            &[tab(1, "ab", false, true), tab(2, "cd", true, false)],
            true,
            40,
            &st,
        );
        // " • ab ×  cd ×"
        let marker = s.line.get_cell(1).unwrap();
        assert_eq!(marker.str(), "•");
        assert_eq!(marker.attrs().foreground(), st.marker);
        // Its background, and the title after it, stay the hidden tab's.
        assert_eq!(marker.attrs().background(), st.hidden.background());
        let title = s.line.get_cell(3).unwrap();
        assert_eq!(title.str(), "a");
        assert_eq!(title.attrs().foreground(), st.hidden.foreground());
    }

    #[test]
    fn the_close_cross_takes_its_own_colour_when_given_one() {
        let tabs = [tab(1, "ab", false, false), tab(2, "cd", true, false)];
        let cross = |st: &StripStyle| {
            let s = layout_strip(&tabs, true, 40, st);
            cells(&s.line)
                .iter()
                .filter(|(_, text, _)| text == "×")
                .map(|(col, _, _)| s.line.get_cell(*col).unwrap().attrs().clone())
                .collect::<Vec<_>>()
        };
        // Left alone, it is drawn like the tab it closes.
        let st = style();
        let plain = cross(&st);
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[0].foreground(), st.hidden.foreground());
        assert_eq!(plain[1].foreground(), st.active.foreground());
        // Given a colour, every cross takes it, on its own tab's background.
        let st = StripStyle {
            close: Some(AnsiColor::Grey.into()),
            ..style()
        };
        let faint = cross(&st);
        assert_eq!(faint.len(), 2);
        for (attrs, tab_attrs) in faint.iter().zip([&st.hidden, &st.active]) {
            assert_eq!(attrs.foreground(), AnsiColor::Grey.into());
            assert_eq!(attrs.background(), tab_attrs.background());
        }
    }

    fn tab(id: PaneId, title: &str, visible: bool, unseen: bool) -> StripTab {
        StripTab {
            pane_id: id,
            title: title.to_string(),
            unseen,
            is_visible: visible,
        }
    }

    /// (column, text, width) of every visible cell.
    fn cells(line: &Line) -> Vec<(usize, String, usize)> {
        line.visible_cells()
            .map(|c| (c.cell_index(), c.str().to_string(), c.width()))
            .collect()
    }

    #[test]
    fn a_stack_of_several_gets_the_spread_button_at_the_right_end() {
        let st = style();
        let s = layout_strip(
            &[tab(1, "a", false, false), tab(2, "bb", true, false)],
            true,
            40,
            &st,
        );
        let spread: Vec<_> = s
            .hits
            .iter()
            .filter(|h| h.kind == StripHitKind::Spread)
            .collect();
        assert_eq!(spread.len(), 1);
        assert_eq!((spread[0].x, spread[0].width), (38, 2));
        assert_eq!(s.line.get_cell(38).unwrap().str(), " ");
        assert_eq!(s.line.get_cell(39).unwrap().str(), SPREAD_GLYPH);
        assert_eq!(s.line.len(), 40);
        // The tabs keep clear of it.
        assert!(s
            .hits
            .iter()
            .filter(|h| h.kind != StripHitKind::Spread)
            .all(|h| h.x + h.width <= 38));
    }

    #[test]
    fn the_spread_button_takes_the_close_colour_when_given_one() {
        let mut st = style();
        st.close = Some(AnsiColor::Fuchsia.into());
        let s = layout_strip(
            &[tab(1, "a", true, false), tab(2, "b", false, false)],
            true,
            20,
            &st,
        );
        let glyph = s.line.get_cell(19).unwrap();
        assert_eq!(glyph.str(), SPREAD_GLYPH);
        assert_eq!(glyph.attrs().foreground(), AnsiColor::Fuchsia.into());
        assert_eq!(glyph.attrs().background(), st.background.background());
    }

    #[test]
    fn no_spread_button_for_one_member_or_a_too_narrow_strip() {
        let one = layout_strip(&[tab(1, "a", true, false)], true, 40, &style());
        assert!(one.hits.iter().all(|h| h.kind != StripHitKind::Spread));
        let narrow = layout_strip(
            &[tab(1, "a", true, false), tab(2, "b", false, false)],
            true,
            SPREAD_WIDTH + MIN_TAB - 1,
            &style(),
        );
        assert!(narrow.hits.iter().all(|h| h.kind != StripHitKind::Spread));
        let just_wide_enough = layout_strip(
            &[tab(1, "a", true, false), tab(2, "b", false, false)],
            true,
            SPREAD_WIDTH + MIN_TAB,
            &style(),
        );
        assert!(just_wide_enough
            .hits
            .iter()
            .any(|h| h.kind == StripHitKind::Spread));
    }

    #[test]
    fn strip_lays_out_tabs_with_close_buttons() {
        let s = layout_strip(
            &[tab(1, "a", false, false), tab(2, "bb", true, false)],
            true,
            40,
            &style(),
        );
        assert_eq!(s.line.len(), 40);
        // The spread button takes the last two cells.
        assert_eq!(
            s.line.as_str(),
            format!("{:<39}{}", " a ×  bb ×", SPREAD_GLYPH)
        );
        assert_eq!(
            s.hits,
            vec![
                StripHit {
                    kind: StripHitKind::Tab(1),
                    x: 0,
                    width: 5
                },
                StripHit {
                    kind: StripHitKind::Close(1),
                    x: 3,
                    width: 1
                },
                StripHit {
                    kind: StripHitKind::Tab(2),
                    x: 5,
                    width: 6
                },
                StripHit {
                    kind: StripHitKind::Close(2),
                    x: 9,
                    width: 1
                },
                StripHit {
                    kind: StripHitKind::Spread,
                    x: 38,
                    width: 2
                },
            ]
        );
    }

    #[test]
    fn strip_marks_unseen_hidden_tabs_only() {
        let s = layout_strip(
            &[tab(1, "ab", false, true), tab(2, "cd", true, true)],
            true,
            40,
            &style(),
        );
        // Hidden unseen gets the marker; the visible one does not even
        // though it is flagged unseen.
        assert_eq!(
            s.line.as_str(),
            format!("{:<39}{}", " • ab ×  cd ×", SPREAD_GLYPH)
        );
    }

    #[test]
    fn strip_styles_visible_tab_by_leaf_focus() {
        let st = style();
        let tabs = [tab(1, "a", false, false), tab(2, "b", true, false)];
        for (active, expect) in [(true, &st.active), (false, &st.visible)] {
            let s = layout_strip(&tabs, active, 20, &st);
            let all = cells(&s.line);
            for (col, _, _) in &all {
                let cell = s.line.get_cell(*col).unwrap();
                let a = cell.attrs();
                if *col < 5 {
                    assert_eq!(a, &st.hidden, "col {col}");
                } else if *col < 10 {
                    assert_eq!(a, expect, "col {col} active={active}");
                } else {
                    assert_eq!(a, &st.background, "col {col}");
                }
            }
            // Make sure the loop above was not vacuous.
            assert_eq!(all.len(), 20);
        }
    }

    #[test]
    fn strip_truncates_wide_titles_by_cells() {
        let t = "中文中文中文";
        // 22 cells for the tabs, and 2 for the spread button.
        let s = layout_strip(
            &[tab(1, t, false, false), tab(2, t, true, false)],
            true,
            24,
            &style(),
        );
        assert_eq!(s.line.len(), 24);
        // Each tab is 11 cells: " " + 3 wide chars (6) + 1 pad + " × ".
        let expect_tab = " 中文中  × ";
        assert_eq!(unicode_column_width(expect_tab, None), 11);
        assert_eq!(
            s.line.as_str(),
            format!("{expect_tab}{expect_tab} {SPREAD_GLYPH}")
        );
        let all = cells(&s.line);
        // No wide cell may straddle a tab boundary or be cut: every
        // width-2 cell is followed by a skipped column.
        for (i, (col, text, w)) in all.iter().enumerate() {
            if *w == 2 {
                let next = all.get(i + 1).map(|n| n.0).unwrap_or(22);
                assert_eq!(next, col + 2, "wide cell {text:?} at {col}");
            }
        }
        // Column 7 is the padding space, column 8..11 is " × ".
        let c7 = s.line.get_cell(7).unwrap();
        assert_eq!(c7.str(), " ");
        assert_eq!(s.line.get_cell(9).unwrap().str(), "×");
        assert_eq!(s.line.get_cell(10).unwrap().str(), " ");
        assert_eq!(
            s.hits[0],
            StripHit {
                kind: StripHitKind::Tab(1),
                x: 0,
                width: 11
            }
        );
        assert_eq!(
            s.hits[1],
            StripHit {
                kind: StripHitKind::Close(1),
                x: 9,
                width: 1
            }
        );
        assert_eq!(
            s.hits[2],
            StripHit {
                kind: StripHitKind::Tab(2),
                x: 11,
                width: 11
            }
        );
        assert_eq!(
            s.hits[3],
            StripHit {
                kind: StripHitKind::Close(2),
                x: 20,
                width: 1
            }
        );
    }

    #[test]
    fn strip_narrow_keeps_visible_tab_with_markers() {
        let tabs: Vec<_> = (0..10)
            .map(|i| tab(i, &format!("t{i}"), i == 6, false))
            .collect();
        let s = layout_strip(&tabs, true, 30, &style());
        assert_eq!(s.line.len(), 30);
        // The spread button takes the last two cells, so the tabs have 28
        // and the right marker sits just before the button.
        assert_eq!(s.line.get_cell(0).unwrap().str(), "‹");
        assert_eq!(s.line.get_cell(27).unwrap().str(), "›");
        assert_eq!(s.line.get_cell(0).unwrap().attrs(), &style().hidden);
        assert_eq!(s.line.get_cell(27).unwrap().attrs(), &style().hidden);
        assert_eq!(s.line.get_cell(29).unwrap().str(), SPREAD_GLYPH);
        // 28 cells hold 3 tabs of MIN_TAB = 8. The window starts
        // (3 - 1) / 2 = 1 tab before the visible tab 6, so tab 6 is the
        // middle one, drawn with its own title.
        assert_eq!(s.line.as_str(), "‹t5   ×  t6   ×  t7   ×    › ◫");
        let tab_hits: Vec<_> = s
            .hits
            .iter()
            .filter(|h| matches!(h.kind, StripHitKind::Tab(_)))
            .map(|h| (h.kind, h.x, h.width))
            .collect();
        assert_eq!(
            tab_hits,
            vec![
                (StripHitKind::Tab(5), 0, 8),
                (StripHitKind::Tab(6), 8, 8),
                (StripHitKind::Tab(7), 16, 8),
            ]
        );
        for h in &s.hits {
            assert!(h.x + h.width <= 30, "{:?}", h);
        }
    }

    #[test]
    fn strip_ignores_zero_width_graphemes() {
        for title in [
            "a\u{200B}b",
            "a\u{200B}\u{200B}\u{200B}b",
            "a\tb",
            "\u{0301}ab",
            "a\u{200E}b",
            // One grapheme of 8 bytes, which Cell stores on the heap.
            "\u{0301}\u{0301}\u{0301}\u{0301}ab",
        ] {
            for width in [20, 12, 9] {
                let s = layout_strip(
                    &[tab(1, title, true, false), tab(2, "z", false, false)],
                    true,
                    width,
                    &style(),
                );
                assert_eq!(s.line.len(), width, "{:?}", title);
                let closes: Vec<_> = s
                    .hits
                    .iter()
                    .filter(|h| matches!(h.kind, StripHitKind::Close(_)))
                    .collect();
                assert!(!closes.is_empty(), "{:?}", title);
                for h in closes {
                    let c = s.line.get_cell(h.x).unwrap();
                    assert_eq!(c.str(), "×", "{:?} w={}", title, width);
                }
            }
        }
    }

    #[test]
    fn drop_gap_picks_the_gap_by_midpoints() {
        let drawn = [(0, 0.0, 50.0), (1, 50.0, 60.0), (2, 110.0, 70.0)];
        assert_eq!(drop_gap(&drawn, 0.0, 10.0), (0, 0.0));
        assert_eq!(drop_gap(&drawn, 0.0, 30.0), (1, 50.0));
        assert_eq!(drop_gap(&drawn, 0.0, 140.0), (2, 110.0));
        assert_eq!(drop_gap(&drawn, 0.0, 170.0), (3, 180.0));
        assert_eq!(drop_gap(&[], 40.0, 99.0), (0, 40.0));
    }

    #[test]
    fn drop_gap_uses_stack_indices_of_drawn_tabs() {
        // Narrow strip showing members 5..=7 of a longer stack.
        let drawn = [(5, 8.0, 80.0), (6, 88.0, 80.0), (7, 168.0, 80.0)];
        assert_eq!(drop_gap(&drawn, 0.0, 20.0), (5, 8.0));
        assert_eq!(drop_gap(&drawn, 0.0, 300.0), (8, 248.0));
    }

    #[test]
    fn move_index_for_drop_ignores_own_gaps() {
        assert_eq!(move_index_for_drop(Some(2), 2), None);
        assert_eq!(move_index_for_drop(Some(2), 3), None);
        assert_eq!(move_index_for_drop(Some(2), 0), Some(0));
        assert_eq!(move_index_for_drop(Some(0), 3), Some(2));
        assert_eq!(move_index_for_drop(None, 0), Some(0));
        assert_eq!(move_index_for_drop(None, 4), Some(4));
    }

    #[test]
    fn drawn_tabs_rejects_tabs_of_another_stack() {
        // A frame that drew some other stack here: nothing on screen says
        // where in this stack a drop would go.
        assert_eq!(
            drawn_tabs(&[(98, 8.0, 80.0), (99, 88.0, 80.0)], &[1, 2]),
            None
        );
        assert_eq!(drawn_tabs(&[], &[1, 2]), None);
    }

    #[test]
    fn drawn_tabs_maps_pane_ids_to_stack_positions() {
        let stack = [10, 11, 12, 13, 14, 15, 16, 17];
        // Out of x order, and with a tab (99) that is not in this stack.
        let items = [
            (16, 88.0, 80.0),
            (15, 8.0, 80.0),
            (17, 168.0, 80.0),
            (99, 0.0, 5.0),
        ];
        assert_eq!(
            drawn_tabs(&items, &stack),
            Some(vec![(5, 8.0, 80.0), (6, 88.0, 80.0), (7, 168.0, 80.0)])
        );
    }

    #[test]
    fn strip_degenerate_inputs_do_not_panic() {
        let s = layout_strip(&[], true, 10, &style());
        assert_eq!(s.line.len(), 10);
        assert!(s.hits.is_empty());
        let s = layout_strip(&[tab(1, "a", true, false)], true, 0, &style());
        assert_eq!(s.line.len(), 0);
        assert!(s.hits.is_empty());
        for w in 1..8 {
            let s = layout_strip(
                &[tab(1, "abc", false, false), tab(2, "d", true, false)],
                true,
                w,
                &style(),
            );
            assert_eq!(s.line.len(), w);
            for h in &s.hits {
                assert!(h.x + h.width <= w);
            }
        }
    }
}
