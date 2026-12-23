//! Text field used for every form input (single line) and for the query editor (multi line).

use std::ops::Range;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    Role, ScrollHandle, ShapedLine, SharedString, Style, TextAlign, TextRun, TextStyle, UTF16Selection,
    UnderlineStyle, Window, actions, div, fill, point, prelude::*, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::complete::Suggestion;
use crate::secondary;
use crate::syntax::{Syntax, Token, tokenize};
use crate::theme;

actions!(
    text,
    [
        Backspace, Delete, DeleteWord, Left, Right, Up, Down, WordLeft, WordRight, Home, End,
        DocStart, DocEnd, SelectLeft, SelectRight, SelectUp, SelectDown, SelectWordLeft,
        SelectWordRight, SelectHome, SelectEnd, SelectAll, Copy, Cut, Paste, Undo, Redo, Enter,
        Submit, Cancel, Tab, BackTab, Complete
    ]
);

const CONTEXT: Option<&str> = Some("TextField");

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, CONTEXT),
        KeyBinding::new("shift-backspace", Backspace, CONTEXT),
        KeyBinding::new("delete", Delete, CONTEXT),
        KeyBinding::new("left", Left, CONTEXT),
        KeyBinding::new("right", Right, CONTEXT),
        KeyBinding::new("up", Up, CONTEXT),
        KeyBinding::new("down", Down, CONTEXT),
        KeyBinding::new("home", Home, CONTEXT),
        KeyBinding::new("end", End, CONTEXT),
        KeyBinding::new("shift-left", SelectLeft, CONTEXT),
        KeyBinding::new("shift-right", SelectRight, CONTEXT),
        KeyBinding::new("shift-up", SelectUp, CONTEXT),
        KeyBinding::new("shift-down", SelectDown, CONTEXT),
        KeyBinding::new("shift-home", SelectHome, CONTEXT),
        KeyBinding::new("shift-end", SelectEnd, CONTEXT),
        KeyBinding::new(secondary!("home"), DocStart, CONTEXT),
        KeyBinding::new(secondary!("end"), DocEnd, CONTEXT),
        KeyBinding::new(secondary!("a"), SelectAll, CONTEXT),
        KeyBinding::new(secondary!("c"), Copy, CONTEXT),
        KeyBinding::new(secondary!("x"), Cut, CONTEXT),
        KeyBinding::new(secondary!("v"), Paste, CONTEXT),
        KeyBinding::new(secondary!("z"), Undo, CONTEXT),
        KeyBinding::new(secondary!("shift-z"), Redo, CONTEXT),
        KeyBinding::new("enter", Enter, CONTEXT),
        KeyBinding::new(secondary!("enter"), Submit, CONTEXT),
        KeyBinding::new("escape", Cancel, CONTEXT),
        KeyBinding::new("ctrl-space", Complete, CONTEXT),
        KeyBinding::new("tab", Tab, CONTEXT),
        KeyBinding::new("shift-tab", BackTab, CONTEXT),
    ]);
    // Word movement uses alt on macOS and ctrl elsewhere.
    macro_rules! word {
        ($keys:literal) => {
            if cfg!(target_os = "macos") { concat!("alt-", $keys) } else { concat!("ctrl-", $keys) }
        };
    }
    cx.bind_keys([
        KeyBinding::new(word!("left"), WordLeft, CONTEXT),
        KeyBinding::new(word!("right"), WordRight, CONTEXT),
        KeyBinding::new(word!("shift-left"), SelectWordLeft, CONTEXT),
        KeyBinding::new(word!("shift-right"), SelectWordRight, CONTEXT),
        KeyBinding::new(word!("backspace"), DeleteWord, CONTEXT),
    ]);
}

pub enum TextEvent {
    Changed,
    /// Enter in a single-line field, ctrl/cmd-enter in a multi-line one.
    Submit,
    Cancel,
    /// Suggestions are wanted. Only in a code editor.
    Complete,
}

/// Suggestions for the word that starts at `start`.
struct Menu {
    start: usize,
    items: Vec<Suggestion>,
    selected: usize,
}

/// A line on the screen. A long line of text takes more than one if the field wraps.
#[derive(Clone, Copy)]
struct Row {
    start: usize,
    /// In characters.
    indent: usize,
}

struct Snapshot {
    content: String,
    selection: Range<usize>,
}

pub struct TextField {
    focus: FocusHandle,
    content: String,
    placeholder: SharedString,
    multiline: bool,
    masked: bool,
    read_only: bool,
    /// Decides the colors. None is plain text.
    syntax: Option<Syntax>,
    /// Marked as wrong.
    problem: Option<Range<usize>>,
    tokens: Vec<(Range<usize>, Token)>,
    line_starts: Vec<usize>,
    wrap: bool,
    rows: Vec<Row>,
    /// Characters that fit next to each other, and the width of one.
    columns: usize,
    advance: Pixels,
    selection: Range<usize>,
    reversed: bool,
    marked: Option<Range<usize>>,
    goal_x: Option<Pixels>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// End of the last typed character, so a run of typing undoes as one step.
    typing_at: Option<usize>,
    selecting: bool,
    scroll: ScrollHandle,
    scroll_x: Pixels,
    reveal: bool,
    menu: Option<Menu>,
    /// Font of the last frame. Between frames the window only knows its default font.
    /// Its color is not used, as the theme can have changed since.
    style: Option<TextStyle>,
    bounds: Option<Bounds<Pixels>>,
    line_height: Pixels,
}

impl EventEmitter<TextEvent> for TextField {}

impl TextField {
    fn build(multiline: bool, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle().tab_stop(true),
            content: String::new(),
            placeholder: placeholder.into(),
            multiline,
            masked: false,
            read_only: false,
            syntax: None,
            problem: None,
            tokens: vec![],
            line_starts: vec![0],
            wrap: false,
            rows: vec![Row { start: 0, indent: 0 }],
            columns: usize::MAX,
            advance: px(0.),
            selection: 0..0,
            reversed: false,
            marked: None,
            goal_x: None,
            undo: vec![],
            redo: vec![],
            typing_at: None,
            selecting: false,
            scroll: ScrollHandle::new(),
            scroll_x: px(0.),
            reveal: false,
            menu: None,
            style: None,
            bounds: None,
            line_height: px(20.),
        }
    }

    pub fn line(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::build(false, placeholder, cx)
    }

    pub fn password(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self { masked: true, ..Self::build(false, placeholder, cx) }
    }

    pub fn area(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::build(true, placeholder, cx)
    }

    pub fn code(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self { syntax: Some(Syntax::Sql), wrap: true, ..Self::build(true, placeholder, cx) }
    }

    pub fn set_syntax(&mut self, syntax: Option<Syntax>, cx: &mut Context<Self>) {
        if self.syntax != syntax {
            self.syntax = syntax;
            self.reindex();
            cx.notify();
        }
    }

    /// Underlines what is at `at`, or before it if there is nothing to see there.
    pub fn set_problem(&mut self, at: Option<usize>, cx: &mut Context<Self>) {
        self.problem = at.and_then(|at| {
            let rest = self.content.get(at..)?;
            let end = at + rest.chars().next().map_or(0, char::len_utf8);
            let seen = self.content[..end].trim_end();
            let last = seen.chars().next_back()?;
            Some(seen.len() - last.len_utf8()..seen.len())
        });
        cx.notify();
    }

    /// Replaces the whole text as if it was typed, so it can be undone.
    pub fn replace(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        self.splice(0..self.content.len(), text);
        self.changed(window, cx);
    }

    /// Replaces a range with a version that differs only in spaces, and keeps the cursor in its place.
    pub fn respace(&mut self, range: Range<usize>, text: &str, window: &Window, cx: &mut Context<Self>) {
        let seen = |c: &char| !c.is_whitespace();
        let cursor = self.cursor().clamp(range.start, range.end);
        let before = self.content[range.start..cursor].chars().filter(seen).count();
        let selected = !self.selection.is_empty();
        self.splice(range.clone(), text);
        let end = range.start + text.len();
        // Behind the same character as before.
        let place = before.checked_sub(1).and_then(|last| text.char_indices().filter(|(_, c)| seen(c)).nth(last));
        let place = place.map_or(range.start, |(ix, c)| range.start + ix + c.len_utf8());
        self.selection = if selected { range.start..end } else { place..place };
        self.changed(window, cx);
    }

    pub fn selection(&self) -> Range<usize> {
        self.selection.clone()
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn selected_text(&self) -> &str {
        &self.content[self.selection.clone()]
    }

    pub fn cursor(&self) -> usize {
        if self.reversed { self.selection.start } else { self.selection.end }
    }

    /// Replaces the whole text and clears undo history. Does not emit `Changed`.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.content = text.into();
        if !self.multiline {
            self.content = self.content.replace(['\n', '\r'], " ");
        }
        self.selection = self.content.len()..self.content.len();
        self.reversed = false;
        self.marked = None;
        self.undo.clear();
        self.redo.clear();
        self.typing_at = None;
        self.menu = None;
        self.reindex();
        cx.notify();
    }

    /// A single character was just typed at the cursor.
    pub fn typing(&self) -> bool {
        self.typing_at == Some(self.cursor())
    }

    pub fn suggesting(&self) -> bool {
        self.menu.is_some()
    }

    /// Shows `items` for the text between `start` and the cursor. None closes the list.
    pub fn suggest(&mut self, start: usize, items: Vec<Suggestion>, cx: &mut Context<Self>) {
        self.menu = (!items.is_empty()).then_some(Menu { start, items, selected: 0 });
        cx.notify();
    }

    /// Writes the selected suggestion. False if there is none, or if it is already there.
    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(mut menu) = self.menu.take() else { return false };
        cx.notify();
        let item = menu.items.swap_remove(menu.selected);
        let written = menu.start..self.cursor();
        if self.content[written.clone()].eq_ignore_ascii_case(&item.insert) {
            return false;
        }
        self.selection = written;
        self.reversed = false;
        self.insert(&item.insert, window, cx);
        true
    }

    /// Moves through the suggestions. False if there are none.
    fn pick(&mut self, back: bool, cx: &mut Context<Self>) -> bool {
        let Some(menu) = &mut self.menu else { return false };
        let count = menu.items.len();
        menu.selected = (menu.selected + if back { count - 1 } else { 1 }) % count;
        cx.notify();
        true
    }

    /// Shows the start of the text, after `set_text`.
    pub fn scroll_to_start(&mut self) {
        self.selection = 0..0;
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    pub fn select_everything(&mut self, cx: &mut Context<Self>) {
        self.selection = 0..self.content.len();
        self.reversed = false;
        cx.notify();
    }

    fn reindex(&mut self) {
        // Its place is wrong now. Whoever set it checks again.
        self.problem = None;
        self.line_starts = std::iter::once(0)
            .chain(self.content.match_indices('\n').map(|(ix, _)| ix + 1))
            .collect();
        self.rows = rows(&self.content, &self.line_starts, self.columns);
        self.tokens = self.syntax.map(|syntax| tokenize(syntax, &self.content)).unwrap_or_default();
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot { content: self.content.clone(), selection: self.selection.clone() }
    }

    fn restore(&mut self, snapshot: Snapshot, window: &Window, cx: &mut Context<Self>) {
        self.content = snapshot.content;
        self.selection = snapshot.selection;
        self.reversed = false;
        self.marked = None;
        self.typing_at = None;
        self.reindex();
        self.changed(window, cx);
    }

    fn changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.reveal = true;
        self.goal_x = None;
        window.notify_text_input_changed(&self.focus);
        cx.emit(TextEvent::Changed);
        cx.notify();
    }

    fn splice(&mut self, range: Range<usize>, text: &str) {
        let typed = text.chars().count() == 1 && text != "\n" && range.is_empty();
        if !(typed && self.typing_at == Some(range.start)) {
            // shortcut: undo stores whole-text snapshots, switch to diffs if scripts reach megabytes.
            self.undo.push(self.snapshot());
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.content.replace_range(range.clone(), text);
        let end = range.start + text.len();
        self.typing_at = typed.then_some(end);
        self.selection = end..end;
        self.reversed = false;
        self.reindex();
    }

    fn insert(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(None, text, window, cx);
    }

    fn move_to(&mut self, offset: usize, extend: bool, window: &Window, cx: &mut Context<Self>) {
        if extend {
            if self.reversed {
                self.selection.start = offset;
            } else {
                self.selection.end = offset;
            }
            if self.selection.end < self.selection.start {
                self.reversed = !self.reversed;
                self.selection = self.selection.end..self.selection.start;
            }
        } else {
            self.selection = offset..offset;
            self.reversed = false;
        }
        self.reveal = true;
        self.goal_x = None;
        self.typing_at = None;
        self.menu = None;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn prev_grapheme(&self, offset: usize) -> usize {
        self.content[..offset].grapheme_indices(true).next_back().map_or(0, |(ix, _)| ix)
    }

    fn next_grapheme(&self, offset: usize) -> usize {
        self.content[offset..].graphemes(true).next().map_or(offset, |g| offset + g.len())
    }

    fn prev_word(&self, offset: usize) -> usize {
        self.content[..offset]
            .split_word_bound_indices()
            .rfind(|(_, word)| !word.trim().is_empty())
            .map_or(0, |(ix, _)| ix)
    }

    fn next_word(&self, offset: usize) -> usize {
        self.content[offset..]
            .split_word_bound_indices()
            .find(|(_, word)| !word.trim().is_empty())
            .map_or(self.content.len(), |(ix, word)| offset + ix + word.len())
    }

    fn line_of(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|start| *start <= offset) - 1
    }

    fn line_range(&self, line: usize) -> Range<usize> {
        let start = self.line_starts[line];
        let end = self.line_starts.get(line + 1).map_or(self.content.len(), |next| next - 1);
        start..end
    }

    fn row_of(&self, offset: usize) -> usize {
        self.rows.partition_point(|row| row.start <= offset) - 1
    }

    fn wraps_after(&self, row: usize) -> bool {
        self.rows.get(row + 1).is_some_and(|next| self.content.as_bytes()[next.start - 1] != b'\n')
    }

    fn row_range(&self, row: usize) -> Range<usize> {
        let next = self.rows.get(row + 1).map(|next| next.start);
        let end = next.map_or(self.content.len(), |next| next - !self.wraps_after(row) as usize);
        self.rows[row].start..end
    }

    /// The last place of the cursor in a row. The end of a wrapped row is the start of the next one.
    fn row_end(&self, row: usize) -> usize {
        let range = self.row_range(row);
        if self.wraps_after(row) { self.prev_grapheme(range.end).max(range.start) } else { range.end }
    }

    fn indent(&self, row: usize) -> Pixels {
        self.advance * self.rows[row].indent as f32
    }

    fn fit(&mut self, width: Pixels, advance: Pixels) {
        // Room for the cursor behind the last character.
        let columns = (((width - px(6.)) / advance).max(0.) as usize).max(8);
        self.advance = advance;
        if self.columns != columns {
            self.columns = columns;
            self.rows = rows(&self.content, &self.line_starts, columns);
        }
    }

    /// What is drawn for a row. Masked text swaps every character for a bullet.
    fn display_row(&self, row: usize) -> String {
        let text = &self.content[self.row_range(row)];
        if self.masked { "•".repeat(text.chars().count()) } else { text.to_string() }
    }

    fn to_display(&self, row: usize, offset: usize) -> usize {
        let start = self.rows[row].start;
        if self.masked {
            self.content[start..offset].chars().count() * '•'.len_utf8()
        } else {
            offset - start
        }
    }

    fn from_display(&self, row: usize, display: usize) -> usize {
        let range = self.row_range(row);
        if self.masked {
            let text = &self.content[range.clone()];
            let chars = display / '•'.len_utf8();
            range.start + text.char_indices().nth(chars).map_or(text.len(), |(ix, _)| ix)
        } else {
            (range.start + display).min(self.row_end(row))
        }
    }

    fn shape(&self, row: usize, window: &Window) -> ShapedLine {
        let style = self.style.clone().unwrap_or_else(|| window.text_style());
        let text = self.display_row(row);
        let line_below = |color, wavy| UnderlineStyle { color: Some(color), thickness: px(1.), wavy };
        let run = |len: usize, color: gpui::Hsla, underline: Option<UnderlineStyle>| TextRun {
            len,
            font: style.font(),
            color,
            background_color: None,
            underline,
            strikethrough: None,
        };
        let mut runs = vec![];
        if self.masked {
            runs.push(run(text.len(), theme::text(), None));
        } else {
            let range = self.row_range(row);
            let mut cuts = vec![range.start, range.end];
            let first = self.tokens.partition_point(|(r, _)| r.end <= range.start);
            let tokens: Vec<_> =
                self.tokens[first..].iter().take_while(|(r, _)| r.start < range.end).collect();
            for bounds in tokens.iter().map(|(r, _)| r).chain(self.marked.iter()).chain(self.problem.iter()) {
                cuts.push(bounds.start.clamp(range.start, range.end));
                cuts.push(bounds.end.clamp(range.start, range.end));
            }
            cuts.sort_unstable();
            cuts.dedup();
            for pair in cuts.windows(2) {
                let color = tokens
                    .iter()
                    .find(|(r, _)| r.contains(&pair[0]))
                    .map_or(theme::text(), |(_, token)| match token {
                        Token::Keyword => theme::accent(),
                        Token::Str => theme::ok(),
                        Token::Number => theme::warn(),
                        Token::Comment => theme::muted(),
                    });
                let inside = |range: &Option<Range<usize>>| {
                    range.as_ref().is_some_and(|range| range.contains(&pair[0]))
                };
                let underline = match () {
                    _ if inside(&self.problem) => Some(line_below(theme::danger(), true)),
                    _ if inside(&self.marked) => Some(line_below(color, false)),
                    _ => None,
                };
                runs.push(run(pair[1] - pair[0], color, underline));
            }
        }
        runs.retain(|run| run.len > 0);
        let font_size = style.font_size.to_pixels(window.rem_size());
        window.text_system().shape_line(text.into(), font_size, &runs, None)
    }

    fn offset_at(&self, position: Point<Pixels>, window: &Window) -> usize {
        let Some(bounds) = self.bounds else { return 0 };
        let row = ((position.y - bounds.top()) / self.line_height).floor().max(0.) as usize;
        let row = row.min(self.rows.len() - 1);
        let x = position.x - bounds.left() + self.scroll_x - self.indent(row);
        self.from_display(row, self.shape(row, window).closest_index_for_x(x))
    }

    fn vertical(&mut self, delta: isize, extend: bool, window: &Window, cx: &mut Context<Self>) {
        let cursor = self.cursor();
        let row = self.row_of(cursor);
        let x = self.goal_x.unwrap_or_else(|| {
            self.indent(row) + self.shape(row, window).x_for_index(self.to_display(row, cursor))
        });
        let target = row as isize + delta;
        let offset = if target < 0 {
            0
        } else if target as usize >= self.rows.len() {
            self.content.len()
        } else {
            let target = target as usize;
            let x = x - self.indent(target);
            self.from_display(target, self.shape(target, window).closest_index_for_x(x))
        };
        self.move_to(offset, extend, window, cx);
        self.goal_x = Some(x);
    }

    fn from_utf16(&self, offset: usize) -> usize {
        let mut count = 0;
        for (ix, ch) in self.content.char_indices() {
            if count >= offset {
                return ix;
            }
            count += ch.len_utf16();
        }
        self.content.len()
    }

    fn to_utf16(&self, offset: usize) -> usize {
        self.content[..offset].chars().map(char::len_utf16).sum()
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let start = self.from_utf16(range.start);
        start..self.from_utf16(range.end).max(start)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.to_utf16(range.start)..self.to_utf16(range.end)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let offset = self.offset_at(event.position, window);
        match event.click_count {
            2 => {
                let start = self.content[..self.next_grapheme(offset)]
                    .split_word_bound_indices()
                    .next_back()
                    .map_or(0, |(ix, _)| ix);
                let end = self.content[start..].split_word_bounds().next().map_or(start, |w| start + w.len());
                self.move_to(start, false, window, cx);
                self.move_to(end, true, window, cx);
            }
            3 => {
                let range = self.line_range(self.line_of(offset));
                self.move_to(range.start, false, window, cx);
                self.move_to(range.end, true, window, cx);
            }
            _ => {
                self.selecting = true;
                self.move_to(offset, event.modifiers.shift, window, cx);
            }
        }
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.selecting && event.dragging() {
            let offset = self.offset_at(event.position, window);
            self.move_to(offset, true, window, cx);
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    fn delete_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_empty() {
            // Suggestions stay open while the word is corrected.
            let menu = self.menu.take();
            self.move_to(offset, true, window, cx);
            self.menu = menu;
        }
        if !self.selection.is_empty() {
            self.insert("", window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        // A masked field must not leak its password to the clipboard.
        if !self.selection.is_empty() && !self.masked {
            cx.write_to_clipboard(ClipboardItem::new_string(self.selected_text().to_string()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selection.is_empty() && !self.masked {
            self.copy(&Copy, window, cx);
            self.insert("", window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace("\r\n", "\n");
            let text = if self.multiline { text } else { text.trim_end().replace('\n', " ") };
            self.insert(&text, window, cx);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(previous) = self.undo.pop() {
            self.redo.push(self.snapshot());
            self.restore(previous, window, cx);
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(next) = self.redo.pop() {
            self.undo.push(self.snapshot());
            self.restore(next, window, cx);
        }
    }

    fn enter(&mut self, _: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multiline {
            cx.emit(TextEvent::Submit);
            return;
        }
        if self.accept(window, cx) {
            return;
        }
        let start = self.line_starts[self.line_of(self.selection.start)];
        let indent: String = self.content[start..self.selection.start]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        self.insert(&format!("\n{indent}"), window, cx);
    }

    fn tab(&mut self, _: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.accept(window, cx) {
        } else if self.multiline {
            self.insert("  ", window, cx);
        } else {
            window.focus_next(cx);
        }
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range);
        actual.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: self.range_to_utf16(&self.selection), reversed: self.reversed })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = self.range_from_utf16(&range);
        self.reversed = false;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.to_utf16(self.content.len()))
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range
            .map(|range| self.range_from_utf16(&range))
            .or(self.marked.clone())
            .unwrap_or(self.selection.clone());
        self.marked = None;
        self.splice(range, text);
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range
            .map(|range| self.range_from_utf16(&range))
            .or(self.marked.clone())
            .unwrap_or(self.selection.clone());
        let start = range.start;
        self.splice(range, text);
        self.marked = (!text.is_empty()).then_some(start..start + text.len());
        if let Some(selected) = selected {
            let base = self.to_utf16(start);
            let max = text.encode_utf16().count();
            self.selection = self.range_from_utf16(
                &(base + selected.start.min(max)..base + selected.end.min(max)),
            );
        }
        self.changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range);
        let row = self.row_of(range.start);
        let end = range.end.min(self.row_range(row).end);
        let shaped = self.shape(row, window);
        let top = bounds.top() + self.line_height * row as f32;
        let left = bounds.left() - self.scroll_x + self.indent(row);
        Some(Bounds::from_corners(
            point(left + shaped.x_for_index(self.to_display(row, range.start)), top),
            point(left + shaped.x_for_index(self.to_display(row, end)), top + self.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.offset_at(point, window);
        Some(self.to_utf16(offset))
    }
}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        if !focused {
            self.menu = None;
        }
        div()
            .id("text-field")
            .key_context("TextField")
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(|this, _: &Backspace, window, cx| {
                this.delete_to(this.prev_grapheme(this.cursor()), window, cx)
            }))
            .on_action(cx.listener(|this, _: &Delete, window, cx| {
                this.delete_to(this.next_grapheme(this.cursor()), window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteWord, window, cx| {
                this.delete_to(this.prev_word(this.cursor()), window, cx)
            }))
            .on_action(cx.listener(|this, _: &Left, window, cx| {
                let to = if this.selection.is_empty() {
                    this.prev_grapheme(this.cursor())
                } else {
                    this.selection.start
                };
                this.move_to(to, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Right, window, cx| {
                let to = if this.selection.is_empty() {
                    this.next_grapheme(this.cursor())
                } else {
                    this.selection.end
                };
                this.move_to(to, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                this.move_to(this.prev_grapheme(this.cursor()), true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| {
                this.move_to(this.next_grapheme(this.cursor()), true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &WordLeft, window, cx| {
                this.move_to(this.prev_word(this.cursor()), false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &WordRight, window, cx| {
                this.move_to(this.next_word(this.cursor()), false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, window, cx| {
                this.move_to(this.prev_word(this.cursor()), true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, window, cx| {
                this.move_to(this.next_word(this.cursor()), true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Home, window, cx| {
                this.move_to(this.rows[this.row_of(this.cursor())].start, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &End, window, cx| {
                this.move_to(this.row_end(this.row_of(this.cursor())), false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectHome, window, cx| {
                this.move_to(this.rows[this.row_of(this.cursor())].start, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectEnd, window, cx| {
                this.move_to(this.row_end(this.row_of(this.cursor())), true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DocStart, window, cx| {
                this.move_to(0, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DocEnd, window, cx| {
                this.move_to(this.content.len(), false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| {
                this.move_to(0, false, window, cx);
                this.move_to(this.content.len(), true, window, cx);
                this.reveal = false;
            }))
            .when(self.multiline, |el| {
                el.on_action(cx.listener(|this, _: &Up, window, cx| {
                    if !this.pick(true, cx) {
                        this.vertical(-1, false, window, cx)
                    }
                }))
                .on_action(cx.listener(|this, _: &Down, window, cx| {
                    if !this.pick(false, cx) {
                        this.vertical(1, false, window, cx)
                    }
                }))
                .on_action(cx.listener(|this, _: &SelectUp, window, cx| {
                    this.vertical(-1, true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectDown, window, cx| {
                    this.vertical(1, true, window, cx)
                }))
            })
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::tab))
            .on_action(cx.listener(|_, _: &BackTab, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &Submit, _, cx| {
                this.menu = None;
                cx.emit(TextEvent::Submit)
            }))
            .when(self.syntax == Some(Syntax::Sql) && !self.read_only, |el| {
                el.on_action(cx.listener(|_, _: &Complete, _, cx| cx.emit(TextEvent::Complete)))
            })
            .on_action(cx.listener(|this, _: &Cancel, _, cx| {
                if this.menu.take().is_some() {
                    return cx.notify();
                }
                cx.emit(TextEvent::Cancel);
                cx.propagate();
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .w_full()
            .px_2()
            .py_1()
            .bg(theme::input())
            .border_1()
            .border_color(if focused { theme::accent() } else { theme::border() })
            .rounded_sm()
            .line_height(px(20.))
            .when(self.multiline, |el| {
                el.h_full().font_family(theme::MONO).overflow_scroll().track_scroll(&self.scroll)
            })
            .when(!self.multiline, |el| el.overflow_hidden().flex_none())
            .child(TextElement(cx.entity()))
    }
}

/// The width of a character in the font of the editor.
fn advance(window: &Window) -> Pixels {
    let style = window.text_style();
    let size = style.font_size.to_pixels(window.rem_size());
    let system = window.text_system();
    system.ch_advance(system.resolve_font(&style.font()), size).unwrap_or(size * 0.6)
}

struct TextElement(Entity<TextField>);

impl TextElement {
    /// The list of suggestions, below or above the word that starts at `word`.
    fn draw_menu(&self, word: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        const SHOWN: usize = 9;
        let Some(menu) = &self.0.read(cx).menu else { return };
        // shortcut: only the arrow keys scroll the list, use a scrolling list if people miss the wheel.
        let first = (menu.selected + 1).saturating_sub(SHOWN);
        let items = menu.items.iter().enumerate().skip(first).take(SHOWN).map(|(ix, item)| {
            let field = self.0.clone();
            let selected = ix == menu.selected;
            let detail = div().text_color(theme::muted()).truncate().child(item.detail.clone());
            div()
                .id(ix)
                .role(Role::ListBoxOption)
                .aria_label(item.label.clone())
                .aria_selected(selected)
                .flex()
                .justify_between()
                .gap_4()
                .px_2()
                .rounded_sm()
                .cursor_pointer()
                .map(|el| match selected {
                    true => el.bg(theme::selection()),
                    false => el.hover(|style| style.bg(theme::hover())),
                })
                .child(div().flex_none().max_w(px(320.)).truncate().child(item.label.clone()))
                .child(detail)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    field.update(cx, |field, cx| {
                        if let Some(menu) = &mut field.menu {
                            menu.selected = ix;
                        }
                        field.accept(window, cx);
                    });
                })
        });
        let mut list: AnyElement = div()
            .id("suggestions")
            .role(Role::ListBox)
            .occlude()
            .min_w(px(260.))
            .max_w(px(560.))
            .p_1()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .rounded_md()
            .shadow_md()
            .text_sm()
            .children(items)
            .into_any_element();
        let space = size(AvailableSpace::MinContent, AvailableSpace::MinContent);
        let size = list.layout_as_root(space, window, cx);
        let view = window.viewport_size();
        let below = word.bottom() + px(2.);
        let y = if below + size.height > view.height && word.top() > size.height {
            word.top() - size.height - px(2.)
        } else {
            below
        };
        let x = word.left().min(view.width - size.width - px(4.)).max(px(0.));
        window.defer_draw(list, point(x, y), 1, None);
    }
}

/// Where the rows of a text start if only so many characters fit in one.
// shortcut: counts characters, as the editor font is monospaced, measure them if other fonts are used.
fn rows(text: &str, lines: &[usize], columns: usize) -> Vec<Row> {
    let mut rows = Vec::with_capacity(lines.len());
    for (ix, &start) in lines.iter().enumerate() {
        rows.push(Row { start, indent: 0 });
        let line = &text[start..lines.get(ix + 1).map_or(text.len(), |next| next - 1)];
        if line.len() <= columns {
            continue;
        }
        let lead = line.len() - line.trim_start_matches(' ').len();
        let indent = (lead + 2).min(columns / 2);
        // `cut` is the last good place for a break.
        let (mut row, mut cut, mut used, mut room) = (0, 0, 0, columns);
        for (at, part) in line.grapheme_indices(true) {
            let wide = |c: char| {
                matches!(c, '\u{1100}'..='\u{115F}' | '\u{2E80}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7A3}')
                    || matches!(c, '\u{F900}'..='\u{FAFF}' | '\u{FE30}'..='\u{FE6F}' | '\u{FF00}'..='\u{FF60}')
                    || c >= '\u{1F300}'
            };
            let width = |part: &str| 1 + part.starts_with(wide) as usize;
            // Spaces may stand over the edge, where nobody sees them.
            if used + width(part) > room && at > row && part != " " {
                row = if cut > row { cut } else { at };
                rows.push(Row { start: start + row, indent });
                used = line[row..at].graphemes(true).map(width).sum();
                room = columns - indent;
            }
            used += width(part);
            if matches!(part, " " | ",") && at >= lead {
                cut = at + 1;
            }
        }
    }
    rows
}

struct Prepared {
    first: usize,
    /// With how far they are from the left.
    lines: Vec<(Pixels, ShapedLine)>,
    placeholder: Option<ShapedLine>,
    selections: Vec<Bounds<Pixels>>,
    cursor: Option<Bounds<Pixels>>,
    scroll_x: Pixels,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepared;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        if self.0.read(cx).wrap {
            // How high it is depends on how wide it can be.
            let (field, advance) = (self.0.clone(), advance(window));
            let measure = move |known: gpui::Size<Option<Pixels>>, space: gpui::Size<AvailableSpace>, _: &mut Window, cx: &mut App| {
                let width = known.width.unwrap_or(match space.width {
                    AvailableSpace::Definite(width) => width,
                    _ => px(0.),
                });
                field.update(cx, |field, _| {
                    if width > px(0.) {
                        field.fit(width, advance);
                    }
                    size(width, line_height * field.rows.len() as f32)
                })
            };
            return (window.request_measured_layout(style, measure), ());
        }
        let field = self.0.read(cx);
        style.size.height = (line_height * field.rows.len() as f32).into();
        if field.multiline {
            // The editor font is monospaced, so the longest line in characters is the widest.
            let widest = (0..field.rows.len())
                .max_by_key(|row| field.row_range(*row).len())
                .unwrap_or(0);
            style.min_size.width = (field.shape(widest, window).width() + px(8.)).into();
        }
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepared {
        let line_height = window.line_height();
        if self.0.read(cx).wrap {
            let advance = advance(window);
            self.0.update(cx, |field, _| field.fit(bounds.size.width, advance));
        }
        let field = self.0.read(cx);
        let count = field.rows.len();
        let mask = window.content_mask().bounds;
        let row = |y: Pixels| ((y - bounds.top()) / line_height).max(0.) as usize;
        let first = row(mask.top()).min(count - 1);
        let last = (row(mask.bottom()) + 1).clamp(first + 1, count);
        let lines: Vec<_> = (first..last).map(|row| (field.indent(row), field.shape(row, window))).collect();

        let cursor = field.cursor();
        let cursor_line = field.row_of(cursor);
        let cursor_x = field.shape(cursor_line, window).x_for_index(field.to_display(cursor_line, cursor));
        let mut scroll_x = px(0.);
        if !field.multiline {
            let visible = bounds.size.width - px(2.);
            scroll_x = field.scroll_x.min(cursor_x).max(cursor_x - visible).max(px(0.));
        }
        let at = |line: usize, x: Pixels| {
            let x = field.indent(line) + x - scroll_x;
            point(bounds.left() + x, bounds.top() + line_height * line as f32)
        };

        let mut selections = vec![];
        if !field.selection.is_empty() {
            for (ix, (_, shaped)) in lines.iter().enumerate() {
                let line = first + ix;
                let range = field.row_range(line);
                if field.selection.end < range.start || field.selection.start > range.end {
                    continue;
                }
                let start = field.selection.start.max(range.start);
                let end = field.selection.end.min(range.end);
                let mut right = shaped.x_for_index(field.to_display(line, end));
                if field.selection.end > range.end && !field.wraps_after(line) {
                    right += px(6.); // Show that the line break itself is selected.
                }
                let left = shaped.x_for_index(field.to_display(line, start));
                selections.push(Bounds::from_corners(
                    at(line, left),
                    at(line, right) + point(px(0.), line_height),
                ));
            }
        }
        let placeholder = field.content.is_empty().then(|| {
            let style = window.text_style();
            let run = TextRun {
                len: field.placeholder.len(),
                font: style.font(),
                color: theme::muted(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let font_size = style.font_size.to_pixels(window.rem_size());
            window.text_system().shape_line(field.placeholder.clone(), font_size, &[run], None)
        });
        let cursor = Bounds::new(at(cursor_line, cursor_x), size(px(1.5), line_height));
        let word = field.menu.as_ref().map(|menu| {
            let x = field.shape(cursor_line, window);
            let x = x.x_for_index(field.to_display(cursor_line, menu.start));
            Bounds::new(at(cursor_line, x), size(px(0.), line_height))
        });
        if let Some(word) = word {
            self.draw_menu(word, window, cx);
        }
        Prepared { first, lines, placeholder, selections, cursor: Some(cursor), scroll_x }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepared: &mut Prepared,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.0.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.0.clone()), cx);
        for selection in prepared.selections.drain(..) {
            window.paint_quad(fill(selection, theme::selection()));
        }
        let line_height = window.line_height();
        if let Some(placeholder) = &prepared.placeholder {
            placeholder.paint(bounds.origin, line_height, TextAlign::Left, None, window, cx).ok();
        }
        for (ix, (indent, line)) in prepared.lines.iter().enumerate() {
            let top = bounds.top() + line_height * (prepared.first + ix) as f32;
            let origin = point(bounds.left() - prepared.scroll_x + *indent, top);
            line.paint(origin, line_height, TextAlign::Left, None, window, cx).ok();
        }
        let cursor = prepared.cursor.take();
        if let Some(cursor) = cursor
            && focus.is_focused(window)
        {
            window.paint_quad(fill(cursor, theme::text()));
        }
        let style = window.text_style();
        self.0.update(cx, |field, cx| {
            field.style = Some(style);
            field.bounds = Some(bounds);
            field.line_height = line_height;
            field.scroll_x = prepared.scroll_x;
            if std::mem::take(&mut field.reveal)
                && field.multiline
                && let Some(cursor) = cursor
            {
                let view = field.scroll.bounds();
                let mut offset = field.scroll.offset();
                let before = offset;
                if cursor.top() < view.top() {
                    offset.y += view.top() - cursor.top();
                } else if cursor.bottom() > view.bottom() - px(8.) {
                    offset.y -= cursor.bottom() - view.bottom() + px(8.);
                }
                if cursor.left() < view.left() + px(8.) {
                    offset.x += view.left() + px(8.) - cursor.left();
                } else if cursor.right() > view.right() - px(12.) {
                    offset.x -= cursor.right() - view.right() + px(12.);
                }
                if offset != before {
                    field.scroll.set_offset(point(offset.x.min(px(0.)), offset.y.min(px(0.))));
                    cx.notify();
                }
            }
        });
    }
}
