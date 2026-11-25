//! The cursor and selection of a one-line text field, shared by the form
//! dialogs and the sidebar's fields: moving and selecting with the keyboard
//! and the mouse, editing over a selection, and the clipboard keys.
//!
//! Nothing here touches the clipboard or a window; it says what to draw and
//! what to put on the clipboard, so that the rules can be tested without
//! one.

use crate::termwindow::box_model::{
    BorderColor, BoxDimension, Element, ElementColors, ElementContent, InheritableColor,
};
use crate::termwindow::theme::{fill, lin, palette, px};
use config::Dimension;
use std::ops::Range;
use std::rc::Rc;
use wezterm_font::LoadedFont;
use wezterm_term::{KeyCode, KeyModifiers};
use window::color::LinearRgba;

/// Where the cursor is in a field's text, and where the selection started if
/// there is one. Positions count chars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Caret {
    pub pos: usize,
    /// The other end of the selection; the selection is empty when this is
    /// None or equal to `pos`.
    pub anchor: Option<usize>,
}

/// What a key did to a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// The cursor or the selection moved; the text is as it was.
    Moved,
    /// The text changed.
    Edited,
    /// Put this on the clipboard; the text is as it was.
    Copy(String),
    /// This was cut out of the text and goes on the clipboard.
    Cut(String),
    /// Paste the clipboard at the cursor.
    Paste,
    /// A key of the field's that had nothing to do: copying with nothing
    /// selected, or out of a password.
    Nothing,
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn byte_offset(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map(|(i, _)| i)
        .unwrap_or(text.len())
}

fn char_slice(text: &str, range: Range<usize>) -> &str {
    &text[byte_offset(text, range.start)..byte_offset(text, range.end)]
}

impl Caret {
    pub fn at(pos: usize) -> Self {
        Self { pos, anchor: None }
    }

    pub fn at_end(text: &str) -> Self {
        Self::at(char_len(text))
    }

    /// Everything selected, the cursor at the end.
    pub fn all(text: &str) -> Self {
        Self {
            pos: char_len(text),
            anchor: Some(0),
        }
    }

    /// The selected chars, if any.
    pub fn selection(&self) -> Option<Range<usize>> {
        match self.anchor {
            Some(anchor) if anchor != self.pos => Some(anchor.min(self.pos)..anchor.max(self.pos)),
            _ => None,
        }
    }

    pub fn selected<'a>(&self, text: &'a str) -> Option<&'a str> {
        self.selection()
            .map(|range| char_slice(text, self.clamp_range(text, range)))
    }

    fn clamp_range(&self, text: &str, range: Range<usize>) -> Range<usize> {
        let len = char_len(text);
        range.start.min(len)..range.end.min(len)
    }

    /// Back inside `text`, after it was changed from outside.
    pub fn clamp(&mut self, text: &str) {
        let len = char_len(text);
        self.pos = self.pos.min(len);
        self.anchor = self.anchor.map(|a| a.min(len));
    }

    /// Remove the selection from `text`, leaving the cursor where it was.
    fn take_selection(&mut self, text: &mut String) -> Option<String> {
        self.clamp(text);
        let range = self.selection()?;
        let bytes = byte_offset(text, range.start)..byte_offset(text, range.end);
        let taken = text[bytes.clone()].to_string();
        text.replace_range(bytes, "");
        *self = Self::at(range.start);
        Some(taken)
    }

    /// Type or paste `s` over the selection, or at the cursor.
    pub fn insert(&mut self, text: &mut String, s: &str) {
        self.take_selection(text);
        self.clamp(text);
        text.insert_str(byte_offset(text, self.pos), s);
        *self = Self::at(self.pos + char_len(s));
    }

    /// Delete the selection, or the char before the cursor. False if there
    /// was nothing to delete.
    pub fn backspace(&mut self, text: &mut String) -> bool {
        if self.take_selection(text).is_some() {
            return true;
        }
        if self.pos == 0 {
            return false;
        }
        text.remove(byte_offset(text, self.pos - 1));
        *self = Self::at(self.pos - 1);
        true
    }

    /// Delete the selection, or the char after the cursor. False if there
    /// was nothing to delete.
    pub fn delete(&mut self, text: &mut String) -> bool {
        if self.take_selection(text).is_some() {
            return true;
        }
        if self.pos >= char_len(text) {
            return false;
        }
        text.remove(byte_offset(text, self.pos));
        *self = Self::at(self.pos);
        true
    }

    pub fn cut(&mut self, text: &mut String) -> Option<String> {
        self.take_selection(text)
    }

    pub fn select_all(&mut self, text: &str) {
        *self = Self::all(text);
    }

    /// Put the cursor at `pos`: where a click landed, or a drag has got to.
    /// `extend` keeps the other end of the selection where it is, or starts
    /// one at the old cursor.
    pub fn move_to(&mut self, text: &str, pos: usize, extend: bool) {
        let pos = pos.min(char_len(text));
        if extend {
            self.anchor.get_or_insert(self.pos);
            self.pos = pos;
        } else {
            *self = Self::at(pos);
        }
    }

    /// Left arrow. Without `extend` a selection collapses to its start
    /// rather than the cursor moving.
    pub fn left(&mut self, text: &str, extend: bool) {
        match (extend, self.selection()) {
            (false, Some(range)) => *self = Self::at(range.start),
            _ => self.move_to(text, self.pos.saturating_sub(1), extend),
        }
    }

    /// Right arrow. Without `extend` a selection collapses to its end.
    pub fn right(&mut self, text: &str, extend: bool) {
        match (extend, self.selection()) {
            (false, Some(range)) => *self = Self::at(range.end.min(char_len(text))),
            _ => self.move_to(text, self.pos + 1, extend),
        }
    }

    pub fn home(&mut self, text: &str, extend: bool) {
        self.move_to(text, 0, extend);
    }

    pub fn end(&mut self, text: &str, extend: bool) {
        self.move_to(text, char_len(text), extend);
    }
}

/// The keys every text field shares: moving and selecting, deleting, and
/// the clipboard. None for any other key, which is the field's own business:
/// typing, Enter, Esc, Tab.
///
/// A `secret` field -- a password -- can be pasted into but not copied or
/// cut from; those keys do nothing in it.
pub fn edit_key(
    caret: &mut Caret,
    text: &mut String,
    key: &KeyCode,
    mods: KeyModifiers,
    secret: bool,
) -> Option<Edit> {
    caret.clamp(text);
    let plain = mods == KeyModifiers::NONE;
    let shift = mods == KeyModifiers::SHIFT;
    let moving = plain || shift;
    let ctrl = mods.contains(KeyModifiers::CTRL);
    let edit = match key {
        KeyCode::LeftArrow if moving => {
            caret.left(text, shift);
            Edit::Moved
        }
        KeyCode::RightArrow if moving => {
            caret.right(text, shift);
            Edit::Moved
        }
        KeyCode::Home if moving => {
            caret.home(text, shift);
            Edit::Moved
        }
        KeyCode::End if moving => {
            caret.end(text, shift);
            Edit::Moved
        }
        KeyCode::Backspace => match caret.backspace(text) {
            true => Edit::Edited,
            false => Edit::Nothing,
        },
        KeyCode::Delete => match caret.delete(text) {
            true => Edit::Edited,
            false => Edit::Nothing,
        },
        KeyCode::Char('a' | 'A') if ctrl => {
            caret.select_all(text);
            Edit::Moved
        }
        KeyCode::Char('c' | 'C') if ctrl => match caret.selected(text) {
            Some(s) if !secret => Edit::Copy(s.to_string()),
            _ => Edit::Nothing,
        },
        KeyCode::Char('x' | 'X') if ctrl => match secret {
            true => Edit::Nothing,
            false => caret.cut(text).map_or(Edit::Nothing, Edit::Cut),
        },
        KeyCode::Char('v' | 'V') if ctrl => Edit::Paste,
        _ => return None,
    };
    Some(edit)
}

/// The cursor position a click `x` pixels from the start of a text of `len`
/// chars lands on: the boundary between chars nearest to it.
///
/// `span(n)` is where boundary `n` is drawn, from its left to its right: one
/// point, except where the cursor is drawn, which takes room of its own.
/// Spans move right as `n` grows.
pub fn pos_at_x(len: usize, x: f32, mut span: impl FnMut(usize) -> (f32, f32)) -> usize {
    if len == 0 || x <= span(0).1 {
        return 0;
    }
    if x >= span(len).0 {
        return len;
    }
    // The first boundary reaching x.
    let (mut lo, mut hi) = (1, len);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if span(mid).1 < x {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if x - span(lo - 1).1 < span(lo).0 - x {
        lo - 1
    } else {
        lo
    }
}

/// A run of a field as drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Text(String),
    Selected(String),
    /// The IME's uncommitted text, then the cursor: a line between chars
    /// that takes no room of its own, so that the text stays where it is as
    /// the cursor moves -- under the pointer, while dragging.
    Cursor(String),
}

impl Segment {
    pub fn text(&self) -> &str {
        match self {
            Self::Text(s) | Self::Selected(s) | Self::Cursor(s) => s,
        }
    }
}

/// A field as it is drawn: its text, the cursor and selection when it has
/// the keyboard, and which part shows when it is too long for its box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldView {
    /// The text as shown: one char for each char of the value, so that a
    /// password shows as dots.
    pub shown: String,
    /// None when the field doesn't have the keyboard: then there is no
    /// cursor and nothing is drawn selected.
    pub caret: Option<Caret>,
    /// Uncommitted IME text, drawn at the cursor.
    pub composing: String,
    /// The chars of `shown` that are drawn; what is cut off either side
    /// shows as an ellipsis.
    pub window: Range<usize>,
}

const ELLIPSIS: &str = "…";

impl FieldView {
    pub fn new(shown: &str, caret: Option<Caret>, composing: &str) -> Self {
        let len = char_len(shown);
        Self {
            shown: shown.to_string(),
            caret: caret.map(|mut c| {
                c.clamp(shown);
                c
            }),
            composing: composing.to_string(),
            window: 0..len,
        }
    }

    pub fn len(&self) -> usize {
        char_len(&self.shown)
    }

    fn cursor_at(&self) -> Option<usize> {
        self.caret
            .map(|c| c.pos)
            .filter(|pos| self.window.contains(pos) || *pos == self.window.end)
    }

    /// The runs to draw, in order.
    pub fn segments(&self) -> Vec<Segment> {
        let selection = self.caret.and_then(|c| c.selection());
        let cursor = self.cursor_at();
        let mut segments = vec![];
        let mut push = |segment: Segment| match (segments.last_mut(), &segment) {
            (Some(Segment::Text(a)), Segment::Text(b))
            | (Some(Segment::Selected(a)), Segment::Selected(b)) => a.push_str(b),
            _ => segments.push(segment),
        };
        if self.window.start > 0 {
            push(Segment::Text(ELLIPSIS.to_string()));
        }
        for (i, c) in self.shown.chars().enumerate() {
            if !self.window.contains(&i) {
                continue;
            }
            if cursor == Some(i) {
                push(Segment::Cursor(self.composing.clone()));
            }
            let c = c.to_string();
            match &selection {
                Some(range) if range.contains(&i) => push(Segment::Selected(c)),
                _ => push(Segment::Text(c)),
            }
        }
        if cursor == Some(self.window.end) {
            push(Segment::Cursor(self.composing.clone()));
        }
        if self.window.end < self.len() {
            push(Segment::Text(ELLIPSIS.to_string()));
        }
        segments
    }

    /// Everything drawn, as one string.
    pub fn display(&self) -> String {
        self.segments().iter().map(Segment::text).collect()
    }

    /// What is drawn before the boundary ahead of char `n`: its width is how
    /// far into the field that boundary is.
    pub fn prefix(&self, n: usize) -> String {
        let n = n.clamp(self.window.start, self.window.end);
        let mut out = String::new();
        if self.window.start > 0 {
            out.push_str(ELLIPSIS);
        }
        let cursor = self.cursor_at();
        for (i, c) in self.shown.chars().enumerate() {
            if i >= n {
                break;
            }
            if i < self.window.start {
                continue;
            }
            if cursor == Some(i) {
                out.push_str(&self.composing);
            }
            out.push(c);
        }
        out
    }

    /// The cursor position a click `x` pixels into the drawn text lands on,
    /// with `width` measuring drawn text.
    pub fn pos_at_x(&self, x: f32, mut width: impl FnMut(&str) -> f32) -> usize {
        let start = self.window.start;
        let len = self.window.end - start;
        let cursor = self.cursor_at();
        start
            + pos_at_x(len, x, |n| {
                let mut prefix = self.prefix(start + n);
                let left = width(&prefix);
                if cursor == Some(start + n) {
                    prefix.push_str(&self.composing);
                    (left, width(&prefix))
                } else {
                    (left, left)
                }
            })
    }

    /// Choose which part of the text shows when all of it is wider than
    /// `room`: the end, as a path is read, while the cursor is in it; the
    /// start while the cursor is in that; otherwise what leads up to the
    /// cursor, as when typing there. The cursor always shows.
    pub fn fit(&mut self, room: f32, mut width: impl FnMut(&str) -> f32) {
        let len = self.len();
        self.window = 0..len;
        if len == 0 || width(&self.display()) <= room {
            return;
        }
        let start = self.least_start(len, room, &mut width);
        let pos = match self.caret {
            Some(c) if c.pos < start => c.pos,
            _ => {
                self.window = start..len;
                return;
            }
        };
        // The most of the start that fits.
        let (mut lo, mut hi) = (0, len - 1);
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            self.window = 0..mid;
            if width(&self.display()) <= room {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if pos <= lo {
            self.window = 0..lo;
            return;
        }
        let start = self.least_start(pos, room, &mut width);
        self.window = start..pos;
    }

    /// The least start of a window ending at `end` that fits in `room`;
    /// `end` itself if none does.
    fn least_start(&mut self, end: usize, room: f32, width: &mut impl FnMut(&str) -> f32) -> usize {
        let (mut lo, mut hi) = (0, end);
        while lo < hi {
            let mid = (lo + hi) / 2;
            self.window = mid..end;
            if width(&self.display()) <= room {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    }
}

/// How wide the cursor line is drawn: the room it takes beside the text.
pub fn cursor_width(dpi: f32) -> f32 {
    px(dpi, 1.5).round().max(1.)
}

/// The runs of a field as elements, to go inside the element that draws the
/// field's box: the selection in the selection colours, the rest in the
/// box's text colour over the box's own background. Only a focused field
/// has a cursor, and a focused field's text is TEXT_STRONG, as the cursor is.
pub fn segment_elements(font: &Rc<LoadedFont>, segments: Vec<Segment>, dpi: f32) -> Vec<Element> {
    // No background of their own: a square one would cover the box's
    // rounded corners.
    let plain = |text: &str| {
        Element::new(font, ElementContent::Text(text.to_string())).colors(ElementColors {
            border: BorderColor::default(),
            bg: LinearRgba::TRANSPARENT.into(),
            text: InheritableColor::Inherited,
        })
    };
    let mut runs = vec![];
    for segment in segments {
        match segment {
            Segment::Text(text) => runs.push(plain(&text)),
            Segment::Selected(text) => runs.push(
                Element::new(font, ElementContent::Text(text))
                    .colors(fill(lin(palette::SELECTION), lin(palette::TEXT_STRONG))),
            ),
            Segment::Cursor(composing) => {
                if !composing.is_empty() {
                    runs.push(plain(&composing));
                }
                // An empty run is a line high; its left border is the
                // cursor. (A right border would be drawn as wide as the
                // left one, which is none.)
                let width = cursor_width(dpi);
                runs.push(
                    plain("")
                        .border(BoxDimension {
                            left: Dimension::Pixels(width),
                            right: Dimension::Pixels(0.),
                            top: Dimension::Pixels(0.),
                            bottom: Dimension::Pixels(0.),
                        })
                        .colors(ElementColors {
                            border: BorderColor {
                                left: lin(palette::TEXT_STRONG),
                                ..BorderColor::default()
                            },
                            bg: LinearRgba::TRANSPARENT.into(),
                            text: InheritableColor::Inherited,
                        }),
                );
            }
        }
    }
    if runs.is_empty() {
        // A box with no children has no height; one with an empty run is a
        // line high, as a box of text is.
        runs.push(plain(""));
    }
    runs
}

#[cfg(test)]
mod test {
    use super::*;

    fn key(caret: &mut Caret, text: &mut String, key: KeyCode, mods: KeyModifiers) -> Option<Edit> {
        edit_key(caret, text, &key, mods, false)
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
    const CTRL: KeyModifiers = KeyModifiers::CTRL;

    #[test]
    fn shift_arrows_select_from_where_the_cursor_was() {
        let mut text = "hello".to_string();
        let mut caret = Caret::at_end(&text);
        key(&mut caret, &mut text, KeyCode::LeftArrow, SHIFT);
        key(&mut caret, &mut text, KeyCode::LeftArrow, SHIFT);
        assert_eq!(caret.selection(), Some(3..5));
        assert_eq!(caret.selected(&text), Some("lo"));
        // Back past where it started: now the other side of it.
        for _ in 0..4 {
            key(&mut caret, &mut text, KeyCode::RightArrow, SHIFT);
        }
        assert_eq!(caret.selection(), None, "can't go past the end");
        key(&mut caret, &mut text, KeyCode::Home, SHIFT);
        assert_eq!(caret.selected(&text), Some("hello"));
        key(&mut caret, &mut text, KeyCode::End, SHIFT);
        assert_eq!(caret.selection(), None, "back where it started");
    }

    #[test]
    fn an_arrow_without_shift_collapses_the_selection_to_its_side() {
        let mut text = "hello".to_string();
        let mut caret = Caret {
            pos: 1,
            anchor: Some(4),
        };
        key(&mut caret, &mut text, KeyCode::RightArrow, NONE);
        assert_eq!(caret, Caret::at(4));
        caret = Caret {
            pos: 4,
            anchor: Some(1),
        };
        key(&mut caret, &mut text, KeyCode::LeftArrow, NONE);
        assert_eq!(caret, Caret::at(1));
        caret = Caret {
            pos: 4,
            anchor: Some(1),
        };
        key(&mut caret, &mut text, KeyCode::Home, NONE);
        assert_eq!(caret, Caret::at(0));
    }

    #[test]
    fn typing_replaces_the_selection() {
        let mut text = "中文名字".to_string();
        let mut caret = Caret {
            pos: 1,
            anchor: Some(3),
        };
        caret.insert(&mut text, "abc");
        assert_eq!(text, "中abc字");
        assert_eq!(caret, Caret::at(4));
    }

    #[test]
    fn backspace_and_delete_take_the_selection_first() {
        let mut text = "abcdef".to_string();
        let mut caret = Caret {
            pos: 4,
            anchor: Some(2),
        };
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Backspace, NONE),
            Some(Edit::Edited)
        );
        assert_eq!((text.as_str(), caret), ("abef", Caret::at(2)));
        caret = Caret {
            pos: 0,
            anchor: Some(1),
        };
        key(&mut caret, &mut text, KeyCode::Delete, NONE);
        assert_eq!((text.as_str(), caret), ("bef", Caret::at(0)));
        // Without a selection, one char either side.
        key(&mut caret, &mut text, KeyCode::Delete, NONE);
        assert_eq!(text, "ef");
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Backspace, NONE),
            Some(Edit::Nothing),
            "nothing before the cursor"
        );
    }

    #[test]
    fn ctrl_a_then_ctrl_c_copies_everything_and_leaves_it() {
        let mut text = "10.0.0.5".to_string();
        let mut caret = Caret::at(3);
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Char('a'), CTRL),
            Some(Edit::Moved)
        );
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Char('c'), CTRL),
            Some(Edit::Copy("10.0.0.5".to_string()))
        );
        assert_eq!(text, "10.0.0.5");
        // Shift held as well, as for the terminal's copy key.
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Char('C'), CTRL | SHIFT),
            Some(Edit::Copy("10.0.0.5".to_string()))
        );
    }

    #[test]
    fn ctrl_x_cuts_the_selection() {
        let mut text = "root@host".to_string();
        let mut caret = Caret {
            pos: 0,
            anchor: Some(5),
        };
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Char('x'), CTRL),
            Some(Edit::Cut("root@".to_string()))
        );
        assert_eq!((text.as_str(), caret), ("host", Caret::at(0)));
    }

    #[test]
    fn copying_or_cutting_nothing_does_nothing() {
        let mut text = "abc".to_string();
        let mut caret = Caret::at(1);
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Char('c'), CTRL),
            Some(Edit::Nothing)
        );
        assert_eq!(
            key(&mut caret, &mut text, KeyCode::Char('x'), CTRL),
            Some(Edit::Nothing)
        );
        assert_eq!(text, "abc");
    }

    #[test]
    fn a_password_can_be_pasted_into_but_not_copied_or_cut() {
        let mut text = "secret".to_string();
        let mut caret = Caret::all(&text);
        let mut secret_key =
            |k: KeyCode| edit_key(&mut caret, &mut text, &k, KeyModifiers::CTRL, true);
        assert_eq!(secret_key(KeyCode::Char('c')), Some(Edit::Nothing));
        assert_eq!(secret_key(KeyCode::Char('x')), Some(Edit::Nothing));
        assert_eq!(secret_key(KeyCode::Char('v')), Some(Edit::Paste));
        assert_eq!(text, "secret", "cutting it didn't take it out either");
        assert_eq!(caret, Caret::all("secret"), "and it is still selected");
    }

    #[test]
    fn other_keys_are_left_to_the_field() {
        let mut text = "abc".to_string();
        let mut caret = Caret::at(1);
        for (k, m) in [
            (KeyCode::Enter, NONE),
            (KeyCode::Escape, NONE),
            (KeyCode::Tab, NONE),
            (KeyCode::Char('q'), NONE),
            (KeyCode::Char('u'), CTRL),
            (KeyCode::LeftArrow, CTRL),
        ] {
            assert_eq!(
                key(&mut caret, &mut text, k.clone(), m),
                None,
                "{k:?} {m:?}"
            );
        }
        assert_eq!((text.as_str(), caret), ("abc", Caret::at(1)));
    }

    #[test]
    fn a_drag_keeps_the_end_it_started_from() {
        let text = "abcdef";
        let mut caret = Caret::at(5);
        caret.move_to(text, 2, false);
        caret.move_to(text, 4, true);
        caret.move_to(text, 1, true);
        assert_eq!(caret.selection(), Some(1..2));
        caret.move_to(text, 99, true);
        assert_eq!(caret.selection(), Some(2..6), "clamped to the end");
    }

    #[test]
    fn a_caret_left_past_a_shortened_text_is_pulled_back() {
        let mut text = "abcdef".to_string();
        let mut caret = Caret::all(&text);
        text.truncate(2);
        assert_eq!(caret.selected(&text), Some("ab"));
        caret.insert(&mut text, "x");
        assert_eq!(text, "x");
    }

    /// ASCII ten pixels wide, anything else seventeen: a CJK glyph from a
    /// fallback font is not two cells.
    fn width(s: &str) -> f32 {
        s.chars()
            .map(|c| if c.is_ascii() { 10. } else { 17. })
            .sum()
    }

    #[test]
    fn a_click_lands_on_the_nearest_boundary() {
        let text = "ab中文";
        let w = |n: usize| {
            let x = width(&text.chars().take(n).collect::<String>());
            (x, x)
        };
        // Boundaries at 0, 10, 20, 37, 54.
        assert_eq!(pos_at_x(4, 4., w), 0);
        assert_eq!(pos_at_x(4, 6., w), 1);
        assert_eq!(pos_at_x(4, 28., w), 2);
        assert_eq!(pos_at_x(4, 29., w), 3);
        assert_eq!(pos_at_x(4, 50., w), 4);
        assert_eq!(pos_at_x(4, -5., w), 0);
        assert_eq!(pos_at_x(4, 500., w), 4);
        assert_eq!(pos_at_x(0, 30., |_| (0., 0.)), 0);
    }

    #[test]
    fn segments_mark_the_selection_and_put_the_cursor_at_the_caret() {
        let caret = Caret {
            pos: 3,
            anchor: Some(1),
        };
        let view = FieldView::new("abcde", Some(caret), "");
        assert_eq!(
            view.segments(),
            vec![
                Segment::Text("a".into()),
                Segment::Selected("bc".into()),
                Segment::Cursor(String::new()),
                Segment::Text("de".into()),
            ]
        );
        let caret = Caret {
            pos: 1,
            anchor: Some(5),
        };
        let view = FieldView::new("abcde", Some(caret), "拼");
        assert_eq!(
            view.segments(),
            vec![
                Segment::Text("a".into()),
                Segment::Cursor("拼".into()),
                Segment::Selected("bcde".into()),
            ]
        );
    }

    #[test]
    fn a_field_without_the_keyboard_draws_no_cursor_or_selection() {
        let view = FieldView::new("abc", None, "");
        assert_eq!(view.segments(), vec![Segment::Text("abc".into())]);
        assert_eq!(view.display(), "abc");
    }

    #[test]
    fn the_cursor_takes_no_room_so_text_stays_put_as_it_moves() {
        let w = |s: &str| s.chars().count() as f32 * 10.;
        for pos in 0..=4 {
            let view = FieldView::new("abcd", Some(Caret::at(pos)), "");
            assert_eq!(view.display(), "abcd");
            assert_eq!(view.pos_at_x(16., w), 2, "caret at {}", pos);
            assert_eq!(view.pos_at_x(33., w), 3, "caret at {}", pos);
        }
    }

    #[test]
    fn a_click_past_text_being_composed_allows_for_it() {
        // a b [x y] c d: what the IME is composing takes room before c.
        let view = FieldView::new("abcd", Some(Caret::at(2)), "xy");
        assert_eq!(view.prefix(2), "ab");
        assert_eq!(view.prefix(3), "abxyc");
        let w = |s: &str| s.chars().count() as f32 * 10.;
        // b from 10 to 20, xy from 20 to 40, c from 40 to 50.
        assert_eq!(view.pos_at_x(14., w), 1);
        assert_eq!(view.pos_at_x(16., w), 2, "the right half of b");
        assert_eq!(view.pos_at_x(30., w), 2, "on what is composed");
        assert_eq!(view.pos_at_x(43., w), 2, "the left half of c");
        assert_eq!(view.pos_at_x(46., w), 3);
        assert_eq!(view.pos_at_x(59., w), 4);
    }

    #[test]
    fn a_long_path_shows_its_end_while_the_cursor_is_there() {
        let mut view = FieldView::new("/home/user/projects", Some(Caret::at(19)), "");
        let w = |s: &str| s.chars().count() as f32;
        view.fit(10., w);
        assert_eq!(view.window, 10..19);
        assert_eq!(view.display(), "…/projects");
        // A click maps into the part that shows.
        assert_eq!(view.pos_at_x(1., w), 10);
        assert_eq!(view.pos_at_x(3., w), 12);
    }

    #[test]
    fn a_long_path_shows_its_start_when_the_cursor_is_there() {
        let mut view = FieldView::new("/home/user/projects", Some(Caret::at(0)), "");
        let w = |s: &str| s.chars().count() as f32;
        view.fit(10., w);
        assert_eq!(view.window, 0..9);
        assert_eq!(view.display(), "/home/use…");
        assert_eq!(view.pos_at_x(9.5, w), 9, "the ellipsis is past the end");
    }

    #[test]
    fn a_long_text_keeps_the_cursor_in_sight_between_its_ends() {
        let text = "abcdefghijklmnopqrstuvwxyz0123";
        let w = |s: &str| s.chars().count() as f32;
        // Neither the end (21..30) nor the start (0..9) has char 15 in it:
        // what shows is what leads up to the cursor, as when typing there.
        let mut view = FieldView::new(text, Some(Caret::at(15)), "");
        view.fit(10., w);
        assert_eq!(view.window, 7..15);
        assert_eq!(view.display(), "…hijklmno…");
        assert!(view.segments().contains(&Segment::Cursor(String::new())));
        // What is being composed there shows too.
        let mut view = FieldView::new(text, Some(Caret::at(15)), "拼");
        view.fit(10., w);
        assert_eq!(view.window, 8..15);
        assert_eq!(view.display(), "…ijklmno拼…");
    }

    #[test]
    fn a_long_text_shows_its_start_while_the_cursor_is_at_the_edge_of_it() {
        let mut view = FieldView::new("abcdefghijklmnopqrstuvwxyz0123", Some(Caret::at(9)), "");
        view.fit(10., |s| s.chars().count() as f32);
        assert_eq!(view.window, 0..9);
        assert!(view.segments().contains(&Segment::Cursor(String::new())));
    }

    #[test]
    fn a_field_that_fits_is_shown_whole() {
        let mut view = FieldView::new("short", None, "");
        view.fit(100., |s| s.chars().count() as f32);
        assert_eq!(view.window, 0..5);
    }
}
