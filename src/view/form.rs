use gpui::{
    App, Context, Div, Entity, EventEmitter, MouseButton, SharedString, Window, div, prelude::*, px,
};

use crate::config::{Connection, Kind, RedisMode, Secrets, Ssh, new_id};
use crate::db::{Sql, nats::Nats, redis::Redis, s3::S3};
use crate::net::Route;
use crate::text::TextField;
use crate::theme;
use crate::ui::{
    self, CloseDialog, Status, Work, button, check, choice, col, confirm, label, primary, row,
};

/// A live connection of any kind.
#[derive(Clone)]
pub enum Db {
    Sql(Sql),
    Redis(Redis),
    S3(S3),
    Nats(Nats),
}

pub async fn connect(conn: Connection, secrets: Secrets) -> anyhow::Result<Db> {
    let route = Route::open(&conn, &secrets).await?;
    Ok(match conn.kind {
        Kind::Redis => Db::Redis(Redis::connect(conn, secrets, route).await?),
        Kind::S3 => {
            let bucket = conn.database.clone();
            let db = S3::connect(conn, secrets, route).await?;
            // The client is lazy, so make one call to find out whether the login works.
            if bucket.is_empty() {
                db.buckets().await?;
            } else {
                db.list(&bucket, "", None).await?;
            }
            Db::S3(db)
        }
        Kind::Nats => Db::Nats(Nats::connect(conn, secrets, route).await?),
        _ => Db::Sql(Sql::connect(conn, secrets, route).await?),
    })
}

pub enum FormEvent {
    Save(Box<(Connection, Secrets)>),
    Close,
}

/// Dialog to add or change a saved connection.
pub struct Form {
    /// Holds the choices. Text fields are read when saving.
    conn: Connection,
    use_ssh: bool,
    name: Entity<TextField>,
    host: Entity<TextField>,
    port: Entity<TextField>,
    user: Entity<TextField>,
    password: Entity<TextField>,
    database: Entity<TextField>,
    ca_file: Entity<TextField>,
    master: Entity<TextField>,
    region: Entity<TextField>,
    creds: Entity<TextField>,
    ssh_host: Entity<TextField>,
    ssh_port: Entity<TextField>,
    ssh_user: Entity<TextField>,
    ssh_key: Entity<TextField>,
    ssh_secret: Entity<TextField>,
    status: Status,
    /// What was filled in when the form opened.
    original: Vec<String>,
}

impl EventEmitter<FormEvent> for Form {}

impl Work for Form {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

impl Form {
    pub fn new(
        conn: Connection,
        secrets: Secrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        fn field(hint: &'static str, value: &str, cx: &mut Context<Form>) -> Entity<TextField> {
            cx.new(|cx| {
                let mut field = TextField::line(hint, cx);
                field.set_text(value, cx);
                field
            })
        }
        fn secret(value: &str, cx: &mut Context<Form>) -> Entity<TextField> {
            cx.new(|cx| {
                let mut field = TextField::password("Stored in the OS keyring", cx);
                field.set_text(value, cx);
                field
            })
        }
        let number = |port: u16| if port == 0 { String::new() } else { port.to_string() };
        let ssh = conn.ssh.clone().unwrap_or_default();
        let mut this = Self {
            use_ssh: conn.ssh.is_some(),
            name: field("My database", &conn.name, cx),
            host: field("", &conn.host, cx),
            port: field("Default", &number(conn.port), cx),
            user: field("", &conn.user, cx),
            password: secret(&secrets.password, cx),
            database: field("", &conn.database, cx),
            ca_file: field("Path to a PEM file, empty for the system's own", &conn.ca_file, cx),
            master: field("mymaster", &conn.sentinel_master, cx),
            region: field("us-east-1", &conn.region, cx),
            creds: field("Path to a .creds file, instead of a user", &conn.nats_creds, cx),
            ssh_host: field("bastion.example.com", &ssh.host, cx),
            ssh_port: field("22", &number(ssh.port), cx),
            ssh_user: field("", &ssh.user, cx),
            ssh_key: field("Path to a private key, empty for a password", &ssh.key_file, cx),
            ssh_secret: secret(&secrets.ssh, cx),
            status: Status::default(),
            original: vec![],
            conn,
        };
        this.original = this.filled_in(cx);
        ui::focus(&this.name, window, cx);
        this
    }

    fn filled_in(&self, cx: &App) -> Vec<String> {
        let fields = [
            &self.name, &self.host, &self.port, &self.user, &self.password, &self.database,
            &self.ca_file, &self.master, &self.region, &self.creds, &self.ssh_host, &self.ssh_port,
            &self.ssh_user, &self.ssh_key, &self.ssh_secret,
        ];
        let fields = fields.into_iter().map(|field| field.read(cx).text().to_string());
        fields.chain([format!("{:?} {}", self.conn, self.use_ssh)]).collect()
    }

    /// Closes without saving. A stray click must not throw away what was typed.
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filled_in(cx) == self.original {
            return cx.emit(FormEvent::Close);
        }
        let detail = "What you changed in this form is not saved.";
        confirm("Close without saving?", detail, "Close", window, cx, |_, _, cx| {
            cx.emit(FormEvent::Close)
        });
    }

    fn read(&self, cx: &App) -> anyhow::Result<(Connection, Secrets)> {
        let text = |field: &Entity<TextField>| field.read(cx).text().trim().to_string();
        let port = |field: &Entity<TextField>, default: u16| match text(field).as_str() {
            "" => Ok(default),
            port => port.parse::<u16>().map_err(|_| anyhow::anyhow!("\"{port}\" is not a port")),
        };
        let kind = self.conn.kind;
        let ssh = Ssh {
            host: text(&self.ssh_host),
            port: port(&self.ssh_port, 22)?,
            user: text(&self.ssh_user),
            key_file: text(&self.ssh_key),
        };
        if self.use_ssh && (ssh.host.is_empty() || ssh.user.is_empty()) {
            anyhow::bail!("Fill in the SSH host and user");
        }
        let host = text(&self.host);
        if host.is_empty() && kind != Kind::S3 {
            anyhow::bail!("Fill in the host");
        }
        let name = text(&self.name);
        let conn = Connection {
            id: if self.conn.id.is_empty() { new_id() } else { self.conn.id.clone() },
            name: if name.is_empty() { format!("{} {host}", kind.label()) } else { name },
            host,
            port: port(&self.port, kind.default_port(self.conn.tls))?,
            user: text(&self.user),
            database: text(&self.database),
            ca_file: text(&self.ca_file),
            sentinel_master: text(&self.master),
            region: text(&self.region),
            nats_creds: text(&self.creds),
            ssh: self.use_ssh.then_some(ssh),
            ..self.conn.clone()
        };
        // Passwords may start or end with a space, so they are not trimmed.
        let secrets = Secrets {
            password: self.password.read(cx).text().into(),
            ssh: if self.use_ssh { self.ssh_secret.read(cx).text().into() } else { String::new() },
        };
        Ok((conn, secrets))
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.read(cx) {
            Ok((conn, secrets)) => {
                let job = async move { connect(conn, secrets).await.map(|_| ()) };
                self.work("Connecting…", job, window, cx, |this, _, _, _| {
                    this.status.say("The connection works")
                });
            }
            Err(err) => self.status.fail(&err),
        }
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        match self.read(cx) {
            Ok(saved) => cx.emit(FormEvent::Save(Box::new(saved))),
            Err(err) => self.status.fail(&err),
        }
        cx.notify();
    }

    /// Lets the window report a failed save here instead of losing the input.
    pub fn fail(&mut self, err: &anyhow::Error, cx: &mut Context<Self>) {
        self.status.fail(err);
        cx.notify();
    }

    fn switch(
        &self,
        name: &'static str,
        on: bool,
        cx: &mut Context<Self>,
        flip: fn(&mut Self),
    ) -> impl IntoElement + use<> {
        check(name, name, on).on_click(cx.listener(move |this, _, _, cx| {
            flip(this);
            cx.notify();
        }))
    }

    fn render_fields(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (kind, mode) = (self.conn.kind, self.conn.redis_mode);
        let many = matches!(kind, Kind::Scylla | Kind::Nats)
            || (kind == Kind::Redis && mode != RedisMode::Single);
        let database = match kind {
            Kind::Nats => None,
            Kind::Redis if mode == RedisMode::Cluster => None,
            Kind::Redis => Some("Database number"),
            Kind::Scylla => Some("Keyspace"),
            Kind::S3 => Some("Bucket"),
            _ => Some("Database"),
        };
        let (user, password) = match kind {
            Kind::S3 => ("Access key", "Secret key"),
            Kind::Nats => ("User", "Password or token"),
            _ => ("User", "Password"),
        };
        let kinds = Kind::ALL.map(|other| {
            choice(other.label(), other.label(), other == kind).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.conn.kind = other;
                    this.status.say("");
                    cx.notify();
                },
            ))
        });
        let modes = [
            ("Single server", RedisMode::Single),
            ("Cluster", RedisMode::Cluster),
            ("Sentinel", RedisMode::Sentinel),
        ];
        let modes = modes.map(|(name, other)| {
            choice(name, name, other == mode).on_click(cx.listener(move |this, _, _, cx| {
                this.conn.redis_mode = other;
                cx.notify();
            }))
        });
        let switches = row()
            .child(self.switch("Read-only", self.conn.read_only, cx, |this| {
                this.conn.read_only = !this.conn.read_only
            }))
            .child(self.switch("TLS", self.conn.tls, cx, |this| this.conn.tls = !this.conn.tls))
            .child(self.switch("SSH tunnel", self.use_ssh, cx, |this| {
                this.use_ssh = !this.use_ssh
            }));
        let skip = "Do not check the certificate (unsafe)";
        let skip = self.switch(skip, self.conn.tls_skip_verify, cx, |this| {
            this.conn.tls_skip_verify = !this.conn.tls_skip_verify
        });
        col()
            .id("fields")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_2()
            .child(row().flex_wrap().children(kinds))
            .child(line("Name", self.name.clone()))
            .when(kind == Kind::Redis, |el| el.child(line("Mode", row().children(modes))))
            .child(line(if many { "Hosts" } else { "Host" }, self.host.clone()))
            .when(many, |el| {
                el.child(line("", label("Separate several with commas, e.g. a:7000, b:7001")))
            })
            .when(kind == Kind::S3, |el| el.child(line("", label("Leave empty for AWS"))))
            .child(line("Port", self.port.clone()))
            .when(kind == Kind::ClickHouse, |el| {
                el.child(line("", label("The HTTP port: 8123, or 8443 with TLS")))
            })
            .when(kind == Kind::Redis && mode == RedisMode::Sentinel, |el| {
                el.child(line("Master name", self.master.clone()))
            })
            .when(kind == Kind::S3, |el| el.child(line("Region", self.region.clone())))
            .child(line(user, self.user.clone()))
            .child(line(password, self.password.clone()))
            .when(kind == Kind::Nats, |el| el.child(line("Credentials", self.creds.clone())))
            .when_some(database, |el, name| el.child(line(name, self.database.clone())))
            .child(line("Options", switches))
            .when(self.conn.tls, |el| {
                // The S3 library has no way to skip the check.
                el.child(line("CA file", self.ca_file.clone()))
                    .when(kind != Kind::S3, |el| el.child(line("", row().child(skip))))
            })
            .when(self.use_ssh, |el| {
                el.child(line("SSH host", self.ssh_host.clone()))
                    .child(line("SSH port", self.ssh_port.clone()))
                    .child(line("SSH user", self.ssh_user.clone()))
                    .child(line("SSH key file", self.ssh_key.clone()))
                    .child(line("Password/passphrase", self.ssh_secret.clone()))
            })
    }
}

fn line(name: impl Into<SharedString>, content: impl IntoElement) -> Div {
    row()
        .flex_none()
        .child(label(name).w(px(140.)))
        .child(div().flex_1().min_w_0().child(content))
}

impl Render for Form {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let buttons = row()
            .flex_none()
            .p_3()
            .justify_end()
            .child(
                button("test", "Test")
                    .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
            )
            .child(
                button("cancel", "Cancel")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Close))),
            )
            .child(
                primary("save", "Save").on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            );
        div()
            .absolute()
            .inset_0()
            .occlude()
            .key_context("Dialog")
            .on_action(cx.listener(|this, _: &CloseDialog, window, cx| this.dismiss(window, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.dismiss(window, cx)),
            )
            .bg(theme::scrim())
            .flex()
            .items_center()
            .justify_center()
            .child(
                col()
                    .occlude()
                    .w(px(640.))
                    .h(px(620.))
                    .max_h(gpui::relative(0.94))
                    .bg(theme::panel())
                    .border_1()
                    .border_color(theme::border())
                    .rounded_md()
                    .overflow_hidden()
                    .child(self.render_fields(cx))
                    .child(self.status.bar())
                    .child(buttons),
            )
    }
}
