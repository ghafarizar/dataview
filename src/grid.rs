//! Virtual table with staged editing. Used for query results and for every other listing.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Mutex, PoisonError};

use gpui::{
    App, ClipboardItem, Context, DragMoveEvent, Empty, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, KeyBinding, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, Pixels, Point,
    Role, ScrollStrategy, SharedString, Stateful, Subscription, UniformListScrollHandle, Window, actions,
    div, prelude::*, px, uniform_list,
};

use crate::secondary;
use crate::db::{Cell, Change, Rows};
use crate::text::{TextEvent, TextField};
use crate::theme;
use crate::ui::{button, col, icon, label, primary, row};

actions!(grid, [MoveUp, MoveDown, MoveLeft, MoveRight, PageUp, PageDown, Edit, Copy, CopyRow]);
actions!(grid, [PickUp, PickDown, PickLeft, PickRight, PickAll, Paste, Duplicate]);

/// What was copied last and its text, as text alone cannot tell NULL from an empty value.
static COPIED: Mutex<(String, Vec<Vec<Option<Cell>>>)> = Mutex::new((String::new(), vec![]));

const ROW_HEIGHT: Pixels = px(24.);
const NUMBERS: Pixels = px(52.);
/// Longest text drawn in a cell. The full value opens on double click.
const SHOWN: usize = 200;

pub fn bind_keys(cx: &mut App) {
    let context = Some("Grid && !TextField");
    cx.bind_keys([
        KeyBinding::new("up", MoveUp, context),
        KeyBinding::new("down", MoveDown, context),
        KeyBinding::new("left", MoveLeft, context),
        KeyBinding::new("right", MoveRight, context),
        KeyBinding::new("pageup", PageUp, context),
        KeyBinding::new("pagedown", PageDown, context),
        KeyBinding::new("enter", Edit, context),
        KeyBinding::new("f2", Edit, context),
        KeyBinding::new(secondary!("c"), Copy, context),
        KeyBinding::new(secondary!("shift-c"), CopyRow, context),
        KeyBinding::new("shift-up", PickUp, context),
        KeyBinding::new("shift-down", PickDown, context),
        KeyBinding::new("shift-left", PickLeft, context),
        KeyBinding::new("shift-right", PickRight, context),
        KeyBinding::new(secondary!("a"), PickAll, context),
        KeyBinding::new(secondary!("v"), Paste, context),
        KeyBinding::new(secondary!("d"), Duplicate, context),
    ]);
}

pub enum GridEvent {
    /// A column header was clicked.
    Sort(usize),
    /// The selected row changed.
    Select,
    /// Double click or Enter on a grid that opens rows instead of cells.
    Open(usize),
    /// Staged edits changed.
    Edited,
    /// Why a paste or copy of rows was not done, or `None` after one that was.
    Refused(Option<String>),
}

struct Editor {
    at: (usize, usize),
    field: Entity<TextField>,
    /// Long or multi-line values get a panel below the grid instead of the cell itself.
    panel: bool,
    writable: bool,
    _events: Subscription,
}

pub struct Grid {
    focus: FocusHandle,
    data: Rc<Rows>,
    widths: Vec<Pixels>,
    scroll: UniformListScrollHandle,
    /// The cell the arrow keys move.
    selected: Option<(usize, usize)>,
    /// The other corner of the selected block.
    anchor: (usize, usize),
    /// Whole rows picked by their number, instead of a block.
    rows: BTreeSet<usize>,
    editor: Option<Editor>,
    edits: BTreeMap<(usize, usize), Cell>,
    deleted: BTreeSet<usize>,
    inserted: Vec<BTreeMap<usize, Cell>>,
    /// Row number of the first row, for paged tables.
    pub offset: usize,
    pub sort: Option<(usize, bool)>,
    pub writable: bool,
    /// Blocks editing for a moment, while staged edits are being saved.
    pub locked: bool,
    /// Double click emits `Open` instead of showing the cell.
    pub opens: bool,
}

impl EventEmitter<GridEvent> for Grid {}

/// Both name their grid, as every grid in the window hears of a drag.
struct ResizeColumn(EntityId, usize);
struct PickCells(EntityId);

impl Grid {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle().tab_stop(true),
            data: Default::default(),
            widths: vec![],
            scroll: UniformListScrollHandle::new(),
            selected: None,
            anchor: (0, 0),
            rows: Default::default(),
            editor: None,
            edits: Default::default(),
            deleted: Default::default(),
            inserted: vec![],
            offset: 0,
            sort: None,
            writable: false,
            locked: false,
            opens: false,
        }
    }

    pub fn listing(cx: &mut Context<Self>) -> Self {
        Self { opens: true, ..Self::new(cx) }
    }

    pub fn data(&self) -> &Rows {
        &self.data
    }

    pub fn set(&mut self, rows: Rows, cx: &mut Context<Self>) {
        // Keep widths the user chose when only the rows changed. Every folder of a listing has
        // the same columns, so there that says nothing.
        let fresh = self.opens || self.data.rows.is_empty() || self.data.columns != rows.columns;
        if fresh {
            self.widths = (0..rows.columns.len()).map(|ix| width_for(&rows, ix)).collect();
            self.scroll = UniformListScrollHandle::new();
        }
        self.data = Rc::new(rows);
        self.unselect();
        self.discard(cx);
    }

    /// Adds rows at the end and drops the oldest above `keep`. For live feeds.
    pub fn append(&mut self, rows: Vec<Vec<Cell>>, keep: usize, cx: &mut Context<Self>) {
        let at_end = self.scroll.is_scrolled_to_end().unwrap_or(true);
        let data = Rc::make_mut(&mut self.data);
        let first = data.rows.is_empty();
        data.rows.extend(rows);
        if first {
            self.widths = (0..data.columns.len()).map(|ix| width_for(data, ix)).collect();
        }
        let extra = data.rows.len().saturating_sub(keep);
        data.rows.drain(..extra);
        self.offset += extra;
        self.selected = self.selected.and_then(|(r, c)| Some((r.checked_sub(extra)?, c)));
        self.anchor.0 = self.anchor.0.saturating_sub(extra);
        self.rows = self.rows.iter().filter_map(|row| row.checked_sub(extra)).collect();
        if let Some(editor) = &mut self.editor {
            match editor.at.0.checked_sub(extra) {
                Some(row) => editor.at.0 = row,
                None => self.editor = None,
            }
        }
        if at_end {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    pub fn selected_row(&self) -> Option<usize> {
        self.selected.map(|(row, _)| row)
    }

    /// Text of a cell in the selected row, for listings.
    pub fn selected_text(&self, column: usize) -> Option<String> {
        self.data.rows.get(self.selected_row()?)?.get(column)?.clone()
    }

    pub fn is_edited(&self) -> bool {
        !self.edits.is_empty() || !self.deleted.is_empty() || !self.inserted.is_empty()
    }

    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.edits.clear();
        self.deleted.clear();
        self.inserted.clear();
        self.editor = None;
        if self.picked().0.last().is_some_and(|row| *row >= self.data.rows.len()) {
            self.unselect();
        }
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    /// Staged edits, with the index of the row each one belongs to (`None` for new rows).
    pub fn changes(&mut self, cx: &mut Context<Self>) -> Vec<(Option<usize>, Change)> {
        self.commit(cx);
        let mut updates: BTreeMap<usize, Vec<(usize, Cell)>> = BTreeMap::new();
        for ((row, column), cell) in &self.edits {
            if !self.deleted.contains(row) {
                updates.entry(*row).or_default().push((*column, cell.clone()));
            }
        }
        let rows = &self.data.rows;
        let deletes = self
            .deleted
            .iter()
            .map(|row| (Some(*row), Change::Delete { row: rows[*row].clone() }));
        let updates = updates
            .into_iter()
            .map(|(row, set)| (Some(row), Change::Update { row: rows[row].clone(), set }));
        let inserts = self.inserted.iter().map(|values| {
            let values = values.iter().map(|(ix, cell)| (*ix, cell.clone())).collect();
            (None, Change::Insert { values })
        });
        // Deletes go first, so a new row can reuse the key of a removed one.
        deletes.chain(updates).chain(inserts).collect()
    }

    /// Takes the first `count` of `changes` as saved and keeps the others staged.
    pub fn saved(&mut self, count: usize, cx: &mut Context<Self>) {
        let mut done = self.changes(cx);
        done.truncate(count);
        let data = Rc::make_mut(&mut self.data);
        let mut gone = BTreeSet::new();
        for (row, change) in done {
            match (row, change) {
                (Some(row), Change::Update { set, .. }) => {
                    for (column, cell) in set {
                        data.rows[row][column] = cell;
                        self.edits.remove(&(row, column));
                    }
                }
                (Some(row), _) => {
                    gone.insert(row);
                }
                (None, _) => {
                    self.inserted.remove(0);
                }
            }
        }
        let mut row = 0..;
        data.rows.retain(|_| !gone.contains(&row.next().unwrap()));
        // The rows below a removed one moved up.
        let moved = |row: usize| row - gone.range(..row).count();
        self.edits.retain(|(row, _), _| !gone.contains(row));
        self.edits = std::mem::take(&mut self.edits)
            .into_iter()
            .map(|((row, column), cell)| ((moved(row), column), cell))
            .collect();
        self.deleted = self.deleted.difference(&gone).map(|row| moved(*row)).collect();
        self.unselect();
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    pub fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        self.inserted.push(BTreeMap::new());
        let row = self.row_count() - 1;
        let column = self.data.columns.iter().position(|column| column.insertable).unwrap_or(0);
        self.select(row, column, cx);
        self.edit(window, cx);
        cx.emit(GridEvent::Edited);
    }

    /// Adds a copy of each selected row, without a key that the database makes itself.
    pub fn duplicate(&mut self, cx: &mut Context<Self>) {
        self.commit(cx);
        let (rows, _) = self.picked();
        let refused = match rows.is_empty() {
            true => Some("Select the row to duplicate first"),
            false => (self.locked || !self.can_grow()).then_some("Rows cannot be added here"),
        };
        if let Some(refused) = refused {
            return cx.emit(GridEvent::Refused(Some(refused.into())));
        }
        let first = self.row_count();
        for row in rows {
            let columns = self.data.columns.iter().enumerate();
            let copied = columns.filter(|(_, info)| info.insertable && !(info.key && info.auto));
            let values = copied.filter_map(|(ix, _)| Some((ix, self.cell(row, ix)?.clone())));
            let values = values.collect();
            self.inserted.push(values);
        }
        let last = self.row_count() - 1;
        self.rows = (first..=last).collect();
        self.anchor = (first, 0);
        self.selected = Some((last, 0));
        self.scroll.scroll_to_item(last, ScrollStrategy::Nearest);
        cx.emit(GridEvent::Refused(None));
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    pub fn toggle_delete(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        let (rows, _) = self.picked();
        let (old, new): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| *row < self.data.rows.len());
        // Only when all of them are marked already does this take the marks off.
        if old.iter().all(|row| self.deleted.contains(row)) {
            old.iter().for_each(|row| _ = self.deleted.remove(row));
        } else {
            self.deleted.extend(old);
        }
        for row in new.iter().rev() {
            self.inserted.remove(row - self.data.rows.len());
        }
        if !new.is_empty() {
            self.unselect();
        }
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    pub fn set_null(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        let (rows, columns) = self.picked();
        let one = rows.len() * columns.len() == 1;
        for row in rows {
            for column in columns.clone() {
                // A key is hardly meant when it is only a part of the selection.
                if self.can_edit(row, column) && (one || !self.data.columns[column].key) {
                    self.put(row, column, None);
                }
            }
        }
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    pub fn can_grow(&self) -> bool {
        self.writable && self.data.columns.iter().any(|column| column.insertable)
    }

    fn unselect(&mut self) {
        self.selected = None;
        self.rows.clear();
    }

    /// The selected rows from top to bottom, and which of their columns.
    fn picked(&self) -> (Vec<usize>, Range<usize>) {
        let Some((row, column)) = self.selected else { return (vec![], 0..0) };
        if !self.rows.is_empty() {
            return (self.rows.iter().copied().collect(), 0..self.data.columns.len());
        }
        let (to_row, to_column) = self.anchor;
        let rows = row.min(to_row)..=row.max(to_row);
        (rows.collect(), column.min(to_column)..column.max(to_column) + 1)
    }

    fn is_picked(&self, row: usize, column: usize) -> bool {
        let Some(at) = self.selected else { return false };
        let within = |ix: usize, a: usize, b: usize| a.min(b) <= ix && ix <= a.max(b);
        match self.rows.is_empty() {
            true => within(row, at.0, self.anchor.0) && within(column, at.1, self.anchor.1),
            false => self.rows.contains(&row),
        }
    }

    fn row_count(&self) -> usize {
        self.data.rows.len() + self.inserted.len()
    }

    fn can_edit(&self, row: usize, column: usize) -> bool {
        let Some(info) = self.data.columns.get(column) else { return false };
        let new = row >= self.data.rows.len();
        self.writable
            && !self.locked
            && !self.deleted.contains(&row)
            && if new { info.insertable } else { info.editable }
    }

    fn cell(&self, row: usize, column: usize) -> Option<&Cell> {
        if let Some(new) = row.checked_sub(self.data.rows.len()) {
            return self.inserted.get(new)?.get(&column);
        }
        self.edits.get(&(row, column)).or_else(|| self.data.rows[row].get(column))
    }

    fn stage(&mut self, row: usize, column: usize, cell: Cell, cx: &mut Context<Self>) {
        self.put(row, column, cell);
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    fn put(&mut self, row: usize, column: usize, cell: Cell) {
        if let Some(new) = row.checked_sub(self.data.rows.len()) {
            self.inserted[new].insert(column, cell);
        } else if self.data.rows[row][column] == cell {
            self.edits.remove(&(row, column));
        } else {
            self.edits.insert((row, column), cell);
        }
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else { return };
        let (row, column) = editor.at;
        let text = editor.field.read(cx).text().to_string();
        let before = self.cell(row, column).cloned();
        // An untouched field must not turn NULL, or a default, into an empty string.
        let untouched = before.flatten().unwrap_or_default() == text;
        if editor.writable && !untouched {
            self.stage(row, column, Some(text), cx);
        }
        cx.notify();
    }

    fn select(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        let changed = self.selected_row() != Some(row);
        self.selected = Some((row, column));
        self.anchor = (row, column);
        self.rows.clear();
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        self.reveal_column(column);
        if changed && row < self.data.rows.len() {
            cx.emit(GridEvent::Select);
        }
        cx.notify();
    }

    /// Makes the selected block, or range of rows, reach up to there.
    fn extend(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        // What a listing does is about one row.
        if self.opens || self.selected.is_none() {
            return self.select(row, column, cx);
        }
        self.selected = Some((row, column));
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        if self.rows.is_empty() {
            self.reveal_column(column);
        } else {
            self.rows = (row.min(self.anchor.0)..=row.max(self.anchor.0)).collect();
        }
        cx.notify();
    }

    /// A click on the number of a row.
    fn click_number(
        &mut self,
        row: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.opens || self.data.columns.is_empty() {
            return self.click(row, 0, event, window, cx);
        }
        window.prevent_default();
        self.commit(cx);
        window.focus(&self.focus, cx);
        if event.modifiers.shift && self.selected.is_some() {
            self.rows.insert(row);
            return self.extend(row, 0, cx);
        }
        let changed = self.selected_row() != Some(row);
        if !event.modifiers.secondary(cx) {
            self.rows.clear();
        }
        if !self.rows.insert(row) {
            self.rows.remove(&row);
        }
        self.selected = match self.rows.contains(&row) {
            true => Some((row, 0)),
            false => self.rows.last().map(|row| (*row, 0)),
        };
        self.anchor = self.selected.unwrap_or_default();
        if changed && row < self.data.rows.len() {
            cx.emit(GridEvent::Select);
        }
        cx.notify();
    }

    // shortcut: past an edge it scrolls only while the mouse moves, add a timer if that is too slow.
    fn drag_to(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self.row_count() == 0 || self.data.columns.is_empty() || self.editor.is_some() {
            return;
        }
        let base = self.scroll.0.borrow().base_handle.clone();
        let (view, offset) = (base.bounds(), base.offset());
        let y = at.y.clamp(view.top() - ROW_HEIGHT, view.bottom() + ROW_HEIGHT);
        let x = at.x.clamp(view.left() - ROW_HEIGHT, view.right() + ROW_HEIGHT);
        let row = ((y - view.top() - offset.y) / ROW_HEIGHT).max(0.) as usize;
        let row = row.min(self.row_count() - 1);
        let x = x - view.left() - offset.x;
        let last = self.data.columns.len() - 1;
        let column = (0..last).find(|ix| x < self.left_of(ix + 1)).unwrap_or(last);
        let there = if self.rows.is_empty() { (row, column) } else { (row, 0) };
        if self.selected != Some(there) {
            self.extend(row, there.1, cx);
        }
    }

    fn reveal_column(&self, column: usize) {
        let base = self.scroll.0.borrow().base_handle.clone();
        let (left, view) = (self.left_of(column), base.bounds().size.width);
        let right = left + self.widths.get(column).copied().unwrap_or_default();
        let mut offset = base.offset();
        if view > px(0.) {
            if left + offset.x < px(0.) {
                offset.x = -left;
            } else if right + offset.x > view {
                offset.x = (view - right).min(px(0.));
            }
            base.set_offset(offset);
        }
    }

    fn left_of(&self, column: usize) -> Pixels {
        self.widths[..column.min(self.widths.len())].iter().fold(NUMBERS, |sum, w| sum + *w)
    }

    fn step(
        &mut self,
        rows: isize,
        columns: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.row_count() == 0 || self.data.columns.is_empty() {
            return;
        }
        self.commit(cx);
        window.focus(&self.focus, cx);
        let (row, column) = self.selected.unwrap_or((0, 0));
        let row = row.saturating_add_signed(rows).min(self.row_count() - 1);
        let column = column.saturating_add_signed(columns).min(self.data.columns.len() - 1);
        match extend {
            true => self.extend(row, column, cx),
            false => self.select(row, column, cx),
        }
    }

    /// Opens the selected cell for editing, or for reading in full when it cannot be changed.
    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, column)) = self.selected else { return };
        if self.opens {
            if row < self.data.rows.len() {
                cx.emit(GridEvent::Open(row));
            }
            return;
        }
        let writable = self.can_edit(row, column);
        let text = self.cell(row, column).cloned().flatten().unwrap_or_default();
        let panel = !writable || text.contains('\n') || text.chars().count() > SHOWN;
        let field = cx.new(|cx| {
            let mut field =
                if panel { TextField::area("", cx) } else { TextField::line("", cx) };
            field.set_text(text, cx);
            field.set_read_only(!writable);
            if !panel {
                field.select_everything(cx);
            }
            field
        });
        window.focus(&field.focus_handle(cx), cx);
        let events = cx.subscribe_in(&field, window, |this, _, event, window, cx| match event {
            TextEvent::Changed | TextEvent::Complete => {}
            TextEvent::Submit => {
                this.commit(cx);
                window.focus(&this.focus, cx);
            }
            TextEvent::Cancel => {
                this.editor = None;
                window.focus(&this.focus, cx);
                cx.notify();
            }
        });
        self.editor =
            Some(Editor { at: (row, column), field, panel, writable, _events: events });
        cx.notify();
    }

    fn copy(&mut self, columns: Range<usize>, cx: &mut Context<Self>) {
        let (rows, _) = self.picked();
        let line = |row: usize| columns.clone().map(|ix| self.cell(row, ix).cloned()).collect();
        let cells: Vec<Vec<_>> = rows.into_iter().map(line).collect();
        let text = match cells.as_slice() {
            [] => return,
            // One value goes out as it is.
            [line] if line.len() == 1 => line[0].clone().flatten().unwrap_or_default(),
            lines => lines.iter().map(|line| to_line(line)).collect::<Vec<_>>().join("\n"),
        };
        *COPIED.lock().unwrap_or_else(PoisonError::into_inner) = (text.replace("\r\n", "\n"), cells);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        if let Err(why) = self.paste_text(&text.replace("\r\n", "\n")) {
            return cx.emit(GridEvent::Refused(Some(format!("{why}, so nothing was pasted"))));
        }
        cx.emit(GridEvent::Refused(None));
        cx.emit(GridEvent::Edited);
        cx.notify();
    }

    /// Puts a block from the selected cell on. What is below the last row becomes new rows.
    fn paste_text(&mut self, text: &str) -> Result<(), String> {
        if !self.writable || self.locked {
            return Err("These rows cannot be edited".into());
        }
        let copied = COPIED.lock().unwrap_or_else(PoisonError::into_inner);
        let ours = copied.0 == text && !copied.1.is_empty();
        let mut block = match ours {
            true => copied.1.clone(),
            false if text.is_empty() => return Err("The clipboard has no text".into()),
            false => {
                let lines = from_lines(text).into_iter();
                lines.map(|line| line.into_iter().map(|cell| Some(Some(cell))).collect()).collect()
            }
        };
        drop(copied);
        let (rows, columns) = self.picked();
        // One value fills all selected cells.
        if self.rows.is_empty() && !rows.is_empty() && block.len() == 1 && block[0].len() == 1 {
            block = vec![vec![block[0][0].clone(); columns.len()]; rows.len()];
        }
        let (top, left) = (rows.first().copied().unwrap_or(self.row_count()), columns.start);
        let (old, wide) = (self.data.rows.len(), self.data.columns.len());
        let width = block.iter().map(Vec::len).max().unwrap_or(0);
        let bottom = top + block.len();
        if left + width > wide {
            return Err(format!("{width} columns were copied, but only {} fit here", wide - left));
        }
        if bottom > self.row_count() && !self.can_grow() {
            return Err("New rows cannot be added here".into());
        }
        let mut cells = vec![];
        for (row, line) in block.into_iter().enumerate() {
            for (column, cell) in line.into_iter().enumerate() {
                let (row, column) = (top + row, left + column);
                let blank = !ours && cell == Some(Some(String::new()));
                let info = &self.data.columns[column];
                if row >= old {
                    // What is empty or made by the database is left to its default.
                    if let Some(cell) = cell.filter(|_| info.insertable && !blank) {
                        cells.push((row, column, cell));
                    }
                    continue;
                }
                let now = self.cell(row, column).cloned().flatten();
                let Some(cell) = cell else { continue };
                // Text has no NULL, so there an empty cell stands for it.
                let same = now == cell || blank && now.is_none();
                if !same && !self.can_edit(row, column) {
                    let number = self.offset + row + 1;
                    return Err(format!("{} in row {number} cannot be changed", info.name));
                }
                if !same {
                    cells.push((row, column, if blank { None } else { cell }));
                }
            }
        }
        self.inserted.resize(self.inserted.len().max(bottom.saturating_sub(old)), BTreeMap::new());
        for (row, column, cell) in cells {
            self.put(row, column, cell);
        }
        self.rows.clear();
        self.anchor = (top, left);
        self.selected = Some((bottom - 1, left + width - 1));
        self.scroll.scroll_to_item(bottom - 1, ScrollStrategy::Nearest);
        Ok(())
    }

    fn click(
        &mut self,
        row: usize,
        column: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor.as_ref().is_some_and(|editor| editor.at == (row, column) && !editor.panel) {
            return; // The click belongs to the field inside the cell.
        }
        // GPUI focuses the grid after this handler, which would take focus from a new editor.
        window.prevent_default();
        self.commit(cx);
        window.focus(&self.focus, cx);
        if event.modifiers.shift {
            return self.extend(row, column, cx);
        }
        self.select(row, column, cx);
        if event.click_count == 2 {
            self.edit(window, cx);
        }
    }

    /// Columns inside the viewport, so wide tables only build what is visible.
    fn visible_columns(&self) -> Range<usize> {
        let base = self.scroll.0.borrow().base_handle.clone();
        let width = base.bounds().size.width;
        if width == px(0.) {
            return 0..self.widths.len().min(40);
        }
        let start = -base.offset().x;
        let (mut left, mut range) = (NUMBERS, 0..self.widths.len());
        for (ix, width_of) in self.widths.iter().enumerate() {
            if left + *width_of < start {
                range.start = ix + 1;
            }
            if left > start + width {
                range.end = ix;
                break;
            }
            left += *width_of;
        }
        range.start = range.start.min(range.end);
        range
    }

    fn render_row(&self, ix: usize, columns: Range<usize>, cx: &mut Context<Self>) -> Stateful<gpui::Div> {
        let new = ix >= self.data.rows.len();
        let deleted = self.deleted.contains(&ix);
        let selected_row = self.selected_row() == Some(ix);
        let number = if new { "new".into() } else { (self.offset + ix + 1).to_string() };
        let total = self.left_of(self.widths.len());
        // A drag inside the field of a cell selects its text.
        let typing = self.editor.as_ref().is_some_and(|editor| !editor.panel && editor.at.0 == ix);
        div()
            .id(ix)
            .when(!self.opens && !typing, |el| {
                el.on_drag(PickCells(cx.entity_id()), |_, _, _, cx| cx.new(|_| Empty))
            })
            .flex()
            .h(ROW_HEIGHT)
            .w(total)
            .border_b_1()
            .border_color(theme::border().opacity(0.4))
            .when(ix % 2 == 1, |el| el.bg(theme::panel().opacity(0.5)))
            .when(new, |el| el.bg(theme::added()))
            .when(deleted, |el| el.bg(theme::deleted()).line_through())
            .when(selected_row && !deleted, |el| el.bg(theme::raised()))
            .child(
                div()
                    .w(NUMBERS)
                    .flex_none()
                    .px_2()
                    .text_right()
                    .text_color(theme::muted())
                    .when(self.rows.contains(&ix), |el| el.bg(theme::selection()))
                    .child(number)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event, window, cx| {
                            this.click_number(ix, event, window, cx)
                        }),
                    ),
            )
            // Stands in for the columns scrolled out on the left.
            .child(div().flex_none().w(self.left_of(columns.start) - NUMBERS))
            .children(columns.map(|column| {
                let selected = self.selected == Some((ix, column));
                let editor = self
                    .editor
                    .as_ref()
                    .filter(|editor| editor.at == (ix, column) && !editor.panel);
                let cell = self.cell(ix, column);
                let text: SharedString = match cell {
                    Some(Some(text)) => one_line(text),
                    Some(None) => "NULL".into(),
                    None => "default".into(),
                };
                div()
                    .w(self.widths[column])
                    .h_full()
                    .flex_none()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .border_1()
                    .border_color(if selected { theme::accent() } else { gpui::transparent_black() })
                    .when(self.edits.contains_key(&(ix, column)), |el| el.bg(theme::edited()))
                    .when(self.is_picked(ix, column), |el| el.bg(theme::selection()))
                    .when(!matches!(cell, Some(Some(_))), |el| {
                        el.italic().text_color(theme::muted())
                    })
                    .map(|el| match editor {
                        Some(editor) => el.child(div().mt(px(-4.)).child(editor.field.clone())),
                        None => el.px_2().child(text),
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event, window, cx| {
                            this.click(ix, column, event, window, cx)
                        }),
                    )
            }))
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let offset = self.scroll.0.borrow().base_handle.offset().x;
        let columns = self.visible_columns();
        let left = self.left_of(columns.start);
        div()
            .flex_none()
            .overflow_hidden()
            .bg(theme::raised())
            .border_b_1()
            .border_color(theme::border())
            .child(div().flex().h(px(26.)).ml(offset + left).children(columns.map(|ix| {
                let column = &self.data.columns[ix];
                let arrow = self.sort.filter(|(sorted, _)| *sorted == ix).map(|(_, desc)| match desc {
                    true => icon(include_bytes!("../assets/icons/arrow-down.svg"), 14.),
                    false => icon(include_bytes!("../assets/icons/arrow-up.svg"), 14.),
                });
                div()
                    .id(("column", ix))
                    .role(Role::ColumnHeader)
                    .relative()
                    .flex()
                    .gap_2()
                    .items_center()
                    .w(self.widths[ix])
                    .h_full()
                    .flex_none()
                    .px_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .border_r_1()
                    .border_color(theme::border())
                    .when(column.key, |el| el.text_color(theme::warn()))
                    .child(row().gap_1().child(column.name.clone()).children(arrow))
                    .child(div().text_xs().text_color(theme::muted()).child(column.ty.clone()))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(GridEvent::Sort(ix))))
                    .child(
                        div()
                            .id(("resize", ix))
                            .absolute()
                            .right_0()
                            .top_0()
                            .h_full()
                            .w(px(6.))
                            .cursor_col_resize()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .on_drag(ResizeColumn(cx.entity_id(), ix), |_, _, _, cx| cx.new(|_| Empty)),
                    )
            })))
    }
}

fn width_for(rows: &Rows, ix: usize) -> Pixels {
    let column = &rows.columns[ix];
    let header = column.name.chars().count() + column.ty.chars().count() + 3;
    let cells = rows.rows.iter().take(50).filter_map(|row| row.get(ix)?.as_ref());
    let widest = cells.map(|text| text.chars().take(60).count()).max().unwrap_or(0);
    px((header.max(widest) as f32 * 7.6 + 20.).clamp(70., 420.))
}

/// One line of a block as text that spreadsheets read. They need quotes around what has a tab or a
/// line break in it.
fn to_line(cells: &[Option<Cell>]) -> String {
    let texts = cells.iter().map(|cell| match cell.as_ref().and_then(Option::as_ref) {
        Some(text) if text.contains(['\t', '\n', '\r']) || text.starts_with('"') => {
            format!("\"{}\"", text.replace('"', "\"\""))
        }
        text => text.cloned().unwrap_or_default(),
    });
    texts.collect::<Vec<_>>().join("\t")
}

/// The cells of a block that a spreadsheet copied.
fn from_lines(text: &str) -> Vec<Vec<String>> {
    let mut rest = text.strip_suffix('\n').unwrap_or(text);
    let mut lines = vec![vec![]];
    loop {
        let (cell, length) = quoted(rest).unwrap_or_else(|| {
            let length = rest.find(['\t', '\n']).unwrap_or(rest.len());
            (rest[..length].to_string(), length)
        });
        if let Some(line) = lines.last_mut() {
            line.push(cell);
        }
        match rest.as_bytes().get(length) {
            None => return lines,
            Some(b'\n') => lines.push(vec![]),
            Some(_) => {}
        }
        rest = &rest[length + 1..];
    }
}

/// The cell at the start of `text` and its length there, if its quotes are not part of the value.
fn quoted(text: &str) -> Option<(String, usize)> {
    let mut cell = String::new();
    let mut at = 1;
    let mut rest = text.strip_prefix('"')?;
    let mut needed = false;
    loop {
        let (part, after) = rest.split_once('"')?;
        cell += part;
        at += part.len() + 1;
        needed |= part.contains(['\t', '\n']);
        match after.strip_prefix('"') {
            Some(after) => {
                cell.push('"');
                at += 1;
                needed = true;
                rest = after;
            }
            None => {
                let ends = after.is_empty() || after.starts_with(['\t', '\n']);
                return (ends && needed).then_some((cell, at));
            }
        }
    }
}

/// Cuts long values and shows line breaks as a sign that every font has, because a cell is one line high.
fn one_line(text: &str) -> SharedString {
    let mut short: String = text.chars().take(SHOWN).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    if short.contains(['\n', '\r', '\t']) {
        short = short.replace('\n', "¶").replace(['\r', '\t'], " ");
    }
    short.into()
}

impl Focusable for Grid {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Grid {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.editor.as_ref().filter(|editor| editor.panel).map(|editor| {
            let name = self.data.columns[editor.at.1].name.clone();
            col()
                .flex_none()
                .h(px(200.))
                .border_t_1()
                .border_color(theme::border())
                .child(
                    row()
                        .px_2()
                        .py_1()
                        .child(label(name))
                        .child(div().flex_1())
                        .when(editor.writable, |el| {
                            el.child(primary("keep", "Keep change").on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.commit(cx);
                                    window.focus(&this.focus, cx);
                                },
                            )))
                        })
                        .child(button("close-panel", "Close").on_click(cx.listener(
                            |this, _, window, cx| {
                                this.editor = None;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            },
                        ))),
                )
                .child(div().flex_1().min_h_0().child(editor.field.clone()))
        });
        col()
            .key_context("Grid")
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .font_family(theme::MONO)
            .text_size(px(12.5))
            .on_action(cx.listener(|this, _: &MoveUp, window, cx| this.step(-1, 0, false, window, cx)))
            .on_action(cx.listener(|this, _: &MoveDown, window, cx| this.step(1, 0, false, window, cx)))
            .on_action(cx.listener(|this, _: &MoveLeft, window, cx| this.step(0, -1, false, window, cx)))
            .on_action(cx.listener(|this, _: &MoveRight, window, cx| this.step(0, 1, false, window, cx)))
            .on_action(cx.listener(|this, _: &PageUp, window, cx| this.step(-20, 0, false, window, cx)))
            .on_action(cx.listener(|this, _: &PageDown, window, cx| this.step(20, 0, false, window, cx)))
            .on_action(cx.listener(|this, _: &Edit, window, cx| this.edit(window, cx)))
            .on_action(cx.listener(|this, _: &PickUp, window, cx| this.step(-1, 0, true, window, cx)))
            .on_action(cx.listener(|this, _: &PickDown, window, cx| this.step(1, 0, true, window, cx)))
            .on_action(cx.listener(|this, _: &PickLeft, window, cx| this.step(0, -1, true, window, cx)))
            .on_action(cx.listener(|this, _: &PickRight, window, cx| this.step(0, 1, true, window, cx)))
            .on_action(cx.listener(|this, _: &PickAll, _, cx| {
                let (rows, columns) = (this.row_count(), this.data.columns.len());
                if rows > 0 && columns > 0 && !this.opens {
                    this.rows.clear();
                    this.anchor = (0, 0);
                    this.selected = Some((rows - 1, columns - 1));
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(this.picked().1, cx)))
            .on_action(cx.listener(|this, _: &CopyRow, _, cx| {
                this.copy(0..this.data.columns.len(), cx);
            }))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_action(cx.listener(|this, _: &Duplicate, _, cx| this.duplicate(cx)))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<PickCells>, _, cx| {
                if event.drag(cx).0 == cx.entity_id() {
                    this.drag_to(event.event.position, cx);
                }
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<ResizeColumn>, _, cx| {
                let ResizeColumn(grid, ix) = *event.drag(cx);
                if grid != cx.entity_id() {
                    return;
                }
                let scrolled = this.scroll.0.borrow().base_handle.offset().x;
                let left = event.bounds.left() + scrolled + this.left_of(ix);
                this.widths[ix] = (event.event.position.x - left).max(px(40.));
                cx.notify();
            }))
            .child(self.render_header(cx))
            .child(
                uniform_list(
                    "rows",
                    self.row_count(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        let columns = this.visible_columns();
                        range.map(|ix| this.render_row(ix, columns.clone(), cx)).collect::<Vec<_>>()
                    }),
                )
                .flex_1()
                .min_h_0()
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .track_scroll(&self.scroll),
            )
            .children(panel)
    }
}
