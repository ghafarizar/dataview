use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use gpui::{
    App, ClickEvent, Context, DragMoveEvent, Empty, Entity, EventEmitter, KeyBinding, Subscription, Task, Window, actions, div,
    prelude::*, px, relative,
};
use serde::{Deserialize, Serialize};

use crate::complete::{Names, Suggest};
use crate::config::Kind;
use crate::db::plan::Explained;
use crate::db::source::Source;
use crate::db::{self, Answer, Change, PAGE, Partial, Rows, Sql, Transaction};
use super::plan::PlanView;
use super::table::{edit_tools, review};
use crate::format::format as lay_out;
use crate::grid::{Grid, GridEvent};
use crate::net;
use crate::secondary;
use crate::text::{TextEvent, TextField};
use crate::theme;
use crate::ui::{
    self, Ask, Menu, Status, Work, button, col, confirm, danger, label, primary, toolbar, when_able,
};

actions!(query, [Save, SaveAs, Format]);

/// An open transaction keeps locks that others may wait for, so it ends after this without a statement.
const PATIENCE: Duration = Duration::from_secs(60);

/// The most rows a query shows.
const LIMITS: [(&str, usize); 4] =
    [("100 rows", PAGE), ("500 rows", 500), ("1000 rows", 1000), ("5000 rows", 5000)];

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(secondary!("s"), Save, Some("Query")),
        KeyBinding::new(secondary!("s"), Save, Some("Http")),
        KeyBinding::new(secondary!("shift-s"), SaveAs, Some("Query")),
        KeyBinding::new(secondary!("shift-f"), Format, Some("Query")),
    ]);
}

/// The file a query was opened from or saved to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub path: PathBuf,
    /// Its text when it was last read or written here.
    pub text: String,
}

impl File {
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        const LARGEST: u64 = 5 << 20;
        let place = || format!("Could not open {}", path.display());
        // The editor and the list of open tabs keep the whole text in memory.
        if std::fs::metadata(&path).with_context(place)?.len() > LARGEST {
            bail!("{} is larger than 5 MB, which is too much for the editor", path.display());
        }
        let text = plain(&std::fs::read_to_string(&path).with_context(place)?);
        Ok(Self { path, text })
    }

    pub fn name(&self) -> String {
        name(&self.path)
    }
}

pub fn name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// The saved queries in `folder`, by name.
pub fn list(folder: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let place = || format!("Could not read the saved queries in {}", folder.display());
    let entries = match std::fs::read_dir(folder) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        entries => entries.with_context(place)?,
    };
    let mut paths = vec![];
    for entry in entries {
        let path = entry.with_context(place)?.path();
        if is_query(&path) {
            paths.push(path);
        }
    }
    paths.sort_by_cached_key(|path| name(path).to_lowercase());
    Ok(paths)
}

fn is_query(path: &Path) -> bool {
    path.extension().is_some_and(|end| end == "sql" || end == "cql")
}

fn extension(kind: Kind) -> &'static str {
    if kind == Kind::Scylla { "cql" } else { "sql" }
}

/// Where a query called `wanted` is saved. `old` is its file until now, if it has one.
pub fn place(
    folder: &Path,
    wanted: &str,
    kind: Kind,
    old: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    // These are not allowed in file names on Windows, or have a meaning there or elsewhere.
    let odd = |c: char| c.is_control() || "/\\:*?\"<>|".contains(c);
    if wanted.contains(odd) || wanted.starts_with('.') || wanted.ends_with('.') {
        bail!("A query name cannot contain / \\ : * ? \" < > | or start or end with a dot");
    }
    let wanted = match is_query(Path::new(wanted)) {
        true => wanted.to_string(),
        false => format!("{wanted}.{}", extension(kind)),
    };
    for path in list(folder)? {
        if Some(&*path) != old && name(&path).to_lowercase() == wanted.to_lowercase() {
            bail!("This connection already has a query named {}", name(&path));
        }
    }
    Ok(folder.join(wanted))
}

/// Without the byte order mark and line ends that Windows programs add.
fn plain(text: &str) -> String {
    text.trim_start_matches('\u{feff}').replace("\r\n", "\n")
}

/// Writes a query file. False, with nothing written, if the file is no longer what `known` says.
fn write(path: &Path, text: &str, known: Option<&str>) -> anyhow::Result<bool> {
    let place = || format!("Could not save {}", path.display());
    let disk = match std::fs::read(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        bytes => Some(String::from_utf8_lossy(&bytes.with_context(place)?).into_owned()),
    };
    if let (Some(known), Some(disk)) = (known, &disk)
        && plain(disk) != known
    {
        return Ok(false);
    }
    if let Some(folder) = path.parent() {
        let mut create = std::fs::DirBuilder::new();
        create.recursive(true);
        // Queries can hold secrets, so other users must not see what the app keeps.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create.create(folder).with_context(place)?;
    }
    let windows = disk.is_some_and(|disk| disk.contains("\r\n"));
    let text = if windows { text.replace('\n', "\r\n") } else { text.to_string() };
    std::fs::write(path, text).with_context(place)?;
    Ok(true)
}

/// What a query tab needs to know about its server.
pub struct Server {
    pub db: Sql,
    pub kind: Kind,
    pub read_only: bool,
    /// The schema that needs no prefix.
    pub schema: String,
    pub names: Rc<RefCell<Names>>,
    /// PostgreSQL statements wait for a commit. The same for all tabs of the connection.
    pub manual: Rc<Cell<bool>>,
    /// Where its saved queries are.
    pub folder: PathBuf,
}

pub enum Event {
    /// A query was saved.
    Saved,
    /// The commit mode changed.
    Mode,
}

impl EventEmitter<Event> for QueryView {}

/// An SQL or CQL editor with its result below.
pub struct QueryView {
    server: Server,
    file: Option<File>,
    saving: bool,
    /// Asks for the name of a new saved query.
    ask: Option<Ask>,
    /// Opened on the first run, so an unused tab costs no server connection.
    session: Option<Sql>,
    transaction: Transaction,
    /// When the open transaction is rolled back.
    deadline: Option<Instant>,
    clock: Option<Task<()>>,
    limit: usize,
    menu: Option<Menu<Self>>,
    editor: Entity<TextField>,
    grid: Entity<Grid>,
    /// Where the rows in the grid come from, and the statement that read them.
    source: Option<(Source, String)>,
    /// Rows were changed in the grid in a transaction that is still open.
    changed: bool,
    /// Shown instead of the grid after an EXPLAIN or a trace.
    plan: Option<Entity<PlanView>>,
    /// Share of the height given to the editor.
    split: f32,
    pub status: Status,
    _events: [Subscription; 2],
}

struct Splitter;

/// What to do with the text in the editor.
#[derive(Clone, Copy, PartialEq)]
enum Run {
    One,
    All,
    /// Run it to see what each node does. Only for Scylla, which has no EXPLAIN.
    Trace,
}

impl Work for QueryView {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

impl QueryView {
    pub fn new(
        server: Server,
        mut text: String,
        mut file: Option<File>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut status = Status::default();
        if let Some(file) = &mut file
            && file.text == text
        {
            // Nothing was changed here, so take over what another program changed.
            match File::open(file.path.clone()) {
                Ok(now) => {
                    text.clone_from(&now.text);
                    *file = now;
                }
                Err(err) => status.fail(&err),
            }
        }
        let hint = "Write a query. Ctrl/Cmd+Enter runs the statement at the cursor.";
        let editor = cx.new(|cx| TextField::code(hint, cx));
        editor.update(cx, |editor, cx| editor.set_text(text, cx));
        ui::focus(&editor, window, cx);
        let grid = cx.new(Grid::new);
        let edits = cx.subscribe(&grid, |this, _, event, cx| match event {
            GridEvent::Edited => cx.notify(),
            GridEvent::Refused(why) => {
                this.status.refused(why);
                cx.notify();
            }
            _ => {}
        });
        let events = cx.subscribe_in(&editor, window, |this, _, event, window, cx| {
            match event {
                TextEvent::Submit => this.run(Run::One, window, cx),
                TextEvent::Complete => this.suggest(true, cx),
                TextEvent::Changed => this.suggest(false, cx),
                TextEvent::Cancel => {}
            }
        });
        Self {
            server,
            file,
            saving: false,
            ask: None,
            session: None,
            transaction: Transaction::None,
            deadline: None,
            clock: None,
            limit: PAGE,
            menu: None,
            editor,
            grid,
            source: None,
            changed: false,
            plan: None,
            split: 0.4,
            status,
            _events: [events, edits],
        }
    }

    pub fn file(&self) -> Option<&File> {
        self.file.as_ref()
    }

    /// The file was renamed, or deleted.
    pub fn moved(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.status.say(match &path {
            Some(path) => format!("Renamed to {}", name(path)),
            None => "The file was deleted. This text is no longer saved.".into(),
        });
        self.file = self.file.take().zip(path).map(|(file, path)| File { path, ..file });
        cx.notify();
    }

    /// Closing the tab now would roll something back.
    pub fn in_transaction(&self) -> bool {
        self.transaction != Transaction::None || self.holds() && self.status.busy()
    }

    /// The rows of the result have changes that are not saved.
    pub fn has_changes(&self, cx: &App) -> bool {
        self.grid.read(cx).is_edited()
    }

    fn holds(&self) -> bool {
        self.server.kind == Kind::Postgres && self.server.manual.get()
    }

    fn switch_mode(&mut self, cx: &mut Context<Self>) {
        if self.in_transaction() {
            self.status.fail(&anyhow::anyhow!("Commit or roll back the open transaction first"));
        } else {
            let manual = !self.server.manual.get();
            self.server.manual.set(manual);
            self.status.say(match manual {
                true => "Statements of this connection now wait for Commit, for 1 minute at most",
                false => "Statements of this connection are now saved right away",
            });
            cx.emit(Event::Mode);
        }
        cx.notify();
    }

    /// Also starts the countdown of an open transaction again.
    fn set_transaction(&mut self, transaction: Transaction, window: &mut Window, cx: &mut Context<Self>) {
        self.transaction = transaction;
        self.deadline = (transaction != Transaction::None).then(|| Instant::now() + PATIENCE);
        self.clock = self.deadline.map(|_| {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update_in(cx, Self::tick).is_err() {
                        break;
                    }
                }
            })
        });
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        // A statement that still runs starts the countdown again once it is done.
        if !self.status.busy() && self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.finish(false, true, window, cx);
        }
    }

    /// Lays out the selection, or everything.
    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let mut range = editor.selection();
        if editor.selected_text().trim().is_empty() {
            range = 0..editor.text().len();
        }
        let text = &editor.text()[range.clone()];
        // Spaces around a selection belong to what is next to it.
        range.start += text.len() - text.trim_start().len();
        let text = text.trim();
        range.end = range.start + text.len();
        match lay_out(text, self.server.kind) {
            Ok(new) if new == text => self.status.say("Already formatted"),
            Ok(new) => {
                self.editor.update(cx, |editor, cx| editor.respace(range, &new, window, cx));
                self.status.say("Formatted");
            }
            Err(err) => self.status.fail(&err),
        }
        ui::focus(&self.editor, window, cx);
        cx.notify();
    }

    fn pick_limit(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let menu = Menu::open(event.position(), |this: &mut Self| &mut this.menu, window, cx);
        self.menu = Some(LIMITS.into_iter().fold(menu, |menu, (name, limit)| {
            menu.item(name, move |this, _, cx| {
                this.limit = limit;
                cx.notify();
            })
        }));
    }

    /// `late` if nobody asked for it.
    fn finish(&mut self, commit: bool, late: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else { return };
        let (doing, done) =
            if commit { ("Committing…", "Committed") } else { ("Rolling back…", "Rolled back") };
        let job = async move {
            let result = session.finish(commit).await;
            Ok((result, session.transaction().await.unwrap_or_default()))
        };
        self.work(doing, job, window, cx, move |this, (result, transaction), window, cx| {
            this.set_transaction(transaction, window, cx);
            // What was changed in the rows below was undone, so they show what is not there.
            let stale = std::mem::take(&mut this.changed) && !commit && result.is_ok();
            if stale && !this.has_changes(cx) && let Some((_, sql)) = &this.source {
                let done = if late { "Rolled back, as there was no commit within 1 minute" } else { done };
                return this.execute(vec![sql.clone()], done, window, cx);
            }
            match result {
                Ok(()) if late => this.status.fail(&anyhow::anyhow!(
                    "The open transaction was rolled back, as there was no commit within 1 minute"
                )),
                Ok(()) => this.status.say(done),
                Err(err) => this.status.fail(&err),
            }
        });
    }

    /// The text differs from the file, or there is no file yet.
    pub fn is_edited(&self, cx: &App) -> bool {
        match &self.file {
            Some(file) => file.text != self.text(cx),
            None => !self.text(cx).trim().is_empty(),
        }
    }

    fn suggest(&mut self, asked: bool, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let (start, items) = if asked || editor.typing() || editor.suggesting() {
            let Server { kind, schema, names, .. } = &self.server;
            let suggest = Suggest { kind: *kind, schema, names: &names.borrow() };
            suggest.at(editor.text(), editor.cursor(), asked)
        } else {
            (0, vec![])
        };
        if asked && items.is_empty() {
            self.status.say("No suggestions here");
            cx.notify();
        }
        self.editor.update(cx, |editor, cx| editor.suggest(start, items, cx));
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.file.clone() {
            Some(file) => self.write(file.path, Some(file.text), window, cx),
            None => self.ask_name("", window, cx),
        }
    }

    fn ask(&mut self) -> &mut Option<Ask> {
        &mut self.ask
    }

    fn ask_name(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let then = |this: &mut Self, name: String, window: &mut Window, cx: &mut Context<Self>| {
            match place(&this.server.folder, &name, this.server.kind, None) {
                Ok(path) => this.write(path, None, window, cx),
                Err(err) => {
                    this.status.fail(&err);
                    this.ask_name(&name, window, cx);
                }
            }
        };
        self.ask = Some(Ask::open("Save query as", name, window, cx, Self::ask, then));
        cx.notify();
    }

    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let extension = extension(self.server.kind);
        let old = self.file.as_ref().map(|file| &file.path);
        let folder = old.and_then(|path| path.parent());
        let folder = folder.filter(|folder| *folder != self.server.folder).map(Path::to_path_buf);
        let folder = folder.or_else(dirs::document_dir).or_else(dirs::home_dir).unwrap_or_default();
        let suggested = old.map_or_else(|| format!("query.{extension}"), |path| name(path));
        let picked = cx.prompt_for_new_path(&folder, Some(&suggested));
        cx.spawn_in(window, async move |this, cx| {
            let picked = picked.await;
            this.update_in(cx, |this, window, cx| match picked {
                Ok(Ok(Some(mut path))) => {
                    if path.extension().is_none() {
                        path.set_extension(extension);
                        if path.exists() {
                            // The file dialog asked about the name without the extension.
                            this.status.fail(&anyhow::anyhow!("{} already exists", path.display()));
                            return cx.notify();
                        }
                    }
                    this.write(path, None, window, cx);
                }
                Ok(Err(err)) => {
                    this.status.fail(&err.context("Could not open the file dialog"));
                    cx.notify();
                }
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    /// `known` is what the file should still hold, so that changes by others are not lost.
    fn write(
        &mut self,
        path: PathBuf,
        known: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if std::mem::replace(&mut self.saving, true) {
            return;
        }
        let file = File { path, text: self.text(cx).to_string() };
        let copy = file.clone();
        let job = net::blocking(move || write(&copy.path, &copy.text, known.as_deref()));
        cx.spawn_in(window, async move |this, cx| {
            let written = job.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match written {
                    Ok(true) => {
                        this.status.say(format!("Saved to {}", file.path.display()));
                        this.file = Some(file);
                        cx.emit(Event::Saved);
                    }
                    Ok(false) => {
                        let question = format!("Replace {}?", file.name());
                        let detail = "Another program changed this file after it was opened here. \
                                      Those changes will be lost.";
                        confirm(&question, detail, "Replace", window, cx, |this, window, cx| {
                            this.write(file.path, None, window, cx)
                        });
                    }
                    Err(err) => this.status.fail(&err),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn text<'a>(&self, cx: &'a App) -> &'a str {
        self.editor.read(cx).text()
    }

    /// Runs the selection, the whole script, or the statement the cursor is in.
    fn run(&mut self, how: Run, window: &mut Window, cx: &mut Context<Self>) {
        if self.status.busy() {
            return;
        }
        // Also takes what is still being typed in a cell.
        if !self.grid.update(cx, |grid, cx| grid.changes(cx)).is_empty() {
            self.status.fail(&anyhow::anyhow!("Save or discard your changes to the rows first"));
            return cx.notify();
        }
        if self.session.is_none() {
            // Kept before anything runs on it, because cancelling needs it.
            let db = self.server.db.clone();
            let job = async move { db.session().await };
            return self.work("Connecting…", job, window, cx, move |this, session, window, cx| {
                this.session = Some(session);
                this.run(how, window, cx);
            });
        }
        let all = how == Run::All;
        let editor = self.editor.read(cx);
        let selected = !all && !editor.selected_text().trim().is_empty();
        let text = if selected { editor.selected_text() } else { editor.text() };
        let mut ranges = db::split(text);
        if !all && !selected {
            // The cursor right after a `;` still means the statement before it.
            let cursor = editor.cursor();
            let at = ranges.iter().position(|range| cursor <= range.end + 1);
            let at = at.unwrap_or(ranges.len().saturating_sub(1));
            ranges = ranges.into_iter().skip(at).take(1).collect();
        }
        let statements: Vec<String> =
            ranges.into_iter().map(|range| text[range].trim().to_string()).collect();
        let total = statements.len();
        if total == 0 {
            return;
        }
        ui::focus(&self.editor, window, cx);
        if how == Run::Trace {
            return self.trace(statements, window, cx);
        }
        self.changed = false;
        self.execute(statements, "", window, cx);
    }

    /// `done` is what was done before, shown in front of the result.
    fn execute(
        &mut self,
        statements: Vec<String>,
        done: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session.clone().filter(|_| !self.status.busy()) else { return };
        self.lock(true, cx);
        let (total, look) = (statements.len(), !self.server.read_only);
        // Reading the rows again must not open a transaction that nobody asked for.
        let (hold, limit) = (self.holds() && done.is_empty(), self.limit);
        let started = Instant::now();
        let job = async move {
            let mut last = Ok(Answer::Rows(Rows::default()));
            for (ix, statement) in statements.iter().enumerate() {
                last = session.query(statement, hold, limit).await;
                if let Err(err) = last {
                    let place = format!("Statement {} of {total} failed", ix + 1);
                    last = Err(if total > 1 { err.context(place) } else { err });
                    break;
                }
            }
            let mut source = None;
            if let (Ok(Answer::Rows(rows)), Some(sql), true) = (&last, statements.last(), look) {
                // Not knowing only means that the rows cannot be edited.
                source = session.source(sql, rows).await.ok().flatten().map(|source| (source, sql.clone()));
            }
            // Fails if the connection is lost, and then the transaction is gone too.
            Ok((last, source, session.transaction().await.unwrap_or_default()))
        };
        self.work("Running…", job, window, cx, move |this, (result, source, transaction), window, cx| {
            this.lock(false, cx);
            let raw = this.plan.take().is_some_and(|plan| plan.read(cx).raw);
            this.set_transaction(transaction, window, cx);
            let script = if total > 1 { format!(" · last of {total} statements") } else { String::new() };
            let rows = match result {
                Ok(Answer::Rows(rows)) => rows,
                Ok(Answer::Explained(shown)) => {
                    let what = match &shown {
                        Explained::Plan(Some(plan), _) if !plan.ran() => "Plan only, the statement did not run",
                        Explained::Plan(Some(_), _) if this.server.kind == Kind::Postgres => {
                            "The statement ran, and its changes were rolled back"
                        }
                        Explained::Plan(Some(_), _) => "The statement ran",
                        _ => "Explained, nothing was changed",
                    };
                    this.status.say(format!("{what}{script} · {:.0?}", started.elapsed()));
                    this.plan = Some(cx.new(|cx| PlanView::new(shown, raw, cx)));
                    // Nothing can be saved from behind the plan.
                    return this.show(Rows::default(), None, cx);
                }
                Err(err) => {
                    // An older result next to the error would look like the answer.
                    this.show(Rows::default(), None, cx);
                    return this.status.fail(&err);
                }
            };
            let count = rows.rows.len();
            let text = match rows.columns.is_empty() {
                true => rows.note.clone(),
                false if rows.more && LIMITS.iter().any(|(_, more)| *more > limit) => {
                    format!("First {count} rows. Pick a higher limit next to Run to see more")
                }
                false if rows.more => format!("First {count} rows, more were left out"),
                false => ui::count(count, "rows"),
            };
            let done = if done.is_empty() { String::new() } else { format!("{done} · ") };
            let hint = match &source {
                Some(_) if this.server.kind == Kind::ClickHouse => String::new(),
                Some((source, _)) if !source.missing.is_empty() => {
                    format!(" · add {} to the query to edit rows", source.missing.join(", "))
                }
                Some((source, _)) if !source.columns.iter().any(|column| column.key) => {
                    " · no primary key, so rows cannot be edited".into()
                }
                _ => String::new(),
            };
            this.status.say(format!("{done}{text}{script} · {:.0?}{hint}", started.elapsed()));
            this.show(rows, source, cx);
        });
    }

    fn lock(&mut self, locked: bool, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, _| grid.locked = locked);
    }

    fn show(&mut self, mut rows: Rows, source: Option<(Source, String)>, cx: &mut Context<Self>) {
        let mut writable = false;
        if let Some((source, _)) = &source {
            for (shown, column) in rows.columns.iter_mut().zip(&source.columns) {
                *shown = db::Column { name: std::mem::take(&mut shown.name), ..column.clone() };
            }
            // ClickHouse matches on all columns, and checks that this finds one row.
            writable = self.server.kind == Kind::ClickHouse
                || source.missing.is_empty() && source.columns.iter().any(|column| column.key);
        }
        self.source = source;
        self.grid.update(cx, |grid, cx| {
            grid.writable = writable;
            grid.set(rows, cx);
        });
    }

    /// Saves the changes to the rows of the result.
    fn save_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status.busy() {
            return;
        }
        let (Some((source, _)), Some(session)) = (&self.source, &self.session) else { return };
        let changes = self.grid.update(cx, |grid, cx| grid.changes(cx));
        let changes: Vec<Change> = changes.into_iter().map(|(_, change)| change).collect();
        if changes.is_empty() {
            return;
        }
        let held = self.holds() || self.transaction != Transaction::None;
        let review = review(session, &source.table, &source.columns, &changes, held);
        let (statements, question, detail) = match review {
            Ok(review) => review,
            Err(err) => {
                self.status.fail(&err);
                return cx.notify();
            }
        };
        confirm(&question, &detail, "Run", window, cx, |this, window, cx| {
            // The countdown may have ended the transaction while the question was open.
            let Some(session) = this.session.clone().filter(|_| !this.status.busy()) else { return };
            let hold = this.holds();
            this.lock(true, cx);
            let job = async move {
                let result = session.apply_here(statements, hold).await;
                Ok((result, session.transaction().await.unwrap_or_default()))
            };
            this.work("Saving…", job, window, cx, |this, (result, transaction), window, cx| {
                this.lock(false, cx);
                this.set_transaction(transaction, window, cx);
                if let Err(err) = result {
                    if let Some(partial) = err.downcast_ref::<Partial>() {
                        this.grid.update(cx, |grid, cx| grid.saved(partial.saved, cx));
                    }
                    return this.status.fail(&err);
                }
                this.grid.update(cx, |grid, cx| grid.discard(cx));
                let open = transaction != Transaction::None;
                this.changed = open;
                let done = if open { "Changed, waits for Commit" } else { "Saved" };
                if let Some((_, sql)) = &this.source {
                    this.execute(vec![sql.clone()], done, window, cx);
                }
            });
        });
    }

    fn trace(&mut self, mut statements: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(statement), true) = (statements.pop(), statements.is_empty()) else {
            self.status.fail(&anyhow::anyhow!("Select one statement to trace"));
            return cx.notify();
        };
        let reads = ["select", "list", "describe", "desc"].contains(&&*db::first_word(&statement));
        if !reads {
            let detail = "Tracing runs the statement, and Scylla cannot undo it.";
            return confirm("Run and trace this statement?", detail, "Run", window, cx, move |this, window, cx| {
                this.show_trace(statement, window, cx)
            });
        }
        self.show_trace(statement, window, cx);
    }

    fn show_trace(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone().filter(|_| !self.status.busy()) else { return };
        let started = Instant::now();
        // An error must not hide behind an older trace.
        self.plan = None;
        self.show(Rows::default(), None, cx);
        let job = async move { session.trace(&sql).await };
        self.work("Tracing…", job, window, cx, move |this, trace, _, cx| {
            let what = "The statement ran. Times count from the start on each node";
            this.status.say(format!("{what} · {:.0?}", started.elapsed()));
            this.plan = Some(cx.new(|cx| PlanView::new(Explained::Trace(trace), false, cx)));
        });
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        let session = match self.session.clone() {
            Some(session) if !matches!(session, Sql::Cql(_)) => session,
            other => {
                self.status.stop();
                self.lock(false, cx);
                self.status.say(match other {
                    Some(_) => "Stopped waiting. Scylla may still finish the statement.",
                    None => "Stopped",
                });
                return cx.notify();
            }
        };
        // The running job then ends by itself with the server's "cancelled" error.
        let cancel = net::run(async move { session.cancel().await });
        cx.spawn(async move |this, cx| {
            if let Err(err) = cancel.await {
                this.update(cx, |this, cx| {
                    this.status.fail(&err.context("Could not cancel"));
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }
}

impl Render for QueryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let trace = (self.server.kind == Kind::Scylla).then(|| {
            button("trace", "Trace")
                .tooltip(ui::tip("Run the statement and show what each node did"))
                .on_click(cx.listener(|this, _, window, cx| this.run(Run::Trace, window, cx)))
        });
        let (manual, transaction) = (self.holds(), self.transaction);
        let mode = (self.server.kind == Kind::Postgres).then(|| {
            let (name, what) = match manual {
                true => ("Commit: manual", "Changes wait for Commit, for 1 minute at most. Click to save every statement right away"),
                false => ("Commit: auto", "Every statement is saved right away. Click to commit by hand"),
            };
            button("mode", name)
                .tooltip(ui::tip(what))
                .on_click(cx.listener(|this, _, _, cx| this.switch_mode(cx)))
        });
        // Also for a BEGIN typed by hand.
        let finish = (manual || transaction != Transaction::None).then(|| {
            let idle = !self.status.busy();
            let commit = cx.listener(|this: &mut Self, _, window, cx| this.finish(true, false, window, cx));
            let undo = cx.listener(|this: &mut Self, _, window, cx| this.finish(false, false, window, cx));
            [
                when_able(button("commit", "Commit"), idle && transaction == Transaction::Open, commit),
                when_able(danger("rollback", "Rollback"), idle && transaction != Transaction::None, undo),
            ]
        });
        let left = self.deadline.filter(|_| !self.status.busy());
        let left = left.map(|at| at.saturating_duration_since(Instant::now()).as_secs_f32().ceil());
        let ends = left.map_or(String::new(), |left| format!(", rolls back in {left} s"));
        let hint = match transaction {
            Transaction::None => label("Run takes the selection, or the statement at the cursor"),
            Transaction::Open => {
                let soon = left.is_some_and(|left| left <= 10.);
                let color = if soon { theme::danger() } else { theme::warn() };
                label(format!("Transaction open{ends}")).text_color(color)
            }
            Transaction::Failed => {
                label(format!("Transaction failed{ends}")).text_color(theme::danger())
            }
        };
        let result = match &self.plan {
            Some(plan) => plan.clone().into_any_element(),
            None => {
                let save = cx.listener(|this: &mut Self, _, window, cx| this.save_rows(window, cx));
                let tools = self.grid.read(cx).writable;
                let tools = tools.then(|| edit_tools(&self.grid, !self.status.busy(), save, cx));
                let grid = div().flex_1().min_h_0().child(self.grid.clone());
                col().size_full().children(tools).child(grid).into_any_element()
            }
        };
        let tools = toolbar()
            .child(
                primary("run", "Run")
                    .on_click(cx.listener(|this, _, window, cx| this.run(Run::One, window, cx))),
            )
            .child(
                button("run-all", "Run all")
                    .on_click(cx.listener(|this, _, window, cx| this.run(Run::All, window, cx))),
            )
            .child(
                button("limit", format!("{} rows", self.limit))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(ui::arrow(true))
                    .on_click(cx.listener(|this, event, window, cx| this.pick_limit(event, window, cx))),
            )
            .children(trace)
            .children(mode)
            .children(finish.into_iter().flatten())
            .when(self.status.busy(), |el| {
                el.child(
                    danger("cancel", "Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                )
            })
            .child(hint.flex_1().min_w_0().truncate())
            .child(
                button("format", "Format")
                    .tooltip(ui::tip("Lay out the selection, or everything (Ctrl/Cmd+Shift+F)"))
                    .on_click(cx.listener(|this, _, window, cx| this.format(window, cx))),
            )
            .child(
                button("save", "Save")
                    .tooltip(ui::tip("Save the query (Ctrl/Cmd+S). With Shift: to a file elsewhere"))
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            );
        let split = col()
            .id("split")
            .flex_1()
            .min_h_0()
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<Splitter>, _, cx| {
                let bounds = event.bounds;
                let at = (event.event.position.y - bounds.top()) / bounds.size.height;
                this.split = at.clamp(0.1, 0.9);
                cx.notify();
            }))
            .child(div().h(relative(self.split)).flex_none().child(self.editor.clone()))
            .child(
                div()
                    .id("splitter")
                    .flex_none()
                    .h(px(5.))
                    .bg(theme::raised())
                    .cursor_row_resize()
                    .on_drag(Splitter, |_, _, _, cx| cx.new(|_| Empty)),
            )
            .child(div().flex_1().min_h_0().child(result));
        col()
            .key_context("Query")
            .on_action(cx.listener(|this, _: &Save, window, cx| this.save(window, cx)))
            .on_action(cx.listener(|this, _: &Format, window, cx| this.format(window, cx)))
            .on_action(cx.listener(|this, _: &SaveAs, window, cx| this.save_as(window, cx)))
            .size_full()
            .child(tools)
            .children(self.ask.as_ref().map(Ask::render)).child(split).child(self.status.bar())
            .children(self.menu.as_ref().map(|menu| menu.render(cx)))
    }
}
