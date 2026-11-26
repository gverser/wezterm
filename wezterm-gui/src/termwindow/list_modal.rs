//! A dialog listing things to pick one of and act on, such as the command
//! templates: rows of a name and a dimmed detail, buttons for what can be
//! done, and a close button.
//!
//! `ListState` is the model and has no rendering in it, so that it can be
//! tested; `ListModal` draws it and wires it to the keyboard and the mouse.

use wezterm_term::{KeyCode, KeyModifiers};
use window::color::LinearRgba;

#[derive(Debug, Clone, PartialEq)]
pub struct ListRow {
    pub label: String,
    pub detail: String,
}

/// What an action needs of the selection; it is off without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    Nothing,
    /// A selected row, which it acts on.
    Selection,
    /// A selected row with one above it, e.g. to move it up.
    RowAbove,
    /// A selected row with one below it.
    RowBelow,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListAction {
    pub label: String,
    pub needs: Needs,
    /// The key that does it, besides its button, held with `mods`.
    pub key: Option<KeyCode>,
    pub mods: KeyModifiers,
}

impl ListAction {
    pub fn new(label: &str, needs: Needs, key: Option<KeyCode>) -> Self {
        Self {
            label: label.to_string(),
            needs,
            key,
            mods: KeyModifiers::NONE,
        }
    }

    /// Its key is pressed with `mods` held.
    pub fn with_mods(self, mods: KeyModifiers) -> Self {
        Self { mods, ..self }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListState {
    pub title: String,
    pub rows: Vec<ListRow>,
    pub selected: Option<usize>,
    /// The first row shown, when there are more than fit.
    pub scroll: usize,
    /// Shown in place of the rows while there are none.
    pub empty: String,
    pub actions: Vec<ListAction>,
    /// The close button's label.
    pub close: String,
    /// The line of keys under the buttons.
    pub hint: String,
}

/// How many rows the list shows at once.
pub const LIST_CAPACITY: usize = 10;

/// What a key did to a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKey {
    Moved,
    Action(usize),
    Close,
}

impl ListState {
    /// A list with `selected`, or failing that its first row, selected.
    pub fn new(
        title: &str,
        rows: Vec<ListRow>,
        selected: Option<usize>,
        empty: &str,
        actions: Vec<ListAction>,
    ) -> Self {
        let mut state = Self {
            title: title.to_string(),
            rows,
            selected: None,
            scroll: 0,
            empty: empty.to_string(),
            actions,
            close: "关闭".to_string(),
            hint: String::new(),
        };
        if !state.rows.is_empty() {
            let last = state.rows.len() - 1;
            state.select(selected.unwrap_or(0).min(last));
        }
        state
    }

    /// Select row `i`, scrolling it into view.
    pub fn select(&mut self, i: usize) {
        if i >= self.rows.len() {
            return;
        }
        self.selected = Some(i);
        if i < self.scroll {
            self.scroll = i;
        } else if i >= self.scroll + LIST_CAPACITY {
            self.scroll = i + 1 - LIST_CAPACITY;
        }
    }

    /// Move the selection down (`delta > 0`) or up, stopping at the ends.
    pub fn step(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() as isize - 1;
        let at = self.selected.map_or(0, |i| i as isize + delta);
        self.select(at.clamp(0, last) as usize);
    }

    /// Scroll by `delta` rows, keeping within the list.
    pub fn scroll_by(&mut self, delta: isize) {
        let most = self.rows.len().saturating_sub(LIST_CAPACITY) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, most) as usize;
    }

    /// The rows shown, as indices.
    pub fn visible(&self) -> std::ops::Range<usize> {
        crate::sessions::visible_range(self.rows.len(), self.scroll, LIST_CAPACITY)
    }

    pub fn action_enabled(&self, n: usize) -> bool {
        let Some(action) = self.actions.get(n) else {
            return false;
        };
        match (action.needs, self.selected) {
            (Needs::Nothing, _) => true,
            (_, None) => false,
            (Needs::Selection, Some(_)) => true,
            (Needs::RowAbove, Some(i)) => i > 0,
            (Needs::RowBelow, Some(i)) => i + 1 < self.rows.len(),
        }
    }

    /// What `key` does: None when it does nothing.
    pub fn key(&mut self, key: &KeyCode, mods: KeyModifiers) -> Option<ListKey> {
        // An action's own key comes first: Alt+↑ is not ↑.
        if let Some(n) = self
            .actions
            .iter()
            .position(|a| a.key.as_ref() == Some(key) && a.mods == mods)
        {
            return self.action_enabled(n).then_some(ListKey::Action(n));
        }
        if mods != KeyModifiers::NONE {
            return None;
        }
        match key {
            KeyCode::UpArrow => {
                self.step(-1);
                Some(ListKey::Moved)
            }
            KeyCode::DownArrow => {
                self.step(1);
                Some(ListKey::Moved)
            }
            KeyCode::Escape => Some(ListKey::Close),
            _ => None,
        }
    }
}

/// `text` cut to `cells` cells, ending in "…" when something was cut.
pub fn clip_cells(text: &str, cells: usize) -> String {
    use termwiz::cell::unicode_column_width;
    if unicode_column_width(text, None) <= cells {
        return text.to_string();
    }
    if cells == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = unicode_column_width(c.encode_utf8(&mut [0; 4]), None);
        if used + w + 1 > cells {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

use crate::termwindow::box_model::*;
use crate::termwindow::form::{dialog_button, layout_card, ButtonKind, CARD_ZINDEX};
use crate::termwindow::modal::Modal;
use crate::termwindow::theme::palette;
use crate::termwindow::{UIItem, UIItemType};
use crate::utilsprites::RenderMetrics;
use crate::TermWindow;
use ::window::{MouseEventKind as WMEK, MousePress, WindowOps};
use config::Dimension;
use std::cell::{Ref, RefCell};
use termwiz::cell::unicode_column_width;
use wezterm_term::MouseEvent;

/// What a `UIItemType::ModalItem(n)` index refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Row(usize),
    Action(usize),
    Close,
    /// The rest of the card, where a wheel scrolls the list.
    Card,
}

type ActionFn = Box<dyn Fn(usize, Option<usize>, &mut TermWindow)>;

pub struct ListModal {
    state: RefCell<ListState>,
    element: RefCell<Option<Vec<ComputedElement>>>,
    targets: RefCell<Vec<Target>>,
    on_action: ActionFn,
    on_close: Box<dyn Fn(&mut TermWindow)>,
}

impl ListModal {
    pub fn new(state: ListState) -> Self {
        Self {
            state: RefCell::new(state),
            element: RefCell::new(None),
            targets: RefCell::new(vec![]),
            on_action: Box::new(|_, _, _| {}),
            on_close: Box::new(|_| {}),
        }
    }

    /// Called with (action, selected row) when an action is chosen. The
    /// list stays up; the callback may put something else in its place.
    pub fn on_action(
        mut self,
        f: impl Fn(usize, Option<usize>, &mut TermWindow) + 'static,
    ) -> Self {
        self.on_action = Box::new(f);
        self
    }

    /// Called when the list is closed with Esc or its close button.
    pub fn on_close(mut self, f: impl Fn(&mut TermWindow) + 'static) -> Self {
        self.on_close = Box::new(f);
        self
    }

    fn changed(&self, term_window: &mut TermWindow) {
        self.element.borrow_mut().take();
        if let Some(window) = term_window.window.as_ref() {
            window.invalidate();
        }
    }

    fn close(&self, term_window: &mut TermWindow) {
        term_window.cancel_modal();
        (self.on_close)(term_window);
    }

    fn act(&self, n: usize, term_window: &mut TermWindow) {
        let (enabled, selected) = {
            let state = self.state.borrow();
            (state.action_enabled(n), state.selected)
        };
        if enabled {
            (self.on_action)(n, selected, term_window);
        }
    }

    fn compute(&self, term_window: &mut TermWindow) -> anyhow::Result<Vec<ComputedElement>> {
        use crate::termwindow::theme::{fill, lin, px, rounded};
        let font = term_window.fonts.default_font()?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());
        let cell_w = metrics.cell_size.width as f32;
        let dims = term_window.dimensions;
        let dpi = dims.dpi as f32;
        let text = lin(palette::TEXT);

        let state = self.state.borrow();
        let mut targets = vec![];
        let mut tag = |t: Target| {
            targets.push(t);
            UIItemType::ModalItem(targets.len() - 1)
        };

        let total = ((dims.pixel_width as f32 / cell_w) as usize).saturating_sub(4);
        let width_cells = 72.min(total).max(24);
        // The card's padding takes a cell each side, a row's another.
        let row_cells = width_cells.saturating_sub(4);
        let label_cells = state
            .rows
            .iter()
            .map(|r| unicode_column_width(&r.label, None))
            .max()
            .unwrap_or(0)
            .min(row_cells / 3)
            + 2;
        let detail_cells = row_cells.saturating_sub(label_cells);

        let colored = |content: String, color: LinearRgba| {
            Element::new(&font, ElementContent::Text(content)).colors(ElementColors {
                border: BorderColor::default(),
                bg: InheritableColor::Inherited,
                text: color.into(),
            })
        };
        let block = |children: Vec<Element>| {
            Element::new(&font, ElementContent::Children(children))
                .display(DisplayType::Block)
                .min_width(Some(Dimension::Percent(1.)))
                .margin(BoxDimension {
                    left: Dimension::Cells(0.),
                    right: Dimension::Cells(0.),
                    top: Dimension::Cells(0.),
                    bottom: Dimension::Cells(0.15),
                })
        };

        let mut rows = vec![];
        rows.push(block(vec![colored(
            state.title.clone(),
            lin(palette::TEXT_STRONG),
        )]));
        rows.push(block(vec![colored(String::new(), text)]));

        // The list, in a well; always LIST_CAPACITY rows tall, so that the
        // buttons don't jump about as rows come and go.
        let mut lines = vec![];
        if state.rows.is_empty() {
            lines.push(
                colored(state.empty.clone(), lin(palette::TEXT_FAINT))
                    .display(DisplayType::Block)
                    .padding(BoxDimension {
                        left: Dimension::Cells(0.5),
                        right: Dimension::Cells(0.5),
                        top: Dimension::Cells(0.15),
                        bottom: Dimension::Cells(0.15),
                    }),
            );
        }
        for i in state.visible() {
            let row = &state.rows[i];
            let selected = state.selected == Some(i);
            let (bg, label_color, detail_color) = if selected {
                (
                    lin(palette::MENU_HOVER),
                    lin(palette::WHITE),
                    lin(palette::WHITE),
                )
            } else {
                (
                    lin(palette::PANEL),
                    lin(palette::TEXT_STRONG),
                    lin(palette::TEXT_MUTED),
                )
            };
            let label = colored(clip_cells(&row.label, label_cells - 2), label_color)
                .min_width(Some(Dimension::Cells(label_cells as f32)));
            let detail = colored(clip_cells(&row.detail, detail_cells), detail_color);
            lines.push(
                Element::new(&font, ElementContent::Children(vec![label, detail]))
                    .display(DisplayType::Block)
                    .padding(BoxDimension {
                        left: Dimension::Cells(0.5),
                        right: Dimension::Cells(0.5),
                        top: Dimension::Cells(0.15),
                        bottom: Dimension::Cells(0.15),
                    })
                    .border_corners(Some(rounded(px(dpi, 5.))))
                    .colors(fill(bg, label_color))
                    .min_width(Some(Dimension::Percent(1.)))
                    .item_type(tag(Target::Row(i))),
            );
        }
        let line_h = metrics.cell_size.height as f32 * 1.3;
        let one = px(dpi, 1.).max(1.).floor();
        let well = Element::new(&font, ElementContent::Children(lines))
            .display(DisplayType::Block)
            .padding(BoxDimension::new(Dimension::Pixels(px(dpi, 3.))))
            .border_corners(Some(rounded(px(dpi, 5.))))
            .colors(fill(lin(palette::PANEL), text))
            .min_width(Some(Dimension::Percent(1.)))
            .min_height(Some(Dimension::Pixels(line_h * LIST_CAPACITY as f32)));
        rows.push(
            block(vec![Element::new(
                &font,
                ElementContent::Children(vec![well]),
            )
            .display(DisplayType::Block)
            .padding(BoxDimension::new(Dimension::Pixels(one)))
            .border_corners(Some(rounded(px(dpi, 6.))))
            .colors(fill(lin(palette::CARD_EDGE), text))
            .min_width(Some(Dimension::Percent(1.)))])
            .margin(BoxDimension {
                left: Dimension::Cells(0.),
                right: Dimension::Cells(0.),
                top: Dimension::Cells(0.),
                bottom: Dimension::Cells(0.5),
            }),
        );

        let mut buttons = vec![];
        for (n, action) in state.actions.iter().enumerate() {
            let enabled = state.action_enabled(n);
            let mut b = dialog_button(&font, dpi, &action.label, ButtonKind::Plain, enabled);
            if enabled {
                b = b.item_type(tag(Target::Action(n)));
            }
            buttons.push(b);
        }
        buttons.push(
            dialog_button(&font, dpi, &state.close, ButtonKind::Plain, true)
                .item_type(tag(Target::Close)),
        );
        rows.push(block(buttons));
        rows.push(block(vec![colored(
            state.hint.clone(),
            lin(palette::TEXT_HINT),
        )]));

        let card_item = tag(Target::Card);
        drop(state);
        *self.targets.borrow_mut() = targets;

        let computed = layout_card(
            term_window,
            &font,
            &metrics,
            rows,
            width_cells as f32 * cell_w,
            card_item,
        )?;
        let mut all = term_window.theme_shadow(computed.bounds, px(dpi, 8.), CARD_ZINDEX)?;
        all.push(computed);
        Ok(all)
    }
}

impl Modal for ListModal {
    fn mouse_event(&self, _event: MouseEvent, _term_window: &mut TermWindow) -> anyhow::Result<()> {
        // Clicks arrive through `ui_item_event` instead, in window pixels.
        Ok(())
    }

    fn key_down(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        term_window: &mut TermWindow,
    ) -> anyhow::Result<bool> {
        let what = self.state.borrow_mut().key(&key, mods);
        match what {
            Some(ListKey::Moved) => self.changed(term_window),
            Some(ListKey::Action(n)) => self.act(n, term_window),
            Some(ListKey::Close) => self.close(term_window),
            None => {}
        }
        // Nothing typed here is for the terminal underneath.
        Ok(true)
    }

    fn computed_element(
        &self,
        term_window: &mut TermWindow,
    ) -> anyhow::Result<Ref<'_, [ComputedElement]>> {
        if self.element.borrow().is_none() {
            let computed = self.compute(term_window)?;
            self.element.borrow_mut().replace(computed);
        }
        Ok(Ref::map(self.element.borrow(), |v| {
            v.as_ref().unwrap().as_slice()
        }))
    }

    fn reconfigure(&self, _term_window: &mut TermWindow) {
        self.element.borrow_mut().take();
    }

    fn insert_text(&self, _text: &str, _term_window: &mut TermWindow) -> bool {
        true
    }

    fn ui_item_event(
        &self,
        index: usize,
        _item: &UIItem,
        event: &::window::MouseEvent,
        term_window: &mut TermWindow,
    ) -> bool {
        let target = self.targets.borrow().get(index).copied();
        match (&event.kind, target) {
            (WMEK::VertWheel(amount), Some(_)) => {
                // A notch up is positive; the list moves three rows a notch.
                let rows = if *amount > 0 { -3 } else { 3 };
                self.state.borrow_mut().scroll_by(rows);
                self.changed(term_window);
            }
            (WMEK::Press(MousePress::Left), Some(Target::Row(i))) => {
                let streak = term_window
                    .last_mouse_click
                    .as_ref()
                    .map_or(1, |click| click.streak);
                self.state.borrow_mut().select(i);
                self.changed(term_window);
                // A double click does what Enter does.
                if streak >= 2 {
                    let enter = self
                        .state
                        .borrow()
                        .actions
                        .iter()
                        .position(|a| a.key == Some(KeyCode::Enter));
                    if let Some(n) = enter {
                        self.act(n, term_window);
                    }
                }
            }
            (WMEK::Press(MousePress::Left), Some(Target::Action(n))) => self.act(n, term_window),
            (WMEK::Press(MousePress::Left), Some(Target::Close)) => self.close(term_window),
            _ => {}
        }
        false
    }

    fn captures_mouse(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const NONE: KeyModifiers = KeyModifiers::NONE;

    fn rows(n: usize) -> Vec<ListRow> {
        (0..n)
            .map(|i| ListRow {
                label: format!("模板{i}"),
                detail: format!("echo {i}"),
            })
            .collect()
    }

    fn list(n: usize) -> ListState {
        ListState::new(
            "命令模板",
            rows(n),
            None,
            "还没有模板",
            vec![
                ListAction::new("新建", Needs::Nothing, Some(KeyCode::Insert)),
                ListAction::new("编辑", Needs::Selection, Some(KeyCode::Enter)),
                ListAction::new("删除", Needs::Selection, Some(KeyCode::Delete)),
                ListAction::new("上移", Needs::RowAbove, Some(KeyCode::UpArrow))
                    .with_mods(KeyModifiers::ALT),
                ListAction::new("下移", Needs::RowBelow, Some(KeyCode::DownArrow))
                    .with_mods(KeyModifiers::ALT),
            ],
        )
    }

    #[test]
    fn a_new_list_selects_its_first_row_or_the_one_asked_for() {
        assert_eq!(list(3).selected, Some(0));
        assert_eq!(list(0).selected, None);
        let l = ListState::new("t", rows(3), Some(2), "", vec![]);
        assert_eq!(l.selected, Some(2));
        // Asked for one past the end, e.g. after deleting the last row.
        let l = ListState::new("t", rows(3), Some(3), "", vec![]);
        assert_eq!(l.selected, Some(2));
    }

    #[test]
    fn arrows_stop_at_the_ends() {
        let mut l = list(3);
        l.step(-1);
        assert_eq!(l.selected, Some(0));
        l.step(1);
        l.step(1);
        l.step(1);
        assert_eq!(l.selected, Some(2));
        let mut empty = list(0);
        empty.step(1);
        assert_eq!(empty.selected, None);
    }

    #[test]
    fn the_selection_is_kept_in_view() {
        let mut l = list(25);
        assert_eq!(l.visible(), 0..LIST_CAPACITY);
        l.select(12);
        assert_eq!(l.visible(), 3..13);
        l.select(1);
        assert_eq!(l.visible(), 1..11);
        let l = ListState::new("t", rows(25), Some(24), "", vec![]);
        assert_eq!(l.visible(), 15..25);
        assert_eq!(list(3).visible(), 0..3);
    }

    #[test]
    fn scrolling_stays_within_the_list() {
        let mut l = list(25);
        l.scroll_by(100);
        assert_eq!(l.visible(), 15..25);
        l.scroll_by(-3);
        assert_eq!(l.visible(), 12..22);
        l.scroll_by(-100);
        assert_eq!(l.visible(), 0..10);
        // Scrolling leaves the selection where it was.
        assert_eq!(l.selected, Some(0));
    }

    #[test]
    fn actions_on_a_row_are_off_without_one() {
        let l = list(0);
        assert!(l.action_enabled(0));
        assert!(!l.action_enabled(1));
        assert!(!l.action_enabled(2));
        assert!(!l.action_enabled(9));
        let l = list(1);
        assert!(l.action_enabled(1));
    }

    #[test]
    fn keys() {
        let mut l = list(3);
        assert_eq!(l.key(&KeyCode::DownArrow, NONE), Some(ListKey::Moved));
        assert_eq!(l.selected, Some(1));
        assert_eq!(l.key(&KeyCode::UpArrow, NONE), Some(ListKey::Moved));
        assert_eq!(l.selected, Some(0));
        assert_eq!(l.key(&KeyCode::Enter, NONE), Some(ListKey::Action(1)));
        assert_eq!(l.key(&KeyCode::Delete, NONE), Some(ListKey::Action(2)));
        assert_eq!(l.key(&KeyCode::Insert, NONE), Some(ListKey::Action(0)));
        assert_eq!(l.key(&KeyCode::Escape, NONE), Some(ListKey::Close));
        assert_eq!(l.key(&KeyCode::Char('x'), NONE), None);
        // An action that is off does nothing.
        let mut empty = list(0);
        assert_eq!(empty.key(&KeyCode::Enter, NONE), None);
        assert_eq!(empty.key(&KeyCode::Insert, NONE), Some(ListKey::Action(0)));
    }

    #[test]
    fn moving_a_row_is_off_at_its_end() {
        let mut l = list(3);
        assert!(!l.action_enabled(3), "the first row can't go up");
        assert!(l.action_enabled(4));
        l.select(1);
        assert!(l.action_enabled(3));
        assert!(l.action_enabled(4));
        l.select(2);
        assert!(l.action_enabled(3));
        assert!(!l.action_enabled(4), "the last row can't go down");
        assert!(!list(0).action_enabled(3));
        assert!(!list(0).action_enabled(4));
        assert!(!list(1).action_enabled(3));
        assert!(!list(1).action_enabled(4));
    }

    #[test]
    fn a_key_held_with_a_modifier_does_its_action() {
        let alt = KeyModifiers::ALT;
        let mut l = list(3);
        l.select(1);
        assert_eq!(l.key(&KeyCode::UpArrow, alt), Some(ListKey::Action(3)));
        assert_eq!(l.key(&KeyCode::DownArrow, alt), Some(ListKey::Action(4)));
        assert_eq!(l.selected, Some(1), "the action moves it, not the key");
        // Without the modifier the arrows still move the selection.
        assert_eq!(l.key(&KeyCode::UpArrow, NONE), Some(ListKey::Moved));
        assert_eq!(l.selected, Some(0));
        // At the top, up does nothing, and isn't taken for a plain arrow.
        assert_eq!(l.key(&KeyCode::UpArrow, alt), None);
        assert_eq!(l.selected, Some(0));
        // Nor is a plain key taken for one held with a modifier.
        assert_eq!(l.key(&KeyCode::Enter, alt), None);
    }

    #[test]
    fn clipping_marks_what_was_cut() {
        assert_eq!(clip_cells("abc", 5), "abc");
        assert_eq!(clip_cells("abcdef", 5), "abcd…");
        // A CJK character is two cells and is not split.
        assert_eq!(clip_cells("中文字符", 5), "中文…");
        assert_eq!(clip_cells("abc", 0), "");
    }
}
