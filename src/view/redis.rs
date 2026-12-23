use std::ops::Range;

use anyhow::anyhow;
use gpui::{
    App, Context, Div, Entity, ScrollHandle, Subscription, UniformListScrollHandle, Window, div,
    prelude::*, px, uniform_list,
};

use crate::db::Rows;
use crate::db::redis::{
    Cursor, Key, KeyView, Redis, commands, describe, empty_view, set_text, show,
};
use crate::grid::{Grid, GridEvent};
use crate::text::{TextEvent, TextField};
use crate::theme;
use crate::ui::{
    self, Ask, Status, Work, button, choice, col, confirm, danger, label, preview, primary, row,
    toolbar, when_able,
};

const TYPES: [&str; 5] = ["string", "hash", "list", "set", "zset"];

/// Keys on the left, the open key on the right, and a console below.
pub struct RedisView {
    db: Redis,
    read_only: bool,
    pattern: Entity<TextField>,
    keys: Vec<Key>,
    next: Option<Cursor>,
    key_scroll: UniformListScrollHandle,
    open: Option<(Vec<u8>, KeyView)>,
    grid: Entity<Grid>,
    value: Entity<TextField>,
    ask: Option<Ask>,
    new_type: &'static str,
    console: Option<Redis>,
    console_open: bool,
    console_input: Entity<TextField>,
    /// Lines with a flag for errors.
    console_log: Vec<(String, bool)>,
    console_scroll: ScrollHandle,
    pub status: Status,
    _events: Vec<Subscription>,
}

impl Work for RedisView {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

fn ask_slot(this: &mut RedisView) -> &mut Option<Ask> {
    &mut this.ask
}

fn command(name: &str, key: &[u8]) -> redis::Cmd {
    let mut command = redis::cmd(name);
    command.arg(key);
    command
}

impl RedisView {
    pub fn new(db: Redis, read_only: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pattern = cx.new(|cx| TextField::line("Key pattern, e.g. user:*", cx));
        let console_input = cx.new(|cx| TextField::line("Command, e.g. HGETALL user:1", cx));
        let grid = cx.new(Grid::new);
        let value = cx.new(|cx| TextField::area("", cx));
        let events = vec![
            cx.subscribe_in(&pattern, window, |this, _, event, window, cx| {
                if matches!(event, TextEvent::Submit) {
                    this.scan(true, window, cx);
                }
            }),
            cx.subscribe_in(&console_input, window, |this, _, event, window, cx| {
                if matches!(event, TextEvent::Submit) {
                    this.run_command(window, cx);
                }
            }),
            cx.subscribe(&grid, |this, _, event, cx| match event {
                GridEvent::Edited => cx.notify(),
                GridEvent::Refused(why) => {
                    this.status.refused(why);
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe_in(&value, window, |this, _, event, window, cx| match event {
                TextEvent::Changed | TextEvent::Complete => cx.notify(),
                TextEvent::Submit => this.save(window, cx),
                TextEvent::Cancel => {}
            }),
        ];
        let mut this = Self {
            db,
            read_only,
            pattern,
            keys: vec![],
            next: None,
            key_scroll: UniformListScrollHandle::new(),
            open: None,
            grid,
            value,
            ask: None,
            new_type: "string",
            console: None,
            console_open: false,
            console_input,
            console_log: vec![],
            console_scroll: ScrollHandle::new(),
            status: Status::default(),
            _events: events,
        };
        this.scan(true, window, cx);
        this
    }

    pub fn is_edited(&self, cx: &App) -> bool {
        let Some((_, view)) = &self.open else { return false };
        if view.is_text() {
            let before = view.rows.first().map(|row| show(&row[0])).unwrap_or_default();
            return self.value.read(cx).text() != before;
        }
        self.grid.read(cx).is_edited()
    }

    /// False while busy or while leaving the open key would lose edits.
    fn may_leave(&mut self, cx: &mut Context<Self>) -> bool {
        if self.status.busy() {
            return false;
        }
        if self.is_edited(cx) {
            self.fail("Save or discard your changes to this key first", cx);
            return false;
        }
        true
    }

    fn fail(&mut self, message: &'static str, cx: &mut Context<Self>) {
        self.status.fail(&anyhow!(message));
        cx.notify();
    }

    fn scan(&mut self, fresh: bool, window: &mut Window, cx: &mut Context<Self>) {
        let from = if fresh { Some(Cursor::default()) } else { self.next };
        let Some(from) = from else { return };
        let db = self.db.clone();
        let pattern = self.pattern.read(cx).text().trim().to_string();
        let job = async move { db.scan(&pattern, from).await };
        self.work("Scanning…", job, window, cx, move |this, (keys, next), _, _| {
            if fresh {
                this.keys.clear();
            }
            this.keys.extend(keys);
            this.keys.sort_by(|a, b| a.name.cmp(&b.name));
            this.keys.dedup_by(|a, b| a.name == b.name);
            this.next = next;
            let more = if next.is_some() { ", more follow" } else { "" };
            this.status.say(format!("{}{more}", ui::count(this.keys.len(), "keys")));
        });
    }

    fn load(&mut self, key: Vec<u8>, window: &mut Window, cx: &mut Context<Self>) {
        let (db, name) = (self.db.clone(), key.clone());
        let job = async move { db.view(&name).await };
        self.work("Loading…", job, window, cx, |this, view, _, cx| this.show(key, view, cx));
    }

    fn show(&mut self, key: Vec<u8>, view: KeyView, cx: &mut Context<Self>) {
        // Escaped bytes would be saved back as plain text, so binary values stay read-only.
        let binary = view.rows.iter().flatten().any(|cell| std::str::from_utf8(cell).is_err());
        let writable = !self.read_only && view.complete && !binary;
        if view.is_text() {
            let text = view.rows.first().map(|row| show(&row[0])).unwrap_or_default();
            self.value.update(cx, |field, cx| {
                field.set_text(text, cx);
                field.set_read_only(!writable);
            });
        } else {
            let cells = |row: &Vec<Vec<u8>>| row.iter().map(|cell| Some(show(cell))).collect();
            let rows = Rows {
                columns: view.columns.clone(),
                rows: view.rows.iter().map(cells).collect(),
                ..Default::default()
            };
            self.grid.update(cx, |grid, cx| {
                grid.writable = writable;
                grid.set(rows, cx);
            });
        }
        let unit = match view.ty.as_str() {
            "string" => "bytes",
            "ReJSON-RL" => "JSON document",
            _ => "entries",
        };
        let note = if !view.is_text() && view.rows.len() < view.total {
            format!(", first {} shown", view.rows.len())
        } else if !view.complete {
            ", cut off at 1 MB and not editable".into()
        } else if binary {
            ", binary and not editable".into()
        } else {
            String::new()
        };
        self.status.say(format!("{} {unit}{note}", view.total));
        self.open = Some((key, view));
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status.busy() || self.read_only {
            return;
        }
        let Some((key, view)) = &self.open else { return };
        let key = key.clone();
        let list = if view.is_text() {
            Ok(vec![set_text(&key, &view.ty, self.value.read(cx).text())])
        } else {
            let changes = self.grid.update(cx, |grid, cx| grid.changes(cx));
            let (at, changes): (Vec<_>, Vec<_>) = changes.into_iter().unzip();
            let raw: Vec<_> = at.iter().map(|ix| ix.map(|ix| view.rows[ix].clone())).collect();
            commands(&key, &view.ty, &changes, &raw)
        };
        let list = match list {
            Ok(list) if list.is_empty() => return,
            Ok(list) => list,
            Err(err) => {
                self.status.fail(&err);
                return cx.notify();
            }
        };
        let lines: Vec<_> = list.iter().map(describe).collect();
        let question = format!("Run {} as one step?", ui::count(lines.len(), "commands"));
        confirm(&question, &preview(&lines), "Run", window, cx, |this, window, cx| {
            let (db, name) = (this.db.clone(), key.clone());
            let job = async move {
                db.apply(list).await?;
                // Removing the last entry removes the key too, which is not an error.
                Ok(db.view(&name).await.ok())
            };
            this.work("Saving…", job, window, cx, |this, view, _, cx| match view {
                Some(view) => {
                    this.list_key(&key, &view.ty);
                    this.show(key, view, cx);
                }
                None => {
                    this.close_key(cx);
                    this.status.say("Saved. The key is empty now, so Redis removed it.");
                }
            });
        });
    }

    fn list_key(&mut self, name: &[u8], ty: &str) {
        if let Err(at) = self.keys.binary_search_by(|key| key.name.as_slice().cmp(name)) {
            self.keys.insert(at, Key { name: name.into(), ty: ty.into() });
        }
    }

    fn close_key(&mut self, cx: &mut Context<Self>) {
        if let Some((name, _)) = self.open.take() {
            self.keys.retain(|key| key.name != name);
        }
        cx.notify();
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, _)) = &self.open else { return };
        let delete = command("DEL", key);
        let question = format!("Delete the key {}?", show(key));
        confirm(&question, "This cannot be undone.", "Delete", window, cx, |this, window, cx| {
            let db = this.db.clone();
            let job = async move { db.apply(vec![delete]).await };
            this.work("Deleting…", job, window, cx, |this, _, _, cx| {
                this.close_key(cx);
                this.status.say("Deleted");
            });
        });
    }

    fn change_expiry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        let Some((key, view)) = &self.open else { return };
        let key = key.clone();
        let now = view.ttl.map(|ttl| ttl.to_string()).unwrap_or_default();
        let title = "Expire after seconds, or - for never";
        self.ask = Some(Ask::open(title, &now, window, cx, ask_slot, |this, text, window, cx| {
            let change = if text == "-" {
                command("PERSIST", &key)
            } else {
                // Redis deletes the key at once for zero or less.
                let Some(seconds) = text.parse::<u64>().ok().filter(|seconds| *seconds > 0) else {
                    return this.fail("Enter a number of seconds above 0, or -", cx);
                };
                let mut change = command("EXPIRE", &key);
                change.arg(seconds);
                change
            };
            let db = this.db.clone();
            let job = async move { db.apply(vec![change]).await };
            this.work("Saving…", job, window, cx, |this, _, window, cx| {
                this.load(key, window, cx)
            });
        }));
        cx.notify();
    }

    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        let Some((key, _)) = &self.open else { return };
        let old = key.clone();
        let Ok(name) = String::from_utf8(old.clone()) else {
            return self.fail("Keys with binary names cannot be renamed here", cx);
        };
        self.ask = Some(Ask::open("Rename to", &name, window, cx, ask_slot, |this, text, window, cx| {
            let new = text.into_bytes();
            if old == new {
                return;
            }
            let (db, name) = (this.db.clone(), new.clone());
            let job = async move {
                // Plain RENAME would silently replace an existing key.
                let mut rename = command("RENAMENX", &old);
                rename.arg(&name);
                db.apply(vec![rename]).await?;
                if db.view(&old).await.is_ok() {
                    anyhow::bail!("Not renamed, a key with that name already exists");
                }
                db.view(&name).await
            };
            this.work("Renaming…", job, window, cx, |this, view, _, cx| {
                this.close_key(cx);
                this.list_key(&new, &view.ty);
                this.show(new, view, cx);
            });
        }));
        cx.notify();
    }

    fn new_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        let title = format!("Name of the new {}", self.new_type);
        self.ask = Some(Ask::open(title, "", window, cx, ask_slot, |this, name, window, cx| {
            let (db, key) = (this.db.clone(), name.into_bytes());
            let wanted = key.clone();
            let job = async move { Ok(db.view(&wanted).await.is_ok()) };
            this.work("Checking…", job, window, cx, |this, exists, window, cx| {
                if exists {
                    return this.fail("A key with that name already exists", cx);
                }
                this.show(key, empty_view(this.new_type), cx);
                this.status.say("Not saved yet. Redis creates the key with its first value.");
                if this.new_type == "string" {
                    ui::focus(&this.value, window, cx);
                } else {
                    this.grid.update(cx, |grid, cx| grid.add_row(window, cx));
                }
            });
        }));
        cx.notify();
    }

    fn run_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let line = self.console_input.read(cx).text().trim().to_string();
        if line.is_empty() || self.status.busy() {
            return;
        }
        let (db, console, command) = (self.db.clone(), self.console.clone(), line.clone());
        let job = async move {
            let console = match console {
                Some(console) => console,
                None => db.session().await?,
            };
            let reply = console.console(&command).await;
            Ok((console, reply))
        };
        self.console_input.update(cx, |field, cx| field.set_text("", cx));
        self.work("Running…", job, window, cx, move |this, (console, reply), _, _| {
            this.console = Some(console);
            this.console_log.push((format!("> {line}"), false));
            this.console_log.push(match reply {
                // Drawing a huge reply would freeze the window.
                Ok(text) if text.len() > 100_000 => {
                    let short: String = text.chars().take(100_000).collect();
                    (format!("{short}\n(cut off)"), false)
                }
                Ok(text) => (text, false),
                Err(err) => (format!("{err:#}"), true),
            });
            let extra = this.console_log.len().saturating_sub(200);
            this.console_log.drain(..extra);
            this.console_scroll.scroll_to_bottom();
        });
    }

    fn render_key(&self, ix: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let key = &self.keys[ix];
        let active = self.open.as_ref().is_some_and(|(name, _)| *name == key.name);
        let ty = div().w(px(44.)).flex_none().text_xs().text_color(theme::muted());
        row()
            .id(ix)
            .h(px(24.))
            .w_full()
            .px_2()
            .text_sm()
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .when(active, |el| el.bg(theme::raised()))
            .child(ty.child(key.ty.to_lowercase()))
            .child(div().flex_1().min_w_0().truncate().child(show(&key.name).replace('\n', "¶")))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.may_leave(cx)
                    && let Some(key) = this.keys.get(ix)
                {
                    this.load(key.name.clone(), window, cx);
                }
            }))
    }

    fn render_keys(&self, cx: &mut Context<Self>) -> Div {
        let search = toolbar()
            .child(div().flex_1().min_w(px(120.)).child(self.pattern.clone()))
            .child(
                button("scan", "Scan")
                    .on_click(cx.listener(|this, _, window, cx| this.scan(true, window, cx))),
            );
        let list = uniform_list(
            "keys",
            self.keys.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                range.map(|ix| this.render_key(ix, cx)).collect::<Vec<_>>()
            }),
        );
        let create = toolbar()
            .border_t_1()
            .children(TYPES.map(|ty| {
                choice(ty, ty, self.new_type == ty).on_click(cx.listener(move |this, _, _, cx| {
                    this.new_type = ty;
                    cx.notify();
                }))
            }))
            .child(
                primary("new-key", "New key")
                    .on_click(cx.listener(|this, _, window, cx| this.new_key(window, cx))),
            );
        col()
            .w(px(300.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme::border())
            .child(search)
            .child(list.flex_1().min_h_0().track_scroll(&self.key_scroll))
            .when(self.next.is_some(), |el| {
                el.child(toolbar().child(
                    button("more", "Load more keys")
                        .on_click(cx.listener(|this, _, window, cx| this.scan(false, window, cx))),
                ))
            })
            .when(!self.read_only, |el| el.child(create))
    }

    fn render_value(&self, edited: bool, cx: &mut Context<Self>) -> Div {
        let Some((key, view)) = &self.open else {
            return col().size_full().items_center().justify_center().child(label("Pick a key"));
        };
        let expires = view.ttl.map_or("never expires".into(), |ttl| format!("expires in {ttl} s"));
        let grid_edit = !view.is_text() && self.grid.read(cx).writable;
        let name = key.clone();
        let tools = toolbar()
            .child(div().max_w(px(420.)).truncate().child(show(key)))
            .child(label(format!("{} · {expires}", view.ty)))
            .child(div().flex_1())
            .child(button("reload", "Reload").on_click(cx.listener(
                move |this, _, window, cx| {
                    if this.may_leave(cx) {
                        this.load(name.clone(), window, cx);
                    }
                },
            )))
            .when(!self.read_only, |el| {
                el.child(
                    button("expiry", "Expiry")
                        .on_click(cx.listener(|this, _, window, cx| this.change_expiry(window, cx))),
                )
                .child(
                    button("rename", "Rename")
                        .on_click(cx.listener(|this, _, window, cx| this.rename(window, cx))),
                )
                .child(
                    danger("delete-key", "Delete key")
                        .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
                )
            });
        let edit = toolbar()
            .when(grid_edit && view.ty != "stream", |el| {
                el.child(button("add", "Add entry").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.grid.update(cx, |grid, cx| grid.add_row(window, cx))
                    },
                )))
            })
            .when(grid_edit, |el| {
                el.child(danger("remove", "Delete entry").on_click(cx.listener(
                    |this, _, _, cx| this.grid.update(cx, |grid, cx| grid.toggle_delete(cx)),
                )))
            })
            .child(div().flex_1())
            .when(!self.read_only, |el| {
                let discard = cx.listener(|this: &mut Self, _, _, cx| {
                    if let Some((key, view)) = this.open.take() {
                        this.show(key, view, cx);
                    }
                });
                let save = cx.listener(|this: &mut Self, _, window, cx| this.save(window, cx));
                el.child(when_able(button("discard", "Discard"), edited, discard))
                    .child(when_able(primary("save", "Review and save"), edited, save))
            });
        let body = div().flex_1().min_h_0();
        col()
            .size_full()
            .child(tools)
            .when(!self.read_only, |el| el.child(edit))
            .child(if view.is_text() {
                body.child(self.value.clone())
            } else {
                body.child(self.grid.clone())
            })
    }

    fn render_console(&self) -> Div {
        let log = self.console_log.iter().map(|(text, error)| {
            div().when(*error, |el| el.text_color(theme::danger())).child(text.clone())
        });
        col()
            .flex_none()
            .h(px(240.))
            .font_family(theme::MONO)
            .text_size(px(12.5))
            .child(
                div()
                    .id("log")
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .overflow_y_scroll()
                    .track_scroll(&self.console_scroll)
                    .children(log),
            )
            .child(self.console_input.clone())
    }
}

impl Render for RedisView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let edited = self.is_edited(cx);
        let console = choice("console", "Console", self.console_open).bg(theme::raised()).on_click(cx.listener(
            |this, _, window, cx| {
                this.console_open = !this.console_open;
                if this.console_open {
                    ui::focus(&this.console_input, window, cx);
                }
                cx.notify();
            },
        ));
        col()
            .size_full()
            .children(self.ask.as_ref().map(Ask::render))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_keys(cx))
                    .child(div().flex_1().min_w_0().child(self.render_value(edited, cx))),
            )
            .child(toolbar().border_t_1().child(console))
            .when(self.console_open, |el| el.child(self.render_console()))
            .child(self.status.bar())
    }
}
