use std::time::Duration;

use anyhow::anyhow;
use futures::StreamExt;
use gpui::{App, Context, Div, Entity, Subscription, Task, Window, div, prelude::*, px};

use crate::db::Rows;
use crate::db::nats::{KvEntry, Nats, batches, live_columns, live_row};
use crate::db::redis::show;
use crate::grid::{Grid, GridEvent};
use crate::text::{TextEvent, TextField};
use crate::theme;
use crate::ui::{
    self, Ask, Status, Work, button, choice, col, confirm, count, danger, label, primary, toolbar,
};

/// Live messages kept on screen.
const KEEP: usize = 5000;

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Live,
    Streams,
    Kv,
    Objects,
}

/// Live subjects, JetStream streams, key-value buckets and object buckets.
pub struct NatsView {
    db: Nats,
    read_only: bool,
    page: Page,
    ask: Option<Ask>,

    subject: Entity<TextField>,
    listening: Option<(String, Task<()>)>,
    received: usize,
    live: Entity<Grid>,
    publish_subject: Entity<TextField>,
    payload: Entity<TextField>,

    streams: Entity<Grid>,
    stream: Option<String>,
    show_consumers: bool,
    from: Entity<TextField>,
    subject_filter: Entity<TextField>,
    detail: Entity<Grid>,

    buckets: Vec<String>,
    bucket: Option<String>,
    items: Entity<Grid>,
    /// The open key. It has no entry yet while it is new.
    entry: Option<(String, Option<KvEntry>)>,
    value: Entity<TextField>,
    history: Entity<Grid>,

    pub status: Status,
    _events: Vec<Subscription>,
}

impl Work for NatsView {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

fn ask_slot(this: &mut NatsView) -> &mut Option<Ask> {
    &mut this.ask
}

impl NatsView {
    pub fn new(db: Nats, read_only: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subject = cx.new(|cx| TextField::line("Subject, e.g. orders.> or *.created", cx));
        let from = cx.new(|cx| TextField::line("Newest", cx));
        let subject_filter = cx.new(|cx| TextField::line("All subjects", cx));
        let streams = cx.new(Grid::new);
        let items = cx.new(Grid::new);
        let value = cx.new(|cx| TextField::area("", cx));
        let mut events = vec![
            cx.subscribe_in(&subject, window, |this, _, event, window, cx| {
                if matches!(event, TextEvent::Submit) {
                    this.listen(window, cx);
                }
            }),
            cx.subscribe_in(&streams, window, |this, _, event, window, cx| {
                if matches!(event, GridEvent::Select) && !this.status.busy() {
                    this.stream = this.streams.read(cx).selected_text(0);
                    this.load_detail(window, cx);
                }
            }),
            cx.subscribe_in(&items, window, |this, _, event, window, cx| {
                if matches!(event, GridEvent::Select) {
                    if this.page == Page::Kv {
                        this.open_key(window, cx);
                    }
                    cx.notify();
                }
            }),
            cx.subscribe(&value, |_, _, _, cx| cx.notify()),
        ];
        for field in [&from, &subject_filter] {
            events.push(cx.subscribe_in(field, window, |this, _, event, window, cx| {
                if matches!(event, TextEvent::Submit) {
                    this.load_detail(window, cx);
                }
            }));
        }
        let live = cx.new(Grid::new);
        Self {
            db,
            read_only,
            page: Page::Live,
            ask: None,
            subject,
            listening: None,
            received: 0,
            live,
            publish_subject: cx.new(|cx| TextField::line("Subject to publish to", cx)),
            payload: cx.new(|cx| TextField::area("Payload", cx)),
            streams,
            stream: None,
            show_consumers: false,
            from,
            subject_filter,
            detail: cx.new(Grid::new),
            buckets: vec![],
            bucket: None,
            items,
            entry: None,
            value,
            history: cx.new(Grid::new),
            status: Status::default(),
            _events: events,
        }
    }

    pub fn is_edited(&self, cx: &App) -> bool {
        match &self.entry {
            Some((_, Some(entry))) => self.value.read(cx).text() != show(&entry.value),
            Some((_, None)) => true,
            None => false,
        }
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

    fn open_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        self.page = page;
        self.entry = None;
        self.ask = None;
        let db = self.db.clone();
        match page {
            Page::Live => {}
            Page::Streams => {
                let job = async move { db.streams().await };
                self.work("Loading…", job, window, cx, |this, rows, _, cx| {
                    this.stream = None;
                    this.status.say(count(rows.rows.len(), "streams"));
                    this.streams.update(cx, |grid, cx| grid.set(rows, cx));
                    this.detail.update(cx, |grid, cx| grid.set(Rows::default(), cx));
                });
            }
            Page::Kv | Page::Objects => {
                self.buckets.clear();
                self.bucket = None;
                self.items.update(cx, |grid, cx| grid.set(Rows::default(), cx));
                let job = async move {
                    if page == Page::Kv { db.kv_buckets().await } else { db.object_buckets().await }
                };
                self.work("Loading…", job, window, cx, |this, buckets, window, cx| {
                    this.status.say(count(buckets.len(), "buckets"));
                    this.buckets = buckets;
                    if let Some(first) = this.buckets.first().cloned() {
                        this.open_bucket(first, window, cx);
                    }
                });
            }
        }
        cx.notify();
    }

    fn listen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let subject = self.subject.read(cx).text().trim().to_string();
        if subject.is_empty() {
            return self.fail("Set the subject to subscribe to", cx);
        }
        let (db, name) = (self.db.clone(), subject.clone());
        let job = async move { db.subscribe(&name).await };
        self.work("Subscribing…", job, window, cx, |this, subscriber, _, cx| {
            this.received = 0;
            this.live.update(cx, |grid, cx| {
                grid.offset = 0;
                grid.set(Rows { columns: live_columns(), ..Default::default() }, cx)
            });
            let task = cx.spawn(async move |this, cx| {
                let mut batches = batches(subscriber);
                while let Some(batch) = batches.next().await {
                    let rows: Vec<_> = batch.into_iter().map(live_row).collect();
                    let shown = this.update(cx, |this, cx| {
                        this.received += rows.len();
                        this.live.update(cx, |grid, cx| grid.append(rows, KEEP, cx));
                        cx.notify();
                    });
                    if shown.is_err() {
                        return;
                    }
                    // A busy subject would otherwise redraw for every message.
                    cx.background_executor().timer(Duration::from_millis(50)).await;
                }
                this.update(cx, |this, cx| {
                    this.listening = None;
                    this.fail("The subscription was closed", cx);
                })
                .ok();
            });
            this.listening = Some((subject, task));
        });
    }

    fn publish(&mut self, request: bool, window: &mut Window, cx: &mut Context<Self>) {
        let subject = self.publish_subject.read(cx).text().trim().to_string();
        if subject.is_empty() {
            return self.fail("Set the subject to publish to", cx);
        }
        let (db, payload) = (self.db.clone(), self.payload.read(cx).text().to_string());
        let job = async move {
            if request {
                return db.request(&subject, payload).await.map(|reply| format!("Reply: {reply}"));
            }
            db.publish(&subject, payload).await.map(|()| format!("Published to {subject}"))
        };
        self.work("Sending…", job, window, cx, |this, text, _, _| this.status.say(text));
    }

    fn load_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(stream) = self.stream.clone() else { return };
        let from = match self.from.read(cx).text().trim() {
            "" => None,
            text => match text.parse::<u64>() {
                Ok(from) => Some(from),
                Err(_) => return self.fail("The start must be a sequence number", cx),
            },
        };
        let filter = self.subject_filter.read(cx).text().to_string();
        let (db, consumers) = (self.db.clone(), self.show_consumers);
        let job = async move {
            if consumers {
                db.consumers(&stream).await
            } else {
                db.messages(&stream, from, &filter).await
            }
        };
        self.work("Loading…", job, window, cx, move |this, rows, _, cx| {
            let what = if consumers { "consumers" } else { "messages" };
            let more = if rows.more { ", more follow" } else { "" };
            this.status.say(format!("{}{more}", count(rows.rows.len(), what)));
            this.detail.update(cx, |grid, cx| grid.set(rows, cx));
        });
    }

    fn next_messages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.detail.read(cx).data().rows.last().and_then(|row| row[0].clone());
        let Some(last) = last.and_then(|last| last.parse::<u64>().ok()) else { return };
        self.from.update(cx, |field, cx| field.set_text((last + 1).to_string(), cx));
        self.load_detail(window, cx);
    }

    fn open_bucket(&mut self, bucket: String, window: &mut Window, cx: &mut Context<Self>) {
        self.entry = None;
        self.bucket = Some(bucket.clone());
        let (db, page) = (self.db.clone(), self.page);
        let job = async move {
            if page == Page::Kv { db.kv_keys(&bucket).await } else { db.objects(&bucket).await }
        };
        self.work("Loading…", job, window, cx, |this, rows, _, cx| {
            let more = if rows.more { ", more exist but are not shown" } else { "" };
            this.status.say(format!("{}{more}", count(rows.rows.len(), "entries")));
            this.items.update(cx, |grid, cx| grid.set(rows, cx));
        });
    }

    fn open_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        let key = self.items.read(cx).selected_text(0);
        if let (Some(bucket), Some(key)) = (self.bucket.clone(), key) {
            self.load_key(bucket, key, window, cx);
        }
    }

    fn load_key(
        &mut self,
        bucket: String,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (db, name) = (self.db.clone(), key.clone());
        let job = async move { db.kv_get(&bucket, &name).await };
        self.work("Loading…", job, window, cx, |this, entry, _, cx| {
            let editable = !this.read_only && std::str::from_utf8(&entry.value).is_ok();
            this.value.update(cx, |field, cx| {
                field.set_text(show(&entry.value), cx);
                field.set_read_only(!editable);
            });
            this.history.update(cx, |grid, cx| grid.set(entry.history.clone(), cx));
            this.status.say(format!("Revision {}", entry.revision));
            this.entry = Some((key, Some(entry)));
        });
    }

    fn new_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.bucket.is_none() || !self.may_leave(cx) {
            return;
        }
        self.ask = Some(Ask::open("New key", "", window, cx, ask_slot, |this, key, window, cx| {
            this.value.update(cx, |field, cx| {
                field.set_text("", cx);
                field.set_read_only(false);
            });
            this.history.update(cx, |grid, cx| grid.set(Rows::default(), cx));
            this.entry = Some((key, None));
            ui::focus(&this.value, window, cx);
        }));
        cx.notify();
    }

    fn save_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(bucket), Some((key, entry))) = (self.bucket.clone(), &self.entry) else { return };
        let (key, revision) = (key.clone(), entry.as_ref().map(|entry| entry.revision));
        let text = self.value.read(cx).text().to_string();
        let (db, in_bucket, name) = (self.db.clone(), bucket.clone(), key.clone());
        let job = async move {
            db.kv_put(&in_bucket, &name, text, revision).await?;
            db.kv_keys(&in_bucket).await
        };
        self.work("Saving…", job, window, cx, move |this, keys, window, cx| {
            if revision.is_none() {
                this.items.update(cx, |grid, cx| grid.set(keys, cx));
            }
            this.load_key(bucket, key, window, cx);
        });
    }

    fn delete_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(bucket), Some((key, Some(entry)))) = (self.bucket.clone(), &self.entry) else {
            return;
        };
        let (key, revision) = (key.clone(), entry.revision);
        let question = format!("Delete the key {key}?");
        let detail = "Older revisions stay in the bucket's history.";
        confirm(&question, detail, "Delete", window, cx, move |this, window, cx| {
            let (db, in_bucket) = (this.db.clone(), bucket.clone());
            let job = async move { db.kv_delete(&in_bucket, &key, revision).await };
            this.work("Deleting…", job, window, cx, |this, _, window, cx| {
                this.open_bucket(bucket, window, cx)
            });
        });
    }

    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let object = self.items.read(cx).selected_text(0);
        let (Some(bucket), Some(object)) = (self.bucket.clone(), object) else { return };
        let home = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        let picked = cx.prompt_for_new_path(&home, object.rsplit('/').next());
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(to))) = picked.await else { return };
            this.update_in(cx, |this, window, cx| {
                let (db, target) = (this.db.clone(), to.clone());
                let job = async move { db.download(&bucket, &object, &target).await };
                this.work("Downloading…", job, window, cx, move |this, _, _, _| {
                    this.status.say(format!("Saved to {}", to.display()));
                });
            })
            .ok();
        })
        .detach();
    }

    fn render_live(&self, cx: &mut Context<Self>) -> Div {
        let bar = toolbar().child(div().flex_1().min_w(px(200.)).child(self.subject.clone()));
        let bar = match &self.listening {
            Some((subject, _)) => {
                let stop = danger("stop", "Stop").on_click(cx.listener(|this, _, _, cx| {
                    this.listening = None;
                    this.status.say("Stopped");
                    cx.notify();
                }));
                bar.child(label(format!("{subject}: {} received", self.received))).child(stop)
            }
            None => bar.child(
                primary("listen", "Subscribe")
                    .on_click(cx.listener(|this, _, window, cx| this.listen(window, cx))),
            ),
        };
        let send = toolbar()
            .child(div().flex_1().min_w(px(200.)).child(self.publish_subject.clone()))
            .child(
                primary("publish", "Publish")
                    .on_click(cx.listener(|this, _, window, cx| this.publish(false, window, cx))),
            )
            .child(
                button("request", "Request")
                    .on_click(cx.listener(|this, _, window, cx| this.publish(true, window, cx))),
            );
        col()
            .size_full()
            .child(bar)
            .child(div().flex_1().min_h_0().child(self.live.clone()))
            .when(!self.read_only, |el| {
                el.child(
                    col()
                        .flex_none()
                        .h(px(150.))
                        .border_t_1()
                        .border_color(theme::border())
                        .child(send)
                        .child(div().flex_1().min_h_0().child(self.payload.clone())),
                )
            })
    }

    fn render_streams(&self, cx: &mut Context<Self>) -> Div {
        let more = !self.show_consumers && self.detail.read(cx).data().more;
        let pick = |id, name, consumers| {
            choice(id, name, self.show_consumers == consumers).on_click(cx.listener(
                move |this: &mut Self, _, window, cx| {
                    if !this.status.busy() {
                        this.show_consumers = consumers;
                        this.load_detail(window, cx);
                        cx.notify();
                    }
                },
            ))
        };
        let bar = toolbar()
            .border_t_1()
            .child(label(self.stream.clone().unwrap_or("Pick a stream".into())))
            .child(pick("messages", "Messages", false))
            .child(pick("consumers", "Consumers", true))
            .when(!self.show_consumers, |el| {
                el.child(label("From sequence"))
                    .child(div().w(px(110.)).child(self.from.clone()))
                    .child(label("Subject"))
                    .child(div().w(px(200.)).child(self.subject_filter.clone()))
            })
            .child(
                button("load", "Load")
                    .on_click(cx.listener(|this, _, window, cx| this.load_detail(window, cx))),
            )
            .when(more, |el| {
                el.child(
                    button("next", "Next").on_click(
                        cx.listener(|this, _, window, cx| this.next_messages(window, cx)),
                    ),
                )
            });
        col()
            .size_full()
            .child(div().h(px(220.)).flex_none().child(self.streams.clone()))
            .child(bar)
            .child(div().flex_1().min_h_0().child(self.detail.clone()))
    }

    fn render_entry(
        &self,
        key: &str,
        saved: bool,
        edited: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let bar = toolbar()
            .child(div().flex_1().min_w_0().truncate().child(key.to_string()))
            .when(edited, |el| {
                el.child(button("discard", "Discard").on_click(cx.listener(|this, _, _, cx| {
                    this.entry = None;
                    cx.notify();
                })))
                .child(
                    primary("save", "Save")
                        .on_click(cx.listener(|this, _, window, cx| this.save_key(window, cx))),
                )
            })
            .when(!self.read_only && saved, |el| {
                el.child(
                    danger("delete", "Delete")
                        .on_click(cx.listener(|this, _, window, cx| this.delete_key(window, cx))),
                )
            });
        col()
            .flex_1()
            .min_w_0()
            .h_full()
            .border_l_1()
            .border_color(theme::border())
            .child(bar)
            .child(div().flex_1().min_h_0().child(self.value.clone()))
            .child(div().h(px(180.)).flex_none().child(self.history.clone()))
    }

    fn render_buckets(&self, edited: bool, cx: &mut Context<Self>) -> Div {
        let kv = self.page == Page::Kv;
        let picked = self.items.read(cx).selected_row().is_some();
        let bar = toolbar()
            .when(self.buckets.is_empty(), |el| el.child(label("No buckets")))
            .children(self.buckets.iter().enumerate().map(|(ix, bucket)| {
                let (name, active) = (bucket.clone(), self.bucket.as_ref() == Some(bucket));
                choice(("bucket", ix), bucket.clone(), active).on_click(cx.listener(
                    move |this, _, window, cx| {
                        if this.may_leave(cx) {
                            this.open_bucket(name.clone(), window, cx);
                        }
                    },
                ))
            }))
            .child(div().flex_1())
            .when(kv && !self.read_only && self.bucket.is_some(), |el| {
                el.child(
                    primary("new", "New key")
                        .on_click(cx.listener(|this, _, window, cx| this.new_key(window, cx))),
                )
            })
            .when(!kv && picked, |el| {
                el.child(
                    primary("download", "Download")
                        .on_click(cx.listener(|this, _, window, cx| this.download(window, cx))),
                )
            });
        let entry = self
            .entry
            .as_ref()
            .map(|(key, entry)| self.render_entry(key, entry.is_some(), edited, cx));
        col().size_full().child(bar).child(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().child(self.items.clone()))
                .children(entry),
        )
    }
}

impl Render for NatsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let edited = self.is_edited(cx);
        let pages = [
            ("live", "Live", Page::Live),
            ("streams", "Streams", Page::Streams),
            ("kv", "Key-Value", Page::Kv),
            ("objects", "Objects", Page::Objects),
        ];
        let pages = pages.map(|(id, name, page)| {
            choice(id, name, self.page == page).on_click(
                cx.listener(move |this, _, window, cx| this.open_page(page, window, cx)),
            )
        });
        col()
            .size_full()
            .child(toolbar().children(pages))
            .children(self.ask.as_ref().map(Ask::render))
            .child(div().flex_1().min_h_0().child(match self.page {
                Page::Live => self.render_live(cx),
                Page::Streams => self.render_streams(cx),
                Page::Kv | Page::Objects => self.render_buckets(edited, cx),
            }))
            .child(self.status.bar())
    }
}
