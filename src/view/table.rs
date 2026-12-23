use gpui::{App, ClickEvent, Context, Div, Entity, Subscription, Window, div, prelude::*, px};

use crate::db::{Change, Column, Object, PAGE, Partial, Sql, Statement, Table};
use crate::grid::{Grid, GridEvent};
use crate::text::{TextEvent, TextField};
use crate::view::object::ObjectView;
use crate::ui::{
    Status, Work, button, choice, col, confirm, count, danger, label, preview, primary, tip, toolbar,
    when_able,
};

/// The buttons that stage changes in a grid, and those that end it.
pub(super) fn edit_tools(
    grid: &Entity<Grid>,
    idle: bool,
    save: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    let on = |act: fn(&mut Grid, &mut Window, &mut Context<Grid>)| {
        let grid = grid.clone();
        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
            grid.update(cx, |grid, cx| act(grid, window, cx))
        }
    };
    let (grows, edited) = (grid.read(cx).can_grow(), grid.read(cx).is_edited());
    toolbar()
        .when(grows, |el| {
            let duplicate = button("duplicate", "Duplicate row")
                .tooltip(tip("Copies the selected rows as new ones (Ctrl/Cmd+D)"));
            el.child(when_able(button("add", "Add row"), idle, on(Grid::add_row)))
                .child(when_able(duplicate, idle, on(|grid, _, cx| grid.duplicate(cx))))
        })
        .child(when_able(danger("delete", "Delete row"), idle, on(|grid, _, cx| grid.toggle_delete(cx))))
        .child(when_able(button("null", "Set NULL"), idle, on(|grid, _, cx| grid.set_null(cx))))
        .child(div().flex_1())
        .when(edited, |el| {
            el.child(when_able(button("discard", "Discard"), idle, on(|grid, _, cx| grid.discard(cx))))
                .child(when_able(primary("save-rows", "Review and save"), idle, save))
        })
}

/// The statements for staged changes, with the question to ask before they run and its details.
/// `held` if they wait for a commit.
pub(super) fn review(
    db: &Sql,
    table: &Table,
    columns: &[Column],
    changes: &[Change],
    held: bool,
) -> anyhow::Result<(Vec<Statement>, String, String)> {
    let statements = db.statements(table, columns, changes)?;
    let lines: Vec<_> = statements.iter().map(|statement| statement.sql.clone()).collect();
    let run = count(lines.len(), "statements");
    let question = match db {
        Sql::Pg(_) if held => format!("Run {run}? Click Commit afterwards to keep the changes."),
        Sql::Pg(_) => format!("Run {run} in one transaction?"),
        Sql::Cql(_) if statements.iter().all(|statement| statement.batch) => {
            format!("Run {run} as one batch? This cannot be rolled back.")
        }
        _ => format!("Run {run} one by one? This cannot be rolled back."),
    };
    Ok((statements, question, preview(&lines)))
}

/// Rows of one table, with filter, sort, paging and staged edits.
pub struct TableView {
    db: Sql,
    table: Table,
    read_only: bool,
    columns: Vec<Column>,
    offset: usize,
    sort: Option<(usize, bool)>,
    object: Object,
    /// Columns, indexes, DDL and so on. Made when first asked for.
    details: Option<Entity<ObjectView>>,
    structure: bool,
    filter: Entity<TextField>,
    grid: Entity<Grid>,
    pub status: Status,
    _events: [Subscription; 2],
}

impl Work for TableView {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

impl TableView {
    pub fn new(
        db: Sql,
        object: Object,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hint = match db {
            Sql::Cql(_) => "Filter, e.g. id = 1 (add ALLOW FILTERING for other columns)",
            _ => "Filter, e.g. id > 100 AND name LIKE 'a%'",
        };
        let filter = cx.new(|cx| TextField::line(hint, cx));
        let grid = cx.new(Grid::new);
        let events = [
            cx.subscribe_in(&filter, window, |this, _, event, window, cx| {
                if matches!(event, TextEvent::Submit) {
                    this.go(0, window, cx);
                }
            }),
            cx.subscribe_in(&grid, window, |this, _, event, window, cx| match event {
                GridEvent::Sort(column) if this.db.sortable() => {
                    let previous = this.sort;
                    this.sort = match this.sort {
                        Some((ix, false)) if ix == *column => Some((ix, true)),
                        Some((ix, true)) if ix == *column => None,
                        _ => Some((*column, false)),
                    };
                    if !this.go(0, window, cx) {
                        this.sort = previous;
                    }
                }
                GridEvent::Edited => cx.notify(),
                GridEvent::Refused(why) => {
                    this.status.refused(why);
                    cx.notify();
                }
                _ => {}
            }),
        ];
        let mut this = Self {
            db,
            table: object.table(),
            object,
            read_only,
            columns: vec![],
            offset: 0,
            sort: None,
            details: None,
            structure: false,
            filter,
            grid,
            status: Status::default(),
            _events: events,
        };
        this.load(window, cx);
        this
    }

    pub fn is_edited(&self, cx: &App) -> bool {
        self.grid.read(cx).is_edited()
    }

    /// Loads another page, unless that would throw away staged edits.
    fn go(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.status.busy() {
            return false;
        }
        if self.is_edited(cx) {
            self.status.fail(&anyhow::anyhow!("Save or discard your changes first"));
            cx.notify();
            return false;
        }
        self.offset = offset;
        self.load(window, cx);
        true
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (db, table) = (self.db.clone(), self.table.clone());
        let filter = self.filter.read(cx).text().to_string();
        let (sort, offset) = (self.sort, self.offset);
        let known = self.columns.clone();
        let job = async move {
            // Read again every time: the table may have changed since the last page.
            let columns = db.describe(&table).await?;
            let sort = sort.filter(|_| known == columns);
            let rows = db.page(&table, &columns, &filter, sort, offset).await?;
            Ok((columns, rows, sort))
        };
        self.work("Loading…", job, window, cx, |this, (columns, rows, sort), _, cx| {
            this.sort = sort;
            let has_key = columns.iter().any(|column| column.key);
            this.columns = columns;
            // ClickHouse matches on all columns, so it can edit without a declared key.
            let writable = !this.read_only
                && !this.table.view
                && (has_key || matches!(this.db, Sql::Ch(_)));
            let (count, more, offset) = (rows.rows.len(), rows.more, this.offset);
            this.grid.update(cx, |grid, cx| {
                grid.offset = offset;
                grid.sort = sort;
                grid.writable = writable;
                grid.set(rows, cx);
            });
            let range = match count {
                0 => "No rows".into(),
                _ => format!("Rows {} to {}", offset + 1, offset + count),
            };
            let follow = if more { ", more follow" } else { "" };
            let why = if writable {
                ""
            } else if this.read_only {
                " · read-only connection"
            } else if this.table.view {
                " · views cannot be edited"
            } else {
                " · no primary key, so rows cannot be edited"
            };
            this.status.say(format!("{range}{follow}{why}"));
        });
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status.busy() {
            return;
        }
        let changes = self.grid.update(cx, |grid, cx| grid.changes(cx));
        let changes: Vec<Change> = changes.into_iter().map(|(_, change)| change).collect();
        if changes.is_empty() {
            return;
        }
        let review = review(&self.db, &self.table, &self.columns, &changes, false);
        let (statements, question, detail) = match review {
            Ok(review) => review,
            Err(err) => {
                self.status.fail(&err);
                return cx.notify();
            }
        };
        confirm(&question, &detail, "Run", window, cx, |this, window, cx| {
            let db = this.db.clone();
            let job = async move { Ok(db.apply(statements).await) };
            this.grid.update(cx, |grid, _| grid.locked = true);
            this.work("Saving…", job, window, cx, |this, result, window, cx| {
                this.grid.update(cx, |grid, cx| {
                    grid.locked = false;
                    match &result {
                        Ok(()) => grid.discard(cx),
                        Err(err) => {
                            if let Some(partial) = err.downcast_ref::<Partial>() {
                                grid.saved(partial.saved, cx);
                            }
                        }
                    }
                });
                match result {
                    Ok(()) => this.load(window, cx),
                    Err(err) => this.status.fail(&err),
                }
            });
        });
    }
}

impl Render for TableView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let grid = self.grid.read(cx);
        let (writable, more) = (grid.writable, grid.data().more);
        let offset = self.offset;
        let data = cx.listener(|this: &mut Self, _, _, cx| {
            this.structure = false;
            cx.notify();
        });
        let structure = cx.listener(|this: &mut Self, _, window, cx| {
            this.structure = true;
            if this.details.is_none() {
                let (db, object) = (this.db.clone(), this.object.clone());
                this.details = Some(cx.new(|cx| ObjectView::new(db, object, window, cx)));
            }
            cx.notify();
        });
        let tools = toolbar()
            .child(choice("data", "Data", !self.structure).on_click(data))
            .child(choice("structure", "Structure", self.structure).on_click(structure));
        if let Some(details) = self.details.as_ref().filter(|_| self.structure) {
            return col()
                .size_full()
                .child(tools)
                .child(div().flex_1().min_h_0().child(details.clone()));
        }
        let tools = tools
            .child(label("WHERE"))
            .child(div().flex_1().min_w(px(180.)).child(self.filter.clone()))
            .child(button("refresh", "Refresh").on_click(cx.listener(
                |this, _, window, cx| {
                    this.go(this.offset, window, cx);
                },
            )))
            .when(offset > 0, |el| {
                el.child(button("previous", "Previous").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.go(this.offset.saturating_sub(PAGE), window, cx);
                    },
                )))
            })
            .when(more, |el| {
                el.child(button("next", "Next").on_click(cx.listener(|this, _, window, cx| {
                    this.go(this.offset + PAGE, window, cx);
                })))
            });
        // Changes made while a save or a reload runs would be lost.
        let idle = !self.status.busy();
        let save = cx.listener(|this: &mut Self, _, window, cx| this.save(window, cx));
        let edit = edit_tools(&self.grid, idle, save, cx);
        col()
            .size_full()
            .child(tools)
            .when(writable, |el| el.child(edit))
            .child(div().flex_1().min_h_0().child(self.grid.clone()))
            .child(self.status.bar())
    }
}
