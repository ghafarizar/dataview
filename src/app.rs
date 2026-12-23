//! Main window: saved connections and their tables on the left, open tabs on the right.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Context as _;
use gpui::{
    AnyElement, AnyView, App, ClickEvent, Context, Decorations, Entity, MouseButton, MouseDownEvent, PathPromptOptions, Pixels, Point, Role, SharedString, Subscription,
    Task, Window, div, point, prelude::*, px, uniform_list,
};
use serde::{Deserialize, Serialize};

use crate::complete::Names;
use crate::config::{self, Connection, Folder, Kind, Saved, SavedRequest, Secrets};
use crate::db::{Class, Object};
use crate::frame::frame;
use crate::http::Request;
use crate::net;
use crate::text::{TextEvent, TextField};
use crate::theme::{self, Theme};
use crate::ui::{
    Ask, BAR, Menu, Tip, arrow, button, col, confirm, dot, icon, icon_button, label, logo, primary, row,
    svg_button, theme_button, tip, toolbar,
};
use crate::view::form::{Db, Form, FormEvent, connect};
use crate::view::http::{self, HttpView, SaveRequest};
use crate::view::nats::NatsView;
use crate::view::object::ObjectView;
use crate::view::query::{self, File, QueryView};
use crate::view::redis::RedisView;
use crate::view::s3::S3View;
use crate::view::table::TableView;
use crate::wireguard;

const GLOBE: &[u8] = include_bytes!("../assets/icons/globe.svg");
const TAKEN: &str = "There is already a folder named";
const QUERY: &str = "The text in this query tab will be lost.";
const UNSAVED: &str = "The changes to this file are not saved.";
const REQUEST: &str = "The HTTP request in this tab will be lost.";
const EDITED: &str = "This tab has changes that are not saved.";
const OPEN: &str = "Its transaction is not committed. Closing rolls it back.";
const BUSY: &str = "This tab is still working. Closing it stops the work.";

#[derive(Default)]
struct Server {
    conn: Connection,
    db: Option<Db>,
    /// Connecting or loading the table list. Dropping it cancels.
    task: Option<Task<()>>,
    error: Option<String>,
    objects: Vec<Object>,
    names: Rc<RefCell<Names>>,
    /// The commit mode, shared with its query tabs.
    manual: Rc<Cell<bool>>,
    /// Files of its saved queries.
    queries: Vec<PathBuf>,
    queries_closed: bool,
    open: bool,
    /// Open schemas, and with a class the open folders inside them.
    folders: HashSet<(String, Option<Class>)>,
}

impl Server {
    fn new(conn: Connection) -> Self {
        let manual = Rc::new(Cell::new(conn.manual_commit));
        Self { conn, manual, ..Default::default() }
    }

    fn open_schema(&mut self, schema: &str) {
        // Most of the time the tables are what is wanted.
        let folders = [None, Some(Class::Table)].map(|class| (schema.to_string(), class));
        self.folders.extend(folders);
    }
}

struct Tab {
    id: usize,
    /// Id of the connection, or for an HTTP request the id it is saved under, if it is.
    server: String,
    kind: Option<Kind>,
    what: What,
    /// The table, or what else is open.
    title: SharedString,
    /// Missing until the tab is looked at and its server is connected.
    view: Option<TabView>,
}

struct TabView {
    view: AnyView,
    /// What would be lost by closing the tab, if anything.
    unsaved: Box<dyn Fn(&App) -> Option<&'static str>>,
    query: Option<Entity<QueryView>>,
    http: Option<Entity<HttpView>>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum What {
    /// One thing out of the sidebar.
    Object(Object),
    /// The text as it was when the tab opened.
    Query(String),
    /// A query file and the text in the editor, which can be newer.
    File(File, String),
    /// The one view of a Redis, S3 or NATS server.
    Browser,
    /// An HTTP request as it was when the tab opened.
    Http(Box<Request>),
}

/// The tabs, as kept on disk between two runs.
#[derive(Default, Serialize, Deserialize)]
struct Session {
    active: usize,
    /// Connection id, or the one of a saved request, and content.
    tabs: Vec<(String, What)>,
}

impl Tab {
    /// The saved request it shows. None as well if that was deleted.
    fn saved<'a>(&self, requests: &'a [SavedRequest]) -> Option<&'a SavedRequest> {
        requests.iter().find(|saved| saved.id == self.server)
    }

    fn unsaved(&self, requests: &[SavedRequest], cx: &App) -> Option<&'static str> {
        if let What::Http(request) = &self.what {
            let view = self.view.as_ref().and_then(|view| view.http.as_ref());
            let now = view.map_or_else(|| (**request).clone(), |view| view.read(cx).request(cx));
            return match self.saved(requests) {
                Some(saved) => (now != saved.request).then_some(EDITED),
                None => (now != Request::default()).then_some(REQUEST),
            };
        }
        match (&self.view, &self.what) {
            (Some(view), _) => (view.unsaved)(cx),
            (None, What::Query(text)) => (!text.trim().is_empty()).then_some(QUERY),
            (None, What::File(file, text)) => (file.text != *text).then_some(UNSAVED),
            (None, _) => None,
        }
    }
}

impl Tab {
    /// Name of the tab, and whether what is saved differs or it has an open transaction.
    fn title(&self, requests: &[SavedRequest], cx: &App) -> (SharedString, bool) {
        if let What::Http(request) = &self.what {
            if let Some(saved) = self.saved(requests) {
                return (saved.name.clone().into(), self.unsaved(requests, cx).is_some());
            }
            let view = self.view.as_ref().and_then(|view| view.http.as_ref());
            return (http::name(view.map_or(&request.url, |view| view.read(cx).url(cx))).into(), false);
        }
        let view = self.view.as_ref().and_then(|view| view.query.as_ref());
        let (file, edited) = match (view, &self.what) {
            (Some(view), _) => (view.read(cx).file(), view.read(cx).is_edited(cx)),
            (None, What::File(file, text)) => (Some(file), file.text != *text),
            _ => (None, false),
        };
        let open = view.is_some_and(|view| {
            view.read(cx).in_transaction() || view.read(cx).has_changes(cx)
        });
        file.map_or((self.title.clone(), open), |file| (file.name().into(), edited || open))
    }
}

/// What is being dragged in the sidebar.
#[derive(Clone)]
struct Dragged {
    id: String,
    folder: bool,
    name: SharedString,
}

/// One visible line of the sidebar.
enum Line {
    /// A folder with connections.
    Folder(usize),
    Server(usize),
    /// Heading above the saved queries of a connection.
    Queries { server: usize, count: usize, open: bool },
    Query { server: usize, query: usize },
    /// A schema, or with a class one of the folders inside it.
    Schema { server: usize, key: (String, Option<Class>), count: usize, open: bool },
    Object { server: usize, object: usize },
    /// A saved HTTP request.
    Request(usize),
}

pub struct Workspace {
    servers: Vec<Server>,
    folders: Vec<Folder>,
    requests: Vec<SavedRequest>,
    /// Names of WireGuard tunnels, and which of them are up.
    tunnels: Vec<String>,
    up: HashSet<String>,
    selected: Option<usize>,
    /// Id of the selected folder, empty when a connection or nothing is selected.
    folder: String,
    /// Id of the selected HTTP request, or empty.
    request: String,
    menu: Option<Menu<Self>>,
    /// Asks for the name of a folder.
    ask: Option<Ask>,
    filter: Entity<TextField>,
    /// With how many folders each line is inside of.
    lines: Vec<(usize, Line)>,
    tabs: Vec<Tab>,
    active: usize,
    next_tab: usize,
    form: Option<(Entity<Form>, Subscription)>,
    error: Option<SharedString>,
    /// The theme the user picked. Without one the system decides.
    theme: Option<Theme>,
    /// The saved file could not be read, so writing would destroy it.
    locked: bool,
    /// The session file as last written. `None` leaves the file alone.
    session: Option<String>,
    _events: [Subscription; 2],
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| TextField::line("Filter by name", cx));
        let events = cx.subscribe_in(&filter, window, |this, _, event, _, cx| {
            if matches!(event, TextEvent::Changed) {
                this.rebuild(cx);
            }
        });
        let system = cx.observe_window_appearance(window, |this, window, _| {
            theme::apply(this.theme, window);
        });
        let (saved, error) = match config::load() {
            Ok(saved) => (saved, None),
            Err(err) => (Saved::default(), Some(format!("{err:#}").into())),
        };
        let mut this = Self {
            servers: saved.connections.into_iter().map(Server::new).collect(),
            folders: saved.folders,
            requests: saved.requests,
            tunnels: saved.tunnels,
            up: HashSet::new(),
            selected: None,
            folder: String::new(),
            request: String::new(),
            menu: None,
            ask: None,
            filter,
            lines: vec![],
            tabs: vec![],
            active: 0,
            next_tab: 0,
            form: None,
            locked: error.is_some(),
            error,
            theme: None,
            session: None,
            _events: [events, system],
        };
        match config::load_theme() {
            Ok(theme) => this.theme = theme,
            Err(err) => this.report(&err, cx),
        }
        theme::apply(this.theme, window);
        if !this.locked
            && let Err(err) = this.restore(window, cx)
        {
            this.report(&err.context("Could not reopen the tabs"), cx);
        }
        this.rebuild(cx);
        // shortcut: two windows on one connections file overwrite each other's tabs, give each
        // its own file if that becomes common.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |this, cx| this.save_session(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // They can also be changed from outside, and nothing tells about that.
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(names) = this.update(cx, |this, _| this.tunnels.clone()) else { break };
                let up = move || Ok(names.into_iter().filter(|name| wireguard::is_up(name)).collect());
                let up: HashSet<String> = net::blocking(up).await.unwrap_or_default();
                let shown = this.update(cx, |this, cx| {
                    if this.up != up {
                        this.up = up;
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        })
        .detach();
        this
    }

    pub fn switch_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let theme = if theme::is_light() { Theme::Dark } else { Theme::Light };
        self.theme = Some(theme);
        theme::apply(self.theme, window);
        if let Err(err) = config::save_theme(theme) {
            self.report(&err.context("The theme is not remembered"), cx);
        }
    }

    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) -> anyhow::Result<()> {
        let text = config::load_session()?;
        let session = match &*text {
            "" => Session::default(),
            text => serde_json::from_str(text).with_context(|| {
                let path = config::session_path().unwrap_or_default();
                format!("{} is not valid, fix or remove it", path.display())
            })?,
        };
        self.session = Some(text);
        let mut active = 0;
        for (ix, (id, what)) in session.tabs.into_iter().enumerate() {
            let server = self.position(&id);
            // The connection can have been removed from the file.
            if server.is_none() && !matches!(what, What::Http(_)) {
                continue;
            }
            if ix <= session.active {
                active = self.tabs.len();
            }
            let tab = self.add_tab(server, what);
            self.tabs[tab].server = id;
        }
        self.activate(active, window, cx);
        Ok(())
    }

    /// Writes down the open tabs if they changed. False if they are not safe on disk.
    fn save_session(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(last) = &self.session else { return false };
        let tabs = self.tabs.iter().map(|tab| {
            let query = tab.view.as_ref().and_then(|view| view.query.as_ref());
            let http = tab.view.as_ref().and_then(|view| view.http.as_ref());
            let what = match query {
                _ if let Some(http) = http => What::Http(Box::new(http.read(cx).request(cx))),
                Some(query) => {
                    let (query, text) = (query.read(cx), query.read(cx).text(cx).to_string());
                    match query.file() {
                        Some(file) => What::File(file.clone(), text),
                        None => What::Query(text),
                    }
                }
                None => tab.what.clone(),
            };
            (tab.server.clone(), what)
        });
        let session = Session { active: self.active, tabs: tabs.collect() };
        let result = serde_json::to_string_pretty(&session).map_err(Into::into).and_then(|text| {
            if text != *last {
                config::save_session(&text)?;
            }
            anyhow::Ok(text)
        });
        match result {
            Ok(text) => self.session = Some(text),
            Err(err) => {
                // Not tried again, or the message would come back every second.
                self.session = None;
                self.report(&err.context("Open tabs are no longer remembered"), cx);
            }
        }
        self.session.is_some()
    }

    /// Something would be lost if the window closed now.
    pub fn unsaved(&mut self, cx: &mut Context<Self>) -> bool {
        let kept = self.save_session(cx);
        self.tabs.iter().any(|tab| {
            let query = tab.view.as_ref().and_then(|view| view.query.as_ref());
            let open = query.is_some_and(|query| {
                query.read(cx).in_transaction() || query.read(cx).has_changes(cx)
            });
            let safe = kept && !open && matches!(tab.what, What::Query(_) | What::File(..) | What::Http(_));
            !safe && tab.unsaved(&self.requests, cx).is_some()
        })
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).text().trim().to_lowercase();
        let mut lines = vec![];
        self.add_folder("", 0, &filter, &mut lines);
        self.lines = lines;
        cx.notify();
    }

    fn add_folder(&self, id: &str, depth: usize, filter: &str, lines: &mut Vec<(usize, Line)>) {
        let inside = |ix: &usize| self.folders[*ix].parent == id;
        let mut folders: Vec<_> = (0..self.folders.len()).filter(inside).collect();
        folders.sort_by_cached_key(|ix| self.folders[*ix].name.to_lowercase());
        for ix in folders {
            lines.push((depth, Line::Folder(ix)));
            if !self.folders[ix].closed || !filter.is_empty() {
                self.add_folder(&self.folders[ix].id, depth + 1, filter, lines);
            }
        }
        for ix in (0..self.servers.len()).filter(|ix| self.servers[*ix].conn.folder == id) {
            lines.push((depth, Line::Server(ix)));
            if self.servers[ix].open {
                lines.extend(self.query_lines(ix, filter).into_iter().map(|line| (depth, line)));
                lines.extend(self.object_lines(ix, filter).into_iter().map(|line| (depth, line)));
            }
        }
        let shown = |ix: &usize| {
            let saved = &self.requests[*ix];
            saved.folder == id && saved.name.to_lowercase().contains(filter)
        };
        let mut requests: Vec<_> = (0..self.requests.len()).filter(shown).collect();
        requests.sort_by_cached_key(|ix| self.requests[*ix].name.to_lowercase());
        lines.extend(requests.into_iter().map(|ix| (depth, Line::Request(ix))));
    }

    fn query_lines(&self, server: usize, filter: &str) -> Vec<Line> {
        let Server { queries, queries_closed, .. } = &self.servers[server];
        let found: Vec<_> = (0..queries.len())
            .filter(|ix| query::name(&queries[*ix]).to_lowercase().contains(filter))
            .collect();
        if found.is_empty() {
            return vec![];
        }
        let open = !queries_closed || !filter.is_empty();
        let mut lines = vec![Line::Queries { server, count: found.len(), open }];
        if open {
            lines.extend(found.into_iter().map(|query| Line::Query { server, query }));
        }
        lines
    }

    fn list_queries(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.position(id) else { return };
        match config::queries_path(id).and_then(|folder| query::list(&folder)) {
            Ok(queries) => self.servers[ix].queries = queries,
            Err(err) => self.report(&err, cx),
        }
        self.rebuild(cx);
    }

    fn open_query(&mut self, id: &str, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match File::open(path) {
            Ok(file) => self.open_file(id, file, window, cx),
            Err(err) => {
                self.report(&err, cx);
                self.list_queries(id, cx);
            }
        }
    }

    /// Lets open tabs follow a file that was renamed, or deleted.
    fn query_moved(&mut self, old: &Path, new: Option<PathBuf>, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            let view = tab.view.as_ref().and_then(|view| view.query.as_ref());
            match (view, &mut tab.what) {
                (Some(view), _) => view.update(cx, |view, cx| {
                    if view.file().is_some_and(|file| file.path == old) {
                        view.moved(new.clone(), cx);
                    }
                }),
                (None, What::File(file, text)) if file.path == old => match &new {
                    Some(new) => file.path.clone_from(new),
                    None => tab.what = What::Query(std::mem::take(text)),
                },
                _ => {}
            }
        }
    }

    fn rename_query(&mut self, ix: usize, old: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Connection { id, kind, .. } = self.servers[ix].conn.clone();
        let name = query::name(&old);
        let then = move |this: &mut Self, name: String, _: &mut Window, cx: &mut Context<Self>| {
            let renamed = config::queries_path(&id).and_then(|folder| {
                let new = query::place(&folder, &name, kind, Some(&old))?;
                std::fs::rename(&old, &new).context("Could not rename the query")?;
                Ok(new)
            });
            match renamed {
                Ok(new) => this.query_moved(&old, Some(new), cx),
                Err(err) => this.report(&err, cx),
            }
            this.list_queries(&id, cx);
        };
        self.ask = Some(Ask::open("Rename query", &name, window, cx, Self::ask, then));
        cx.notify();
    }

    fn delete_query(&mut self, ix: usize, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.servers[ix].conn.id.clone();
        let question = format!("Delete the saved query {}?", query::name(&path));
        let detail = "This cannot be undone. If it is open, its tab stays, as a query that is not saved.";
        confirm(&question, detail, "Delete", window, cx, move |this, _, cx| {
            match std::fs::remove_file(&path).context("Could not delete the query") {
                Ok(()) => this.query_moved(&path, None, cx),
                Err(err) => this.report(&err, cx),
            }
            this.list_queries(&id, cx);
        });
    }

    fn object_lines(&self, server: usize, filter: &str) -> Vec<Line> {
        let state = &self.servers[server];
        let matches = |object: &Object| {
            let full = format!("{}.{}", object.schema, object.name);
            filter.is_empty() || full.to_lowercase().contains(filter)
        };
        let mut lines = vec![];
        let found: Vec<_> =
            (0..state.objects.len()).filter(|ix| matches(&state.objects[*ix])).collect();
        let object = |ix: &usize| &state.objects[*ix];
        let folder = |objects: &[usize], class: Option<Class>| {
            let key = (object(&objects[0]).schema.clone(), class);
            let open = state.folders.contains(&key) || !filter.is_empty();
            (Line::Schema { server, key, count: objects.len(), open }, open)
        };
        for schema in found.chunk_by(|a, b| object(a).schema == object(b).schema) {
            let (line, open) = folder(schema, None);
            lines.push(line);
            if !open {
                continue;
            }
            for class in schema.chunk_by(|a, b| object(a).class == object(b).class) {
                let (line, open) = folder(class, Some(object(&class[0]).class));
                lines.push(line);
                if open {
                    lines.extend(class.iter().map(|ix| Line::Object { server, object: *ix }));
                }
            }
        }
        lines
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.servers.iter().position(|server| server.conn.id == id)
    }

    fn click_server(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.select(Some(ix), "");
        let server = &mut self.servers[ix];
        match &server.db {
            None if server.task.is_none() => self.connect(ix, window, cx),
            Some(Db::Sql(_)) => server.open = !server.open,
            _ => {}
        }
        if !self.servers[ix].conn.kind.is_sql() {
            self.open(ix, What::Browser, window, cx);
        }
        self.rebuild(cx);
    }

    fn connect(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let server = &mut self.servers[ix];
        server.error = None;
        let conn = server.conn.clone();
        let id = conn.id.clone();
        let job = net::run(async move {
            let secret = conn.id.clone();
            let secrets = net::blocking(move || Secrets::load(&secret)).await?;
            connect(conn, secrets).await
        });
        server.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| {
                let Some(ix) = this.position(&id) else { return };
                let down = this.tunnels.iter().filter(|name| !this.up.contains(*name)).cloned();
                let down: Vec<_> = down.collect();
                let server = &mut this.servers[ix];
                server.task = None;
                match result {
                    Ok(db) => {
                        let sql = matches!(db, Db::Sql(_));
                        server.db = Some(db);
                        if sql {
                            this.load_objects(ix, window, cx);
                        }
                        this.activate(this.active, window, cx);
                    }
                    Err(err) => {
                        let mut error = format!("{err:#}");
                        // Often the reason, and the error itself cannot tell.
                        if !down.is_empty() {
                            error += &format!("\n\nWireGuard was down: {}", down.join(", "));
                        }
                        server.error = Some(error);
                    }
                }
                this.rebuild(cx);
            })
            .ok();
        }));
        cx.notify();
    }

    /// Lists the WireGuard tunnels, to bring them up or down.
    fn open_tunnels(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if self.tunnels.is_empty() {
            return self.add_tunnel(window, cx);
        }
        let mut menu = Menu::open(at, Self::menu, window, cx);
        for name in self.tunnels.clone() {
            let up = !self.up.contains(&name);
            let word = if up { "up" } else { "down" };
            menu = menu.item(format!("Bring {name} {word}"), move |this, _, cx| {
                this.switch_tunnel(name.clone(), up, cx)
            });
        }
        menu = menu.line().item("Add tunnel", |this, window, cx| this.add_tunnel(window, cx));
        // One that is up stays in the list, so that it is not forgotten.
        for name in self.tunnels.iter().filter(|name| !self.up.contains(*name)).cloned() {
            menu = menu.item(format!("Remove {name} from this list"), move |this, _, cx| {
                this.rearrange(cx, |this| this.tunnels.retain(|other| *other != name))
            });
        }
        self.menu = Some(menu);
    }

    fn add_tunnel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = match cfg!(windows) {
            true => "Name of the tunnel in the WireGuard app",
            false => "WireGuard name, as in wg-quick up",
        };
        self.ask = Some(Ask::open(title, "", window, cx, Self::ask, |this, name, _, cx| {
            match wireguard::check(&name) {
                Err(err) => this.report(&err, cx),
                Ok(()) if this.tunnels.contains(&name) => {}
                Ok(()) => this.rearrange(cx, |this| this.tunnels.push(name)),
            }
        }));
        cx.notify();
    }

    fn switch_tunnel(&mut self, name: String, up: bool, cx: &mut Context<Self>) {
        let job = net::blocking(move || wireguard::switch(&name, up));
        cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| match result {
                Err(err) => this.report(&err, cx),
                // It worked now, so what went wrong before is no longer true.
                Ok(()) if this.error.as_ref().is_some_and(|err| err.starts_with(wireguard::FAILED)) => {
                    this.error = None;
                    cx.notify();
                }
                Ok(()) => {}
            })
            .ok();
        })
        .detach();
    }

    /// What concerns the whole window: the theme and WireGuard.
    fn render_tools(&self, cx: &mut Context<Self>) -> gpui::Div {
        let up: Vec<_> = self.tunnels.iter().filter(|name| self.up.contains(*name)).cloned().collect();
        let name = match (self.tunnels.is_empty(), up.is_empty()) {
            (true, _) => "Add a WireGuard tunnel".to_string(),
            (_, true) => "WireGuard is down".into(),
            _ => format!("WireGuard is up: {}", up.join(", ")),
        };
        // Green while one is up, so that it is not left up by accident.
        let shield = icon(include_bytes!("../assets/icons/shield.svg"), 16.);
        let shield = shield.when(!up.is_empty(), |icon| icon.text_color(theme::ok()));
        let open = cx.listener(|this, event: &ClickEvent, window, cx| {
            this.open_tunnels(event.position(), window, cx)
        });
        let button = svg_button("wireguard", name.clone(), shield).on_click(open);
        // It would cover the first item of the menu.
        let button = button.when(self.menu.is_none(), |el| el.tooltip(tip(name)));
        row().flex_none().gap_1().child(theme_button()).child(button)
    }

    fn load_objects(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let server = &mut self.servers[ix];
        let Some(Db::Sql(db)) = server.db.clone() else { return };
        server.error = None;
        let id = server.conn.id.clone();
        self.list_queries(&id, cx);
        let server = &mut self.servers[ix];
        let columns = db.clone();
        let objects = net::run(async move { db.objects().await });
        server.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = objects.await;
            let listed = this.update(cx, |this, cx| {
                let Some(ix) = this.position(&id) else { return false };
                let server = &mut this.servers[ix];
                let listed = result.is_ok();
                match result {
                    Ok(objects) => {
                        // Open the first schema, which is the most likely one to be wanted.
                        if let Some(first) = objects.first().filter(|_| server.folders.is_empty()) {
                            server.open_schema(&first.schema);
                        }
                        server.names.borrow_mut().objects.clone_from(&objects);
                        server.objects = objects;
                        server.open = true;
                    }
                    Err(err) => {
                        server.task = None;
                        server.error = Some(format!("{err:#}"));
                    }
                }
                this.rebuild(cx);
                listed
            });
            if !listed.unwrap_or(false) {
                return;
            }
            // Only suggestions need these, so the list does not wait for them.
            let result = net::run(async move { columns.columns().await }).await;
            this.update(cx, |this, cx| {
                let Some(ix) = this.position(&id) else { return };
                let server = &mut this.servers[ix];
                server.task = None;
                match result {
                    Ok(columns) => server.names.borrow_mut().columns = columns,
                    Err(err) => {
                        let err = err.context("Could not read the columns to suggest");
                        server.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Opens a tab, or shows the one that already has the same content.
    fn open(&mut self, server: usize, what: What, window: &mut Window, cx: &mut Context<Self>) {
        let id = &self.servers[server].conn.id;
        let same = |tab: &Tab| tab.server == *id && tab.what == what;
        let found = match what {
            What::Query(_) | What::File(..) => None,
            _ => self.tabs.iter().position(same),
        };
        let ix = found.unwrap_or_else(|| self.add_tab(Some(server), what));
        self.activate(ix, window, cx);
    }

    fn open_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.add_tab(None, What::Http(Box::default()));
        self.activate(ix, window, cx);
    }

    /// Opens a saved request, or shows the tab it is open in.
    fn open_saved(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.select(None, "");
        self.request = id.into();
        let Some(saved) = self.requests.iter().find(|saved| saved.id == id) else { return };
        let what = What::Http(Box::new(saved.request.clone()));
        let open = self.tabs.iter().position(|tab| tab.server == id);
        let ix = open.unwrap_or_else(|| {
            let ix = self.add_tab(None, what);
            self.tabs[ix].server = id.into();
            ix
        });
        self.activate(ix, window, cx);
    }

    /// Saves the request in a tab. The first time it asks for a name.
    fn save_request(&mut self, tab: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.tabs.iter().find(|shown| shown.id == tab) else { return };
        let Some(view) = shown.view.as_ref().and_then(|view| view.http.clone()) else { return };
        if let Some(saved) = shown.saved(&self.requests) {
            let saved = SavedRequest { request: view.read(cx).request(cx), ..saved.clone() };
            return self.store_request(tab, &view, saved, cx);
        }
        let folder = self.folders.iter().find(|folder| folder.id == self.folder);
        let title = match folder {
            Some(folder) => format!("Save request in {}", folder.name),
            None => "Save request".into(),
        };
        let folder = folder.map(|folder| folder.id.clone()).unwrap_or_default();
        let name = http::name(view.read(cx).url(cx));
        self.ask = Some(Ask::open(title, &name, window, cx, Self::ask, move |this, name, _, cx| {
            let request = view.read(cx).request(cx);
            let saved = SavedRequest { id: config::new_id(), name, folder, request };
            this.store_request(tab, &view, saved, cx);
        }));
        cx.notify();
    }

    fn store_request(
        &mut self,
        tab: usize,
        view: &Entity<HttpView>,
        saved: SavedRequest,
        cx: &mut Context<Self>,
    ) {
        let (id, request) = (saved.id.clone(), saved.request.clone());
        let done = format!("Saved as {}", saved.name);
        self.rearrange(cx, |this| match this.requests.iter_mut().find(|old| old.id == saved.id) {
            Some(old) => *old = saved,
            None => {
                // Show where it went.
                let folder = this.folders.iter_mut().find(|folder| folder.id == saved.folder);
                folder.into_iter().for_each(|folder| folder.closed = false);
                this.requests.push(saved);
            }
        });
        // Not there if writing the file failed.
        if self.requests.iter().any(|saved| saved.id == id && saved.request == request) {
            self.tabs.iter_mut().filter(|shown| shown.id == tab).for_each(|tab| tab.server = id.clone());
            view.update(cx, |view, cx| view.say(done, cx));
        }
    }

    fn rename_request(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = self.requests.iter().find(|saved| saved.id == id) else { return };
        let old = saved.name.clone();
        self.ask = Some(Ask::open("Rename request", &old, window, cx, Self::ask, move |this, name, _, cx| {
            this.rearrange(cx, |this| {
                if let Some(saved) = this.requests.iter_mut().find(|saved| saved.id == id) {
                    saved.name = name;
                }
            });
        }));
        cx.notify();
    }

    fn delete_request(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = self.requests.iter().find(|saved| saved.id == id) else { return };
        let question = format!("Delete the saved request {}?", saved.name);
        let detail = "This cannot be undone. If it is open, its tab stays, as a request that is not saved.";
        confirm(&question, detail, "Delete", window, cx, move |this, _, cx| {
            this.rearrange(cx, |this| this.requests.retain(|saved| saved.id != id));
        });
    }

    fn add_tab(&mut self, server: Option<usize>, what: What) -> usize {
        self.next_tab += 1;
        let conn = server.map(|server| &self.servers[server].conn);
        let title = match &what {
            What::Object(object) => object.name.clone(),
            What::Query(_) | What::File(..) => "Query".into(),
            What::Browser => conn.map_or("", |conn| conn.kind.label()).into(),
            // Its title follows the URL.
            What::Http(_) => String::new(),
        };
        self.tabs.push(Tab {
            id: self.next_tab,
            server: conn.map(|conn| conn.id.clone()).unwrap_or_default(),
            kind: conn.map(|conn| conn.kind),
            title: title.into(),
            what,
            view: None,
        });
        self.tabs.len() - 1
    }

    /// The connection a tab belongs to, and the schema if it shows something in one.
    fn place(&self, tab: &Tab, cx: &App) -> String {
        if let What::Http(request) = &tab.what {
            let view = tab.view.as_ref().and_then(|view| view.http.as_ref());
            return format!("HTTP {}", view.map_or(&*request.method, |view| view.read(cx).method()));
        }
        let name = self.position(&tab.server).map_or("", |ix| &self.servers[ix].conn.name);
        match &tab.what {
            What::Object(object) => format!("{name} / {}", object.schema),
            _ => name.to_string(),
        }
    }

    /// Shows a tab. Only now is its server connected and its content loaded.
    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = ix;
        cx.notify();
        let Some(tab) = self.tabs.get(ix).filter(|tab| tab.view.is_none()) else { return };
        let what = tab.what.clone();
        if let What::Http(request) = what {
            let view = cx.new(|cx| HttpView::new(*request, window, cx));
            let id = tab.id;
            cx.subscribe_in(&view, window, move |this, _, _: &SaveRequest, window, cx| {
                this.save_request(id, window, cx)
            })
            .detach();
            // The tab itself compares it with what is saved.
            let unsaved = Box::new(|_: &App| None);
            let view = TabView { view: view.clone().into(), unsaved, query: None, http: Some(view) };
            self.tabs[ix].view = Some(view);
            return;
        }
        let Some(server) = self.position(&tab.server) else { return };
        let Server { db, task, error, .. } = &self.servers[server];
        match db.clone() {
            Some(db) => {
                let view = self.make_view(server, db, what, window, cx);
                self.tabs[ix].view = Some(view);
            }
            // After a failure it is up to the user to try again.
            None if task.is_none() && error.is_none() => self.connect(server, window, cx),
            None => {}
        }
    }

    fn make_view(
        &self,
        server: usize,
        db: Db,
        what: What,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabView {
        fn tab_view<V: Render>(
            view: Entity<V>,
            unsaved: impl Fn(&V, &App) -> Option<&'static str> + 'static,
        ) -> TabView {
            let watched = view.clone();
            let unsaved = Box::new(move |cx: &App| unsaved(watched.read(cx), cx));
            TabView { view: view.into(), unsaved, query: None, http: None }
        }
        let Connection { database, read_only, .. } = self.servers[server].conn.clone();
        match (db, what) {
            (Db::Sql(db), What::Object(object)) if object.class.has_rows() => {
                let view = cx.new(|cx| TableView::new(db, object, read_only, window, cx));
                tab_view(view, |view, cx| {
                    // Busy with edits staged means a save is running.
                    view.is_edited(cx).then_some(if view.status.busy() { BUSY } else { EDITED })
                })
            }
            (Db::Sql(db), What::Object(object)) => {
                tab_view(cx.new(|cx| ObjectView::new(db, object, window, cx)), |_, _| None)
            }
            (Db::Sql(db), what) => {
                let (text, file) = match what {
                    What::File(file, text) => (text, Some(file)),
                    What::Query(text) => (text, None),
                    _ => (String::new(), None),
                };
                let Server { conn, names, manual, .. } = &self.servers[server];
                let schema = match conn.kind {
                    Kind::Postgres => "public".into(),
                    Kind::ClickHouse if conn.database.is_empty() => "default".into(),
                    _ => conn.database.clone(),
                };
                let id = conn.id.clone();
                // Only fails without a config directory, and then no connection could be saved.
                let folder = config::queries_path(&id).unwrap_or_default();
                let (names, manual) = (names.clone(), manual.clone());
                let server = query::Server { db, kind: conn.kind, read_only, schema, names, manual, folder };
                let view = cx.new(|cx| QueryView::new(server, text, file, window, cx));
                cx.subscribe(&view, move |this, _, event, cx| match event {
                    query::Event::Saved => this.list_queries(&id, cx),
                    query::Event::Mode => this.keep_mode(&id, cx),
                })
                .detach();
                let unsaved = |view: &QueryView, cx: &App| {
                    let reason = if view.file().is_some() { UNSAVED } else { QUERY };
                    let edited = view.is_edited(cx).then_some(reason);
                    match view.in_transaction() {
                        true => Some(OPEN),
                        false if view.has_changes(cx) => Some(EDITED),
                        false => edited,
                    }
                };
                TabView { query: Some(view.clone()), ..tab_view(view, unsaved) }
            }
            (Db::Redis(db), _) => {
                let view = cx.new(|cx| RedisView::new(db, read_only, window, cx));
                tab_view(view, |view, cx| view.is_edited(cx).then_some(EDITED))
            }
            (Db::S3(db), _) => {
                let view = cx.new(|cx| S3View::new(db, database, read_only, window, cx));
                tab_view(view, |view, _| view.status.busy().then_some(BUSY))
            }
            (Db::Nats(db), _) => {
                let view = cx.new(|cx| NatsView::new(db, read_only, window, cx));
                tab_view(view, |view, cx| view.is_edited(cx).then_some(EDITED))
            }
        }
    }

    fn close_tab(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else { return };
        match tab.unsaved(&self.requests, cx) {
            None => self.remove_tab(id, window, cx),
            Some(reason) => {
                confirm("Close this tab?", reason, "Close", window, cx, move |this, window, cx| {
                    this.remove_tab(id, window, cx)
                })
            }
        }
    }

    fn remove_tab(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) else { return };
        self.tabs.remove(ix);
        if self.active > ix || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.activate(self.active, window, cx);
    }

    /// Disconnects and runs `then`, after asking if open tabs would lose something.
    fn disconnect(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, usize, &mut Context<Self>) + 'static,
    ) {
        let id = self.servers[ix].conn.id.clone();
        let mut tabs = self.tabs.iter().filter(|tab| tab.server == id);
        let reason = tabs.find_map(|tab| tab.unsaved(&self.requests, cx));
        let close = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            let Some(ix) = this.position(&id) else { return };
            this.tabs.retain(|tab| tab.server != id);
            this.active = this.active.min(this.tabs.len().saturating_sub(1));
            this.servers[ix] = Server::new(this.servers[ix].conn.clone());
            then(this, ix, cx);
            this.activate(this.active, window, cx);
            this.rebuild(cx);
        };
        match reason {
            None => close(self, window, cx),
            Some(reason) => {
                confirm("Close all tabs of this connection?", reason, "Close", window, cx, close)
            }
        }
    }

    fn open_form(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = ix else {
            let conn = Connection { folder: self.folder.clone(), ..Default::default() };
            return self.show_form(conn, Secrets::default(), window, cx);
        };
        let conn = self.servers[ix].conn.clone();
        let id = conn.id.clone();
        let job = net::blocking(move || Secrets::load(&id));
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(secrets) => this.show_form(conn, secrets, window, cx),
                // Opening the form without the password would erase it on save.
                Err(err) => this.report(&err, cx),
            })
            .ok();
        })
        .detach();
    }

    fn report(&mut self, err: &anyhow::Error, cx: &mut Context<Self>) {
        self.error = Some(format!("{err:#}").into());
        cx.notify();
    }

    fn show_form(
        &mut self,
        conn: Connection,
        secrets: Secrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = cx.new(|cx| Form::new(conn, secrets, window, cx));
        let events = cx.subscribe_in(&form, window, |this, _, event, window, cx| match event {
            FormEvent::Close => {
                this.form = None;
                cx.notify();
            }
            FormEvent::Save(saved) => {
                let (conn, secrets) = (**saved).clone();
                this.save(conn, secrets, window, cx);
            }
        });
        self.form = Some((form, events));
        cx.notify();
    }

    fn write(&self) -> anyhow::Result<()> {
        if self.locked {
            anyhow::bail!("The connections file could not be read, so it was left untouched");
        }
        let connections = self.servers.iter().map(|server| server.conn.clone()).collect();
        config::save(&Saved {
            folders: self.folders.clone(),
            connections,
            requests: self.requests.clone(),
            tunnels: self.tunnels.clone(),
        })
    }

    /// Remembers the commit mode picked in a query tab.
    fn keep_mode(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.position(id) else { return };
        let server = &mut self.servers[ix];
        server.conn.manual_commit = server.manual.get();
        if let Err(err) = self.write() {
            self.report(&err.context("The commit mode is not remembered"), cx);
        }
    }

    fn select(&mut self, server: Option<usize>, folder: &str) {
        self.selected = server;
        self.folder = folder.to_string();
        self.request.clear();
    }

    /// Changes folders, requests or tunnels and writes the file. Undone if writing fails.
    fn rearrange(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Self)) {
        let (folders, requests) = (self.folders.clone(), self.requests.clone());
        let tunnels = self.tunnels.clone();
        let places: Vec<_> = self.servers.iter().map(|s| s.conn.folder.clone()).collect();
        change(self);
        if let Err(err) = self.write() {
            (self.folders, self.requests, self.tunnels) = (folders, requests, tunnels);
            for (server, place) in self.servers.iter_mut().zip(places) {
                server.conn.folder = place;
            }
            self.report(&err, cx);
        }
        self.rebuild(cx);
    }

    /// The folder `id` is `outer`, or somewhere inside it.
    fn is_inside(&self, id: &str, outer: &str) -> bool {
        let mut at = Some(id);
        while let Some(id) = at {
            if id == outer {
                return true;
            }
            at = self.folders.iter().find(|folder| folder.id == id).map(|folder| &*folder.parent);
        }
        false
    }

    /// Whether a folder may be called `name` inside `parent`. If not, says why. `except` is the
    /// folder that is being renamed or moved, or that is about to go away.
    fn is_free(&mut self, name: &str, parent: &str, except: &str, cx: &mut Context<Self>) -> bool {
        let name = name.to_lowercase();
        let taken = self.folders.iter().find(|folder| {
            folder.parent == parent && folder.id != except && folder.name.to_lowercase() == name
        });
        let Some(taken) = taken else {
            // An earlier refusal is settled now. Other messages stay.
            self.error.take_if(|error| error.starts_with(TAKEN));
            return true;
        };
        let place = self.folders.iter().find(|folder| folder.id == parent);
        let place = place.map_or("at the top level".into(), |place| format!("in {}", place.name));
        let err = anyhow::anyhow!("{TAKEN} {} {place}", taken.name);
        self.report(&err, cx);
        false
    }

    fn drop_into(&mut self, dragged: &Dragged, target: &str, cx: &mut Context<Self>) {
        let Dragged { id, folder, name } = dragged;
        if *folder && (self.is_inside(target, id) || !self.is_free(name, target, id, cx)) {
            return;
        }
        self.rearrange(cx, |this| {
            if *folder {
                this.folders.iter_mut().filter(|f| f.id == *id).for_each(|f| f.parent = target.into());
            } else if let Some(ix) = this.position(id) {
                this.servers[ix].conn.folder = target.into();
            } else if let Some(saved) = this.requests.iter_mut().find(|saved| saved.id == *id) {
                saved.folder = target.into();
            }
            // Show where it went.
            this.folders.iter_mut().filter(|f| f.id == target).for_each(|f| f.closed = false);
        });
    }

    fn ask(&mut self) -> &mut Option<Ask> {
        &mut self.ask
    }

    fn menu(&mut self) -> &mut Option<Menu<Self>> {
        &mut self.menu
    }

    /// The menu of a line in the sidebar, or of the empty part below them.
    fn open_menu(
        &mut self,
        line: Option<usize>,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Shows what the menu is about, and folders act on what is selected.
        match line.map(|ix| &self.lines[ix].1) {
            None => self.select(None, ""),
            Some(Line::Folder(ix)) => self.select(None, &self.folders[*ix].id.clone()),
            Some(Line::Request(ix)) => {
                let id = self.requests[*ix].id.clone();
                self.select(None, "");
                self.request = id;
            }
            Some(
                Line::Server(server)
                | Line::Queries { server, .. }
                | Line::Query { server, .. }
                | Line::Schema { server, .. }
                | Line::Object { server, .. },
            ) => self.select(Some(*server), ""),
        }
        let menu = Menu::open(event.position, Self::menu, window, cx);
        let create = |menu: Menu<Self>| {
            menu.item("New connection", |this: &mut Self, window, cx| this.open_form(None, window, cx))
                .item("New folder", |this: &mut Self, window, cx| this.new_folder(window, cx))
                .item("New HTTP request", |this: &mut Self, window, cx| this.open_request(window, cx))
        };
        let menu = match line.map(|ix| &self.lines[ix].1) {
            None => create(menu),
            Some(Line::Folder(_)) => create(menu)
                .line()
                .item("Rename folder", |this, window, cx| this.rename_folder(window, cx))
                .item("Remove folder", |this, window, cx| this.remove_folder(window, cx)),
            Some(Line::Request(ix)) => {
                let id = self.requests[*ix].id.clone();
                let (renamed, deleted) = (id.clone(), id.clone());
                menu.item("Open", move |this, window, cx| this.open_saved(&id, window, cx))
                    .item("Rename", move |this, window, cx| this.rename_request(renamed.clone(), window, cx))
                    .item("Delete", move |this, window, cx| this.delete_request(deleted.clone(), window, cx))
            }
            Some(Line::Server(ix)) => {
                let ix = *ix;
                self.server_items(ix, menu)
                    .line()
                    .item("Edit connection", move |this, window, cx| this.open_form(Some(ix), window, cx))
                    .item("Remove connection", move |this, window, cx| this.delete(ix, window, cx))
            }
            Some(Line::Query { server, query }) => {
                let (ix, path) = (*server, self.servers[*server].queries[*query].clone());
                let id = self.servers[ix].conn.id.clone();
                let (renamed, deleted) = (path.clone(), path.clone());
                menu.item("Open", move |this, window, cx| this.open_query(&id, path.clone(), window, cx))
                    .item("Rename", move |this, window, cx| this.rename_query(ix, renamed.clone(), window, cx))
                    .item("Delete", move |this, window, cx| this.delete_query(ix, deleted.clone(), window, cx))
            }
            Some(Line::Queries { server, .. } | Line::Schema { server, .. } | Line::Object { server, .. }) => {
                self.server_items(*server, menu)
            }
        };
        self.menu = Some(menu);
    }

    /// What can be done with a connection without changing it.
    fn server_items(&self, ix: usize, menu: Menu<Self>) -> Menu<Self> {
        let server = &self.servers[ix];
        let sql = server.conn.kind.is_sql();
        let menu = match (sql, &server.db) {
            // Opening a tab connects first.
            (true, _) => menu
                .item("New query", move |this: &mut Self, window, cx| {
                    this.open(ix, What::Query(String::new()), window, cx)
                })
                .item("Open query file", move |this, window, cx| this.open_files(ix, window, cx)),
            _ => menu.item("Open", move |this, window, cx| this.click_server(ix, window, cx)),
        };
        let menu = match &server.db {
            Some(_) if sql => menu
                .line()
                .item("Reload", move |this, window, cx| this.load_objects(ix, window, cx)),
            None if server.task.is_none() && sql => menu
                .line()
                .item("Connect", move |this, window, cx| this.connect(ix, window, cx)),
            _ => menu,
        };
        if server.db.is_none() && server.task.is_none() {
            return menu;
        }
        menu.item("Disconnect", move |this, window, cx| this.disconnect(ix, window, cx, |_, _, _| {}))
    }

    fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parent = self.folder.clone();
        let inside = self.folders.iter().find(|folder| folder.id == parent);
        let title = match inside {
            Some(folder) => format!("New folder in {}", folder.name),
            None => "New folder".into(),
        };
        self.ask = Some(Ask::open(title, "", window, cx, Self::ask, move |this, name, _, cx| {
            if !this.is_free(&name, &parent, "", cx) {
                return;
            }
            this.rearrange(cx, |this| {
                this.folders.iter_mut().filter(|f| f.id == parent).for_each(|f| f.closed = false);
                let id = config::new_id();
                this.folders.push(Folder { id, name, parent, closed: false });
            });
        }));
        cx.notify();
    }

    fn rename_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.folder.clone();
        let Some(folder) = self.folders.iter().find(|folder| folder.id == id) else { return };
        let (old, parent) = (folder.name.clone(), folder.parent.clone());
        let then = move |this: &mut Self, name: String, _: &mut Window, cx: &mut Context<Self>| {
            if !this.is_free(&name, &parent, &id, cx) {
                return;
            }
            this.rearrange(cx, |this| {
                this.folders.iter_mut().filter(|f| f.id == id).for_each(|f| f.name = name.clone());
            });
        };
        self.ask = Some(Ask::open("Rename folder", &old, window, cx, Self::ask, then));
        cx.notify();
    }

    fn remove_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.folder.clone();
        let Some(folder) = self.folders.iter().find(|folder| folder.id == id) else { return };
        let parent = folder.parent.clone();
        let question = format!("Remove the folder {}?", folder.name);
        // The folders inside move up, where their names can be taken.
        let inside: Vec<_> =
            self.folders.iter().filter(|f| f.parent == id).map(|f| f.name.clone()).collect();
        if !inside.iter().all(|name| self.is_free(name, &parent, &id, cx)) {
            return;
        }
        let detail = "What is inside it moves one level up. Nothing else is removed.";
        confirm(&question, detail, "Remove", window, cx, move |this, _, cx| {
            this.select(None, "");
            this.rearrange(cx, |this| {
                this.folders.retain(|folder| folder.id != id);
                let folders = this.folders.iter_mut().map(|folder| &mut folder.parent);
                let servers = this.servers.iter_mut().map(|server| &mut server.conn.folder);
                let requests = this.requests.iter_mut().map(|saved| &mut saved.folder);
                let inside = folders.chain(servers).chain(requests).filter(|place| **place == id);
                inside.for_each(|place| place.clone_from(&parent));
            });
        });
    }

    /// Asks for query files and opens each in a tab of this connection.
    fn open_files(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.servers[ix].conn.id.clone();
        let options =
            PathPromptOptions { files: true, directories: false, multiple: true, prompt: None };
        let picked = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Err(err)) => {
                    let err = err.context("Could not open the file dialog");
                    this.update(cx, |this, cx| this.report(&err, cx)).ok();
                    return;
                }
                _ => return,
            };
            for path in paths {
                let file = net::blocking(move || File::open(path)).await;
                let shown = this.update_in(cx, |this, window, cx| match file {
                    Ok(file) => this.open_file(&id, file, window, cx),
                    Err(err) => this.report(&err, cx),
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn open_file(&mut self, id: &str, file: File, window: &mut Window, cx: &mut Context<Self>) {
        let same = |path: &PathBuf| *path == file.path;
        let open = self.tabs.iter().position(|tab| {
            let view = tab.view.as_ref().and_then(|view| view.query.as_ref());
            let shown = match (view, &tab.what) {
                (Some(view), _) => view.read(cx).file(),
                (None, What::File(file, _)) => Some(file),
                _ => None,
            };
            tab.server == id && shown.is_some_and(|shown| same(&shown.path))
        });
        if let Some(open) = open {
            return self.activate(open, window, cx);
        }
        let Some(server) = self.position(id) else { return };
        let text = file.text.clone();
        self.open(server, What::File(file, text), window, cx);
    }

    fn save(
        &mut self,
        conn: Connection,
        secrets: Secrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = conn.id.clone();
        let job = net::blocking(move || secrets.save(&id));
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| {
                match result.and_then(|()| this.store(conn)) {
                    Err(err) => {
                        if let Some((form, _)) = &this.form {
                            form.update(cx, |form, cx| form.fail(&err, cx));
                        }
                    }
                    Ok(ix) => {
                        this.form = None;
                        this.select(Some(ix), "");
                        if this.servers[ix].db.is_some() {
                            // The open connection still uses the old settings.
                            this.disconnect(ix, window, cx, |_, _, _| {});
                        }
                    }
                }
                this.rebuild(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Adds or replaces a connection and writes the file. Undone if writing fails.
    fn store(&mut self, conn: Connection) -> anyhow::Result<usize> {
        if let Some(ix) = self.position(&conn.id) {
            let previous = std::mem::replace(&mut self.servers[ix].conn, conn);
            if let Err(err) = self.write() {
                self.servers[ix].conn = previous;
                return Err(err);
            }
            return Ok(ix);
        }
        self.servers.push(Server::new(conn));
        if let Err(err) = self.write() {
            self.servers.pop();
            return Err(err);
        }
        Ok(self.servers.len() - 1)
    }

    fn delete(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let question = format!("Remove {} from the list?", self.servers[ix].conn.name);
        let mut detail =
            "The saved settings and password are deleted. The database is not touched.".to_string();
        let id = self.servers[ix].conn.id.clone();
        if let Ok(folder) = config::queries_path(&id)
            && query::list(&folder).is_ok_and(|queries| !queries.is_empty())
        {
            detail += &format!(" Its saved queries stay in {}.", folder.display());
        }
        confirm(&question, &detail, "Remove", window, cx, move |this, window, cx| {
            let Some(ix) = this.position(&id) else { return };
            this.disconnect(ix, window, cx, |this, ix, cx| {
                let removed = this.servers.remove(ix);
                if let Err(err) = this.write() {
                    this.servers.insert(ix, removed);
                    return this.report(&err, cx);
                }
                this.select(None, "");
                let job = net::blocking(move || Secrets::delete(&removed.conn.id));
                cx.spawn(async move |this, cx| {
                    if let Err(err) = job.await {
                        this.update(cx, |this, cx| this.report(&err, cx)).ok();
                    }
                })
                .detach();
            });
        });
    }

    fn render_line(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let (depth, line) = &self.lines[ix];
        let shift = 14. * *depth as f32;
        // Anything can be dropped on any line, and then goes to the folder that line is in.
        let target = match line {
            Line::Folder(ix) => self.folders[*ix].id.clone(),
            Line::Request(ix) => self.requests[*ix].folder.clone(),
            Line::Server(server)
            | Line::Queries { server, .. }
            | Line::Query { server, .. }
            | Line::Schema { server, .. }
            | Line::Object { server, .. } => {
                self.servers[*server].conn.folder.clone()
            }
        };
        let drag = |id: &str, folder: bool, name: &str| Dragged {
            id: id.to_string(),
            folder,
            name: name.to_string().into(),
        };
        let base = row()
            .id(ix)
            .h(px(26.))
            .w_full()
            .pr_2()
            .pl(px(8. + shift))
            .text_sm()
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .drag_over::<Dragged>(|style, _, _, _| style.bg(theme::selection()))
            .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| {
                this.drop_into(dragged, &target, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event, window, cx| {
                    cx.stop_propagation();
                    this.open_menu(Some(ix), event, window, cx)
                }),
            );
        let text = |text: &str| div().flex_1().min_w_0().truncate().child(text.to_string());
        match line {
            Line::Folder(ix) => {
                let folder = &self.folders[*ix];
                let id = folder.id.clone();
                let open = !folder.closed || !self.filter.read(cx).text().trim().is_empty();
                let folder_icon = include_bytes!("../assets/icons/folder.svg");
                base.when(self.folder == id, |el| el.bg(theme::raised()))
                    .child(arrow(open))
                    .child(icon(folder_icon, 16.))
                    .child(text(&folder.name))
                    .on_drag(drag(&id, true, &folder.name), |dragged, at, _, cx| {
                        // Next to the pointer, to leave the folder below it readable.
                        let shift = at + point(px(16.), px(12.));
                        cx.new(|_| Tip { text: dragged.name.clone(), shift })
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select(None, &id);
                        this.rearrange(cx, |this| {
                            let folder = this.folders.iter_mut().find(|folder| folder.id == id);
                            folder.into_iter().for_each(|folder| folder.closed = !folder.closed);
                        });
                    }))
                    .into_any_element()
            }
            Line::Server(ix) => {
                let (ix, server) = (*ix, &self.servers[*ix]);
                let state = if server.task.is_some() {
                    theme::warn()
                } else if server.error.is_some() {
                    theme::danger()
                } else if server.db.is_some() {
                    theme::ok()
                } else {
                    theme::border()
                };
                base.when(self.selected == Some(ix), |el| el.bg(theme::raised()))
                    .child(div().size(px(8.)).flex_none().rounded_full().bg(state))
                    .child(logo(server.conn.kind, 16.))
                    .child(text(&server.conn.name))
                    .when(server.conn.read_only, |el| el.child(label("read-only").text_xs()))
                    .on_drag(drag(&server.conn.id, false, &server.conn.name), |dragged, at, _, cx| {
                        // Next to the pointer, to leave the folder below it readable.
                        let shift = at + point(px(16.), px(12.));
                        cx.new(|_| Tip { text: dragged.name.clone(), shift })
                    })
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.click_server(ix, window, cx)),
                    )
                    .into_any_element()
            }
            Line::Request(ix) => {
                let saved = &self.requests[*ix];
                let (id, method) = (saved.id.clone(), saved.request.method.clone());
                let color = http::method_color(&method);
                base.when(self.request == id, |el| el.bg(theme::raised()))
                    // As wide as the dot and the logo of a connection, so that names line up.
                    .child(div().flex_none().min_w(px(32.)).text_xs().text_color(color).child(method))
                    .child(text(&saved.name))
                    .on_drag(drag(&id, false, &saved.name), |dragged, at, _, cx| {
                        // Next to the pointer, to leave the folder below it readable.
                        let shift = at + point(px(16.), px(12.));
                        cx.new(|_| Tip { text: dragged.name.clone(), shift })
                    })
                    .on_click(cx.listener(move |this, _, window, cx| this.open_saved(&id, window, cx)))
                    .into_any_element()
            }
            Line::Queries { server, count, open } => {
                let server = *server;
                base.pl(px(22. + shift))
                    .child(arrow(*open))
                    .child(text("Saved queries"))
                    .child(label(count.to_string()).text_xs())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let closed = &mut this.servers[server].queries_closed;
                        *closed = !*closed;
                        this.rebuild(cx);
                    }))
                    .into_any_element()
            }
            Line::Query { server, query } => {
                let (ix, path) = (*server, self.servers[*server].queries[*query].clone());
                let id = self.servers[ix].conn.id.clone();
                let (renamed, deleted) = (path.clone(), path.clone());
                let rename = cx.listener(move |this: &mut Self, _, window, cx| {
                    cx.stop_propagation();
                    this.rename_query(ix, renamed.clone(), window, cx)
                });
                let delete = cx.listener(move |this: &mut Self, _, window, cx| {
                    cx.stop_propagation();
                    this.delete_query(ix, deleted.clone(), window, cx)
                });
                let rename_icon = include_bytes!("../assets/icons/pencil.svg");
                let delete_icon = include_bytes!("../assets/icons/trash-2.svg");
                let tools = row()
                    .gap_0()
                    .flex_none()
                    .invisible()
                    .group_hover("query", |style| style.visible())
                    .child(icon_button("rename", "Rename query", rename_icon).p(px(3.)).on_click(rename))
                    .child(icon_button("delete", "Delete query", delete_icon).p(px(3.)).on_click(delete));
                base.group("query")
                    .pl(px(38. + shift))
                    .child(text(&query::name(&path)))
                    .child(tools)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(Some(ix), "");
                        this.open_query(&id, path.clone(), window, cx)
                    }))
                    .into_any_element()
            }
            Line::Schema { server, key, count, open } => {
                let (server, key) = (*server, key.clone());
                let (indent, name) = match key.1 {
                    None => (22., &*key.0),
                    Some(class) => (38., class.label()),
                };
                base.pl(px(indent + shift))
                    .when(key.1.is_some(), |el| el.text_color(theme::muted()))
                    .child(arrow(*open))
                    .child(text(name))
                    .child(label(count.to_string()).text_xs())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let server = &mut this.servers[server];
                        if !server.folders.remove(&key) {
                            match key.1 {
                                None => server.open_schema(&key.0),
                                Some(_) => drop(server.folders.insert(key.clone())),
                            }
                        }
                        this.rebuild(cx);
                    }))
                    .into_any_element()
            }
            Line::Object { server, object } => {
                let (server, object) = (*server, self.servers[*server].objects[*object].clone());
                let name = div().flex_none().max_w_full().truncate().child(object.name.clone());
                let detail = label(object.detail.clone()).flex_1().min_w_0().truncate().text_xs();
                base.pl(px(60. + shift))
                    .child(name)
                    .child(detail)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(Some(server), "");
                        this.open(server, What::Object(object.clone()), window, cx)
                    }))
                    .into_any_element()
            }
        }
    }

    fn render_actions(&self, ix: usize, server: &Server, cx: &mut Context<Self>) -> gpui::Div {
        let connected = server.db.is_some();
        let sql = connected && server.conn.kind.is_sql();
        let query = cx.listener(move |this: &mut Self, _, window, cx| {
            this.open(ix, What::Query(String::new()), window, cx)
        });
        let reload =
            cx.listener(move |this: &mut Self, _, window, cx| this.load_objects(ix, window, cx));
        let disconnect = cx.listener(move |this: &mut Self, _, window, cx| {
            this.disconnect(ix, window, cx, |_, _, _| {})
        });
        let edit = cx
            .listener(move |this: &mut Self, _, window, cx| this.open_form(Some(ix), window, cx));
        let remove = cx.listener(move |this: &mut Self, _, window, cx| this.delete(ix, window, cx));
        let reload_icon = include_bytes!("../assets/icons/refresh-cw.svg");
        let disconnect_icon = include_bytes!("../assets/icons/unplug.svg");
        let edit_icon = include_bytes!("../assets/icons/pencil.svg");
        let remove_icon = include_bytes!("../assets/icons/trash-2.svg");
        row()
            .flex_none()
            .gap_1()
            .h(px(BAR))
            .px_2()
            .border_color(theme::border())
            .when(sql, |el| {
                let open = cx.listener(move |this, _, window, cx| this.open_files(ix, window, cx));
                let icon = include_bytes!("../assets/icons/folder-open.svg");
                el.child(primary("query", "New query").on_click(query))
                    .child(icon_button("open", "Open a query file from elsewhere", icon).on_click(open))
            })
            .child(div().flex_1())
            .when(sql, |el| el.child(icon_button("reload", "Reload", reload_icon).on_click(reload)))
            .when(connected || server.task.is_some(), |el| {
                let button = icon_button("disconnect", "Disconnect", disconnect_icon);
                el.child(button.on_click(disconnect))
            })
            .child(icon_button("edit", "Edit connection", edit_icon).on_click(edit))
            .child(icon_button("remove", "Remove connection", remove_icon).on_click(remove))
    }

    /// For the selected folder or HTTP request.
    fn render_other_actions(&self, cx: &mut Context<Self>) -> gpui::Div {
        let (id, folder) = (self.request.clone(), self.request.is_empty());
        let deleted = id.clone();
        let rename = cx.listener(move |this: &mut Self, _, window, cx| match folder {
            true => this.rename_folder(window, cx),
            false => this.rename_request(id.clone(), window, cx),
        });
        let remove = cx.listener(move |this: &mut Self, _, window, cx| match folder {
            true => this.remove_folder(window, cx),
            false => this.delete_request(deleted.clone(), window, cx),
        });
        let (rename_name, remove_name) = match folder {
            true => ("Rename folder", "Remove folder"),
            false => ("Rename request", "Delete request"),
        };
        let rename_icon = include_bytes!("../assets/icons/pencil.svg");
        let remove_icon = include_bytes!("../assets/icons/trash-2.svg");
        row()
            .flex_none()
            .gap_1()
            .h(px(BAR))
            .px_2()
            .justify_end()
            .border_color(theme::border())
            .child(icon_button("rename", rename_name, rename_icon).on_click(rename))
            .child(icon_button("remove", remove_name, remove_icon).on_click(remove))
    }

    fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selected = self.selected.and_then(|ix| Some((ix, self.servers.get(ix)?)));
        let actions = match selected {
            Some((ix, server)) => Some(self.render_actions(ix, server, cx)),
            None => {
                let request = self.requests.iter().any(|saved| saved.id == self.request);
                (request || !self.folder.is_empty()).then(|| self.render_other_actions(cx))
            }
        };
        let error = selected.and_then(|(_, server)| server.error.clone()).map(|error| {
            div()
                .id("server-error")
                .flex_none()
                .max_h(px(180.))
                .overflow_y_scroll()
                .p_2()
                .border_t_1()
                .border_color(theme::border())
                .text_sm()
                .text_color(theme::danger())
                .child(error)
        });
        let folder_icon = include_bytes!("../assets/icons/folder-plus.svg");
        let search = toolbar()
            .gap_1()
            .child(div().flex_1().min_w(px(80.)).child(self.filter.clone()))
            .child(
                icon_button("new", "New connection", include_bytes!("../assets/icons/plus.svg"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
            )
            .child(
                icon_button("new-folder", "New folder", folder_icon)
                    .on_click(cx.listener(|this, _, window, cx| this.new_folder(window, cx))),
            )
            .child(
                icon_button("new-request", "New HTTP request", GLOBE)
                    .on_click(cx.listener(|this, _, window, cx| this.open_request(window, cx))),
            )
            // Usually in the title bar, but the system may draw that itself.
            .when(window.window_decorations() == Decorations::Server, |el| el.child(self.render_tools(cx)));
        let list = uniform_list(
            "servers",
            self.lines.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                range.map(|ix| this.render_line(ix, cx)).collect::<Vec<_>>()
            }),
        );
        col()
            .w(px(290.))
            .flex_none()
            .h_full()
            .bg(theme::panel())
            .border_r_1()
            .border_color(theme::border())
            .child(search)
            .children(self.ask.as_ref().map(Ask::render))
            .child(
                // Below the last line is outside every folder.
                col()
                    .id("connections")
                    .flex_1()
                    .min_h_0()
                    .on_drop(cx.listener(|this, dragged: &Dragged, _, cx| {
                        this.drop_into(dragged, "", cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event, window, cx| this.open_menu(None, event, window, cx)),
                    )
                    .child(list.flex_1().min_h_0()),
            )
            .children(error)
            // Below the list, so the list does not move when the buttons change.
            .children(actions.map(|actions| actions.border_t_1()))
    }

    fn render_tab(&self, ix: usize, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (id, active) = (tab.id, ix == self.active);
        let (title, edited) = tab.title(&self.requests, cx);
        let place = self.place(tab, cx);
        // Tells functions with the same name apart.
        let detail = if let What::Object(object) = &tab.what { &*object.detail } else { "" };
        let path: SharedString = format!("{place} · {title}{detail}").into();
        let close = div()
            .id(("close", id))
            .role(Role::Button)
            .aria_label("Close tab")
            .p(px(3.))
            .rounded_sm()
            .hover(|style| style.bg(theme::hover()))
            .child(icon(include_bytes!("../assets/icons/x.svg"), 14.))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_tab(id, window, cx);
            }));
        let names = col()
            .min_w(px(60.))
            .max_w(px(240.))
            .child(label(place).text_xs().truncate())
            .child(
                row()
                    .gap_1()
                    .children(edited.then(dot))
                    .child(div().min_w_0().text_sm().truncate().child(title)),
            );
        row()
            .id(id)
            .role(Role::Tab)
            .aria_label(path.clone())
            .aria_selected(active)
            .tooltip(tip(path))
            .flex_none()
            .pl_3()
            .pr_2()
            .py_1()
            .rounded_md()
            .border_1()
            .cursor_pointer()
            .map(|el| match active {
                true => el.bg(theme::raised()).border_color(theme::accent()),
                false => el
                    .border_color(theme::border())
                    .text_color(theme::muted())
                    .hover(|style| style.bg(theme::raised())),
            })
            .child(match tab.kind {
                Some(kind) => logo(kind, 18.),
                None => icon(GLOBE, 18.).text_color(theme::accent()),
            })
            .child(names)
            .child(close)
            .on_click(cx.listener(move |this, _, window, cx| this.activate(ix, window, cx)))
    }

    /// Stands in for a tab whose server is not connected.
    fn render_waiting(&self, tab: &Tab, cx: &mut Context<Self>) -> gpui::Div {
        let ix = self.position(&tab.server);
        let error = ix.and_then(|ix| self.servers[ix].error.clone());
        let retry = ix.filter(|_| error.is_some()).map(|ix| {
            button("retry", "Try again")
                .on_click(cx.listener(move |this, _, window, cx| this.connect(ix, window, cx)))
        });
        let color = if error.is_some() { theme::danger() } else { theme::muted() };
        let text = error.unwrap_or_else(|| format!("Connecting to {}…", self.place(tab, cx)));
        let text = div().max_w(px(600.)).text_sm().text_color(color).child(text);
        col().size_full().items_center().justify_center().gap_3().child(text).children(retry)
    }

    fn render_content(&self, cx: &mut Context<Self>) -> gpui::Div {
        let Some(tab) = self.tabs.get(self.active) else {
            let hint = if self.servers.is_empty() {
                "Add a connection with +, or open an HTTP request with the globe"
            } else {
                "Pick a connection on the left, or open an HTTP request with the globe"
            };
            return col()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(hint)
                .child(label(Kind::ALL.map(Kind::label).join(", ")));
        };
        let tabs = self.tabs.iter().enumerate().map(|(ix, tab)| self.render_tab(ix, tab, cx));
        let bar = div()
            .id("tabs")
            .role(Role::TabList)
            .flex()
            .flex_none()
            .gap_1()
            .p_1()
            .overflow_x_scroll()
            .bg(theme::panel())
            .border_b_1()
            .border_color(theme::border())
            .children(tabs);
        // The id keeps scroll positions of different tabs apart.
        let content = match &tab.view {
            Some(view) => view.view.clone().into_any_element(),
            None => self.render_waiting(tab, cx).into_any_element(),
        };
        let body = div().id(("tab", tab.id)).flex_1().min_h_0().child(content);
        col().flex_1().min_h_0().child(bar).child(body)
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.error.clone().map(|error| {
            let dismiss = button("dismiss", "Dismiss").on_click(cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            }));
            toolbar()
                .bg(theme::deleted())
                .child(div().flex_1().min_w_0().text_sm().child(error))
                .child(dismiss)
        });
        let content = div()
            .relative()
            .flex()
            .size_full()
            .text_size(px(14.))
            .child(self.render_sidebar(window, cx))
            .child(
                col().flex_1().min_w_0().h_full().children(error).child(self.render_content(cx)),
            )
            .children(self.form.as_ref().map(|(form, _)| form.clone()))
            .children(self.menu.as_ref().map(|menu| menu.render(cx)));
        frame(content, self.render_tools(cx), window, cx)
    }
}
