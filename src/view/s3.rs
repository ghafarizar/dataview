use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use gpui::{
    App, ClipboardItem, Context, Div, Entity, ExternalPaths, PathPromptOptions, Subscription,
    Window, div, prelude::*, px,
};
use time::OffsetDateTime;
use tokio::sync::watch;

use crate::db::s3::{Entry, Progress, S3};
use crate::db::{Column, Rows, nats::stamp};
use crate::grid::{Grid, GridEvent};
use crate::text::TextField;
use crate::theme;
use crate::ui::{Ask, Status, Work, button, col, confirm, count, danger, label, preview, primary, toolbar, when_able};

/// File browser over buckets and folders, with a text preview.
pub struct S3View {
    db: S3,
    read_only: bool,
    /// Empty at the bucket list.
    bucket: String,
    prefix: String,
    entries: Vec<Entry>,
    next: Option<String>,
    grid: Entity<Grid>,
    preview: Option<(String, Entity<TextField>)>,
    ask: Option<Ask>,
    pub status: Status,
    _events: Subscription,
}

impl Work for S3View {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

fn ask_slot(this: &mut S3View) -> &mut Option<Ask> {
    &mut this.ask
}

impl S3View {
    pub fn new(
        db: S3,
        bucket: String,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let grid = cx.new(Grid::listing);
        let events = cx.subscribe_in(&grid, window, |this, _, event, window, cx| match event {
            GridEvent::Open(ix) => {
                let Some(entry) = this.entries.get(*ix).cloned() else { return };
                if this.bucket.is_empty() {
                    this.go(entry.name().to_string(), String::new(), window, cx);
                } else if entry.is_folder() {
                    this.go(this.bucket.clone(), entry.key, window, cx);
                } else {
                    this.open_preview(entry, window, cx);
                }
            }
            GridEvent::Select => cx.notify(),
            _ => {}
        });
        let mut this = Self {
            db,
            read_only,
            bucket: String::new(),
            prefix: String::new(),
            entries: vec![],
            next: None,
            grid,
            preview: None,
            ask: None,
            status: Status::default(),
            _events: events,
        };
        this.go(bucket, String::new(), window, cx);
        this
    }

    fn fail(&mut self, message: &'static str, cx: &mut Context<Self>) {
        self.status.fail(&anyhow!(message));
        cx.notify();
    }

    fn go(&mut self, bucket: String, prefix: String, window: &mut Window, cx: &mut Context<Self>) {
        let (db, in_bucket, in_prefix) = (self.db.clone(), bucket.clone(), prefix.clone());
        let job = async move {
            if in_bucket.is_empty() {
                return Ok((db.buckets().await?, None));
            }
            db.list(&in_bucket, &in_prefix, None).await
        };
        // The location changes only once the new listing is here, so an error keeps the old one.
        self.work("Loading…", job, window, cx, |this, (entries, next), _, cx| {
            this.bucket = bucket;
            this.prefix = prefix;
            this.entries = entries;
            this.next = next;
            this.preview = None;
            this.ask = None;
            this.fill(cx);
        });
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.go(self.bucket.clone(), self.prefix.clone(), window, cx);
    }

    fn more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (db, bucket, prefix) = (self.db.clone(), self.bucket.clone(), self.prefix.clone());
        let Some(token) = self.next.clone() else { return };
        let job = async move { db.list(&bucket, &prefix, Some(token)).await };
        self.work("Loading…", job, window, cx, |this, (entries, next), _, cx| {
            this.entries.extend(entries);
            this.next = next;
            this.fill(cx);
        });
    }

    fn fill(&mut self, cx: &mut Context<Self>) {
        let at_root = self.bucket.is_empty();
        let rows = self.entries.iter().map(|entry| {
            let folder = entry.is_folder();
            let slash = if folder && !at_root { "/" } else { "" };
            let time = OffsetDateTime::from_unix_timestamp(entry.modified).ok();
            let time = time.filter(|_| entry.modified > 0).map(stamp);
            vec![
                Some(format!("{}{slash}", entry.name())),
                Some(if folder { String::new() } else { size(entry.size) }),
                Some(time.unwrap_or_default()),
            ]
        });
        let first = if at_root { "bucket" } else { "name" };
        let rows = Rows {
            columns: [first, "size", "modified"].map(|name| Column::plain(name, "")).into(),
            rows: rows.collect(),
            ..Default::default()
        };
        let more = if self.next.is_some() { ", more follow" } else { "" };
        self.status.say(format!("{}{more}", count(rows.rows.len(), "entries")));
        self.grid.update(cx, |grid, cx| grid.set(rows, cx));
    }

    fn selected(&self, cx: &App) -> Option<Entry> {
        self.entries.get(self.grid.read(cx).selected_row()?).cloned()
    }

    fn open_preview(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        let (db, bucket, name) = (self.db.clone(), self.bucket.clone(), entry.name().to_string());
        let job = async move { db.preview(&bucket, &entry).await };
        self.work("Loading preview…", job, window, cx, |this, text, _, cx| {
            let field = cx.new(|cx| {
                let mut field = TextField::area("", cx);
                field.set_text(text, cx);
                field.set_read_only(true);
                field
            });
            this.preview = Some((name, field));
        });
    }

    /// Shows the progress lines of a transfer in the status bar.
    fn track(&mut self, cx: &mut Context<Self>) -> Progress {
        let (sender, mut receiver) = watch::channel(String::new());
        cx.spawn(async move |this, cx| {
            while receiver.changed().await.is_ok() {
                let line = receiver.borrow_and_update().clone();
                let shown = this.update(cx, |this, cx| {
                    if this.status.busy() {
                        this.status.say(line);
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
        Arc::new(sender)
    }

    /// Runs a job that changes the current folder, then lists it again.
    fn change<T: Send + 'static>(
        &mut self,
        label: &'static str,
        job: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.work(label, job, window, cx, |this, _, window, cx| this.reload(window, cx));
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = if self.bucket.is_empty() { "New bucket" } else { "New folder" };
        self.ask = Some(Ask::open(title, "", window, cx, ask_slot, |this, name, window, cx| {
            let (db, bucket) = (this.db.clone(), this.bucket.clone());
            let key = format!("{}{}/", this.prefix, name.trim_matches('/'));
            let job = async move {
                if bucket.is_empty() {
                    db.create_bucket(&name).await
                } else {
                    db.make_folder(&bucket, &key).await
                }
            };
            this.change("Creating…", job, window, cx);
        }));
        cx.notify();
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected(cx) else { return };
        if self.bucket.is_empty() {
            let name = entry.name().to_string();
            let question = format!("Delete the bucket {name}?");
            let detail = "Only an empty bucket can be deleted.";
            return confirm(&question, detail, "Delete", window, cx, |this, window, cx| {
                let db = this.db.clone();
                let job = async move { db.delete_bucket(&name).await };
                this.change("Deleting…", job, window, cx);
            });
        }
        // Count first, so the question says how much a folder really holds.
        let (db, bucket) = (self.db.clone(), self.bucket.clone());
        let source = bucket.clone();
        let job = async move { db.walk(&source, &entry.key).await };
        self.work("Counting…", job, window, cx, |_, found, window, cx| {
            let total = found.iter().map(|entry| entry.size).sum();
            let keys: Vec<_> = found.into_iter().map(|entry| entry.key).collect();
            let question = format!("Delete {} ({}) from {bucket}?", count(keys.len(), "objects"), size(total));
            confirm(&question, &preview(&keys), "Delete", window, cx, |this, window, cx| {
                let (db, progress) = (this.db.clone(), this.track(cx));
                let job = async move { db.delete(&bucket, keys, progress).await };
                this.change("Deleting…", job, window, cx);
            });
        });
    }

    fn copy(&mut self, remove: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected(cx).filter(|_| !self.bucket.is_empty()) else { return };
        let (verb, title) =
            if remove { ("Move", "Move to bucket/path") } else { ("Copy", "Copy to bucket/path") };
        let source = (self.bucket.clone(), entry.key);
        let start = format!("{}/{}", source.0, source.1);
        self.ask = Some(Ask::open(title, &start, window, cx, ask_slot, move |this, to, window, cx| {
            let target = match to.split_once('/') {
                Some((bucket, key)) if !key.is_empty() => (bucket.to_string(), key.to_string()),
                _ => return this.fail("Write the target as bucket/path", cx),
            };
            let question = format!("{verb} {}/{} to {to}?", source.0, source.1);
            let detail = "Objects that already exist at the target are replaced.";
            confirm(&question, detail, verb, window, cx, move |this, window, cx| {
                let (db, progress) = (this.db.clone(), this.track(cx));
                let job = async move { db.copy(source, target, remove, progress).await };
                this.change("Copying…", job, window, cx);
            });
        }));
        cx.notify();
    }

    fn link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entry = self.selected(cx).filter(|entry| !entry.is_folder());
        let Some(entry) = entry else { return };
        let (bucket, title) = (self.bucket.clone(), "Link valid for hours (1 to 168)");
        self.ask = Some(Ask::open(title, "24", window, cx, ask_slot, move |this, text, window, cx| {
            let Some(hours) = text.parse::<u64>().ok().filter(|hours| (1..=168).contains(hours))
            else {
                return this.fail("Enter a number of hours from 1 to 168", cx);
            };
            let (db, valid) = (this.db.clone(), Duration::from_secs(hours * 3600));
            let job = async move { db.presign(&bucket, &entry.key, valid).await };
            this.work("Signing…", job, window, cx, move |this, url, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(url));
                let note = "Link copied. Anyone who has it can download the file for";
                this.status.say(format!("{note} {hours} hours."));
            });
        }));
        cx.notify();
    }

    fn pick(
        &mut self,
        files: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Vec<PathBuf>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let options =
            PathPromptOptions { files, directories: !files, multiple: files, prompt: None };
        let picked = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            let picked = picked.await;
            this.update_in(cx, |this, window, cx| match picked {
                Ok(Ok(Some(paths))) => then(this, paths, window, cx),
                Ok(Err(err)) => {
                    this.status.fail(&err);
                    cx.notify();
                }
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    fn upload(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.bucket.is_empty() || self.read_only || paths.is_empty() {
            return;
        }
        let (bucket, prefix) = (self.bucket.clone(), self.prefix.clone());
        let names: Vec<_> = paths.iter().map(|path| path.display().to_string()).collect();
        let question = format!("Upload to {bucket}/{prefix}?");
        let detail = format!("{}\n\nObjects with the same name are replaced.", preview(&names));
        confirm(&question, &detail, "Upload", window, cx, |this, window, cx| {
            let (db, progress) = (this.db.clone(), this.track(cx));
            let job = async move { db.upload_all(&bucket, &prefix, paths, progress).await };
            this.change("Uploading…", job, window, cx);
        });
    }

    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected(cx).filter(|_| !self.bucket.is_empty()) else { return };
        let bucket = self.bucket.clone();
        if entry.is_folder() {
            return self.pick(false, window, cx, move |this, folders, window, cx| {
                let Some(folder) = folders.into_iter().next() else { return };
                let to = folder.join(entry.name());
                let (db, progress, target) = (this.db.clone(), this.track(cx), to.clone());
                let job =
                    async move { db.download_all(&bucket, &entry.key, &target, progress).await };
                this.work("Downloading…", job, window, cx, move |this, done, _, _| {
                    let files = count(done, "files");
                    this.status.say(format!("{files} saved to {}", to.display()));
                });
            });
        }
        let home = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        let picked = cx.prompt_for_new_path(&home, Some(entry.name()));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(to))) = picked.await else { return };
            this.update_in(cx, |this, window, cx| {
                let (db, target) = (this.db.clone(), to.clone());
                let job = async move { db.download(&bucket, &entry.key, &target).await };
                this.work("Downloading…", job, window, cx, move |this, _, _, _| {
                    this.status.say(format!("Saved to {}", to.display()));
                });
            })
            .ok();
        })
        .detach();
    }

    fn sync(&mut self, upload: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (bucket, prefix) = (self.bucket.clone(), self.prefix.clone());
        self.pick(false, window, cx, move |_, folders, window, cx| {
            let Some(folder) = folders.into_iter().next() else { return };
            let (local, remote) = (folder.display(), format!("{bucket}/{prefix}"));
            let question = if upload {
                format!("Sync {local} to {remote}?")
            } else {
                format!("Sync {remote} to {local}?")
            };
            let detail = "Copies files that are missing, differ in size or are newer, and \
                          replaces the older ones. Nothing is deleted.";
            confirm(&question, detail, "Sync", window, cx, move |this, window, cx| {
                let (db, progress) = (this.db.clone(), this.track(cx));
                let job =
                    async move { db.sync(&bucket, &prefix, &folder, upload, progress).await };
                this.work("Syncing…", job, window, cx, move |this, done, window, cx| {
                    if upload && done > 0 {
                        this.reload(window, cx);
                    } else {
                        this.status.say(format!("{} copied", count(done, "files")));
                    }
                });
            });
        });
    }

    fn render_path(&self, cx: &mut Context<Self>) -> Div {
        let mut places = vec![("Buckets".to_string(), String::new(), String::new())];
        if !self.bucket.is_empty() {
            places.push((self.bucket.clone(), self.bucket.clone(), String::new()));
        }
        let mut path = String::new();
        for part in self.prefix.split_inclusive('/') {
            path += part;
            places.push((part.trim_end_matches('/').into(), self.bucket.clone(), path.clone()));
        }
        toolbar().children(places.into_iter().enumerate().map(|(ix, (name, bucket, prefix))| {
            button(("place", ix), name).on_click(cx.listener(move |this, _, window, cx| {
                this.go(bucket.clone(), prefix.clone(), window, cx)
            }))
        }))
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> Div {
        let selected = self.selected(cx);
        let (write, inside) = (!self.read_only, !self.bucket.is_empty());
        let picked = selected.is_some();
        let file = inside && selected.is_some_and(|entry| !entry.is_folder());
        // Every action: whether it belongs to this place, and whether it can run right now.
        type Action = fn(&mut S3View, &mut Window, &mut Context<S3View>);
        let actions: [(bool, bool, &'static str, Action); 11] = [
            (true, true, "Refresh", |this, window, cx| this.reload(window, cx)),
            (write && !inside, true, "New bucket", |this, window, cx| this.create(window, cx)),
            (write && inside, true, "New folder", |this, window, cx| this.create(window, cx)),
            (write && inside, true, "Upload files", |this, window, cx| {
                this.pick(true, window, cx, |this, paths, window, cx| this.upload(paths, window, cx))
            }),
            (write && inside, true, "Upload folder", |this, window, cx| {
                this.pick(false, window, cx, |this, paths, window, cx| {
                    this.upload(paths, window, cx)
                })
            }),
            (write && inside, true, "Sync from disk", |this, window, cx| {
                this.sync(true, window, cx)
            }),
            (inside, true, "Sync to disk", |this, window, cx| this.sync(false, window, cx)),
            (inside, picked, "Download", |this, window, cx| this.download(window, cx)),
            (inside, file, "Copy link", |this, window, cx| this.link(window, cx)),
            (write && inside, picked, "Copy to", |this, window, cx| this.copy(false, window, cx)),
            (write && inside, picked, "Move to", |this, window, cx| this.copy(true, window, cx)),
        ];
        let shown = actions.into_iter().filter(|(shown, ..)| *shown);
        toolbar()
            .children(shown.map(|(_, able, name, action)| {
                let style = if name == "Upload files" { primary } else { button };
                let click = cx.listener(move |this, _, window, cx| action(this, window, cx));
                when_able(style(name, name), able, click)
            }))
            .when(write, |el| {
                let click = cx.listener(|this: &mut Self, _, window, cx| this.delete(window, cx));
                el.child(when_able(danger("delete", "Delete"), picked, click))
            })
    }
}

pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024. {
            return if unit == "B" { format!("{bytes} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1024.;
    }
    format!("{value:.1} TB")
}

impl Render for S3View {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let preview = self.preview.as_ref().map(|(name, field)| {
            let close = button("close-preview", "Close").on_click(cx.listener(|this, _, _, cx| {
                this.preview = None;
                cx.notify();
            }));
            col()
                .w(px(420.))
                .flex_none()
                .h_full()
                .border_l_1()
                .border_color(theme::border())
                .child(
                    toolbar()
                        .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                        .child(close),
                )
                .child(div().flex_1().min_h_0().child(field.clone()))
        });
        col()
            .size_full()
            .child(self.render_path(cx))
            .child(self.render_actions(cx))
            .children(self.ask.as_ref().map(Ask::render))
            .child(
                div()
                    .id("drop")
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(theme::selection()))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.upload(paths.paths().to_vec(), window, cx)
                    }))
                    .child(div().flex_1().min_w_0().child(self.grid.clone()))
                    .children(preview),
            )
            .when(self.next.is_some(), |el| {
                el.child(
                    toolbar()
                        .child(
                            button("more", "Load more")
                                .on_click(cx.listener(|this, _, window, cx| this.more(window, cx))),
                        )
                        .child(label("This folder has more entries")),
                )
            })
            .child(self.status.bar())
    }
}
