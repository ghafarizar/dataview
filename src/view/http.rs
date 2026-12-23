//! An HTTP request, and below it the response.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClipboardItem, Context, Div, DragMoveEvent, Empty, Entity, EventEmitter, Hsla,
    Image, ImageFormat, ListAlignment, ListState, ObjectFit, PathPromptOptions, SharedString,
    Subscription, Window, div, img, prelude::*, px, relative,
};

use super::html::{self, Page};
use super::query::Save;
use super::s3::size;
use crate::http::{self, Auth, AuthKind, Body, METHODS, Pair, Raw, Request, Response};
use crate::net;
use crate::syntax::{self, Problem, Syntax};
use crate::text::{Paste, TextEvent, TextField};
use crate::theme;
use crate::ui::{
    self, Menu, Status, Work, button, check, choice, col, confirm, count, danger, icon_button, label, primary,
    row, toolbar, when_able,
};

/// The most text of a response that is shown.
const SHOWN: usize = 2_000_000;
/// The longest line that is shown in one piece.
const FOLD: usize = 2_000;

struct Splitter;

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Params,
    Auth,
    Headers,
    Body,
    Settings,
}

/// The tables with names and values.
#[derive(Clone, Copy, PartialEq)]
enum Table {
    Params,
    Headers,
    Form,
    Encoded,
}

struct Line {
    name: Entity<TextField>,
    value: Entity<TextField>,
    off: bool,
    file: bool,
    _events: [Subscription; 2],
}

struct AuthFields {
    kind: AuthKind,
    token: Entity<TextField>,
    user: Entity<TextField>,
    password: Entity<TextField>,
    name: Entity<TextField>,
    value: Entity<TextField>,
    in_url: bool,
}

struct Answer {
    response: Response,
    /// `None` if the body is not text.
    text: Option<String>,
    /// The text with line breaks, if it is JSON or XML.
    pretty: Option<String>,
    syntax: Option<Syntax>,
    page: Option<Arc<Page>>,
    image: Option<Arc<Image>>,
}

impl Answer {
    fn new(response: Response) -> Self {
        let ty = response.content_type();
        let image = ImageFormat::from_mime_type(&ty)
            .map(|format| Arc::new(Image::from_bytes(format, response.body.clone())));
        let text = response.text();
        let mut answer = Self { response, text, pretty: None, syntax: None, page: None, image };
        let Some(text) = &answer.text else { return answer };
        // Many servers send everything as plain text, or leave the type out.
        let start: String = text.trim_start().chars().take(14).collect::<String>().to_lowercase();
        if ty.contains("html") || start.starts_with("<!doctype html") || start.starts_with("<html") {
            answer.syntax = Some(Syntax::Markup);
            answer.page = Some(Arc::new(Page::new(text, &answer.response.url)));
        } else if ty.contains("xml") || start.starts_with("<?xml") {
            answer.syntax = Some(Syntax::Markup);
            answer.pretty = syntax::pretty_xml(text);
        } else if ty.contains("javascript") {
            answer.syntax = Some(Syntax::Script);
        } else {
            answer.pretty = http::pretty(text);
            let json = answer.pretty.is_some() || ty.contains("json");
            answer.syntax = json.then_some(Syntax::Json);
        }
        answer
    }

    /// The ways to look at it, the best one first.
    fn shows(&self) -> Vec<(SharedString, Show)> {
        let mut shows = vec![];
        if self.page.is_some() || self.image.is_some() {
            shows.push(("Preview".into(), Show::Preview));
        }
        if self.pretty.is_some() {
            shows.push(("Pretty".into(), Show::Pretty));
        }
        if self.text.is_some() || shows.is_empty() {
            let name = match shows.first() {
                None => "Body",
                Some((_, Show::Preview)) => "Source",
                Some(_) => "Raw",
            };
            shows.push((name.into(), Show::Raw));
        }
        shows.push((count(self.response.headers.len(), "headers").into(), Show::Headers));
        shows
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Show {
    /// The page or the picture.
    Preview,
    Pretty,
    Raw,
    Headers,
}

pub struct HttpView {
    method: String,
    url: Entity<TextField>,
    part: Part,
    tables: [Vec<Line>; 4],
    auth: AuthFields,
    body: Body,
    raw: Raw,
    text: Entity<TextField>,
    /// What is wrong with the raw body.
    problem: Option<Problem>,
    insecure: bool,
    stay: bool,
    answer: Option<Answer>,
    show: Show,
    /// What the user picked last, and what comes first in such an answer. For the next of its sort.
    wanted: Option<(Show, Show)>,
    /// Where the preview of a page is scrolled to.
    scroll: ListState,
    /// Offers a page to the browser.
    served: Option<net::Job<()>>,
    /// What `show` picks out of the answer.
    output: Entity<TextField>,
    /// The output is not exactly what came in.
    note: &'static str,
    menu: Option<Menu<Self>>,
    split: f32,
    status: Status,
    _events: Vec<Subscription>,
}

/// The user wants to keep the request in the sidebar.
pub struct SaveRequest;

impl EventEmitter<SaveRequest> for HttpView {}

impl Work for HttpView {
    fn status(&mut self) -> &mut Status {
        &mut self.status
    }
}

/// Short name for a tab: the address without the scheme and the parameters.
pub fn name(url: &str) -> String {
    let url = url.trim().split(['?', '#']).next().unwrap_or_default();
    let name = url.split_once("://").map_or(url, |(_, rest)| rest).trim_end_matches('/');
    if name.is_empty() { "New request".into() } else { name.into() }
}

pub fn method_color(method: &str) -> Hsla {
    match method {
        "GET" => theme::ok(),
        "POST" => theme::warn(),
        "PUT" | "PATCH" => theme::accent(),
        "DELETE" => theme::danger(),
        _ => theme::muted(),
    }
}

/// Cut to what the text field can draw quickly, and what was done to it.
pub(super) fn shorten(text: &str) -> (String, &'static str) {
    let mut end = text.len().min(SHOWN);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // shortcut: long lines get real line breaks, wrap them while drawing once the text field can.
    let (mut out, mut length, mut folded) = (String::with_capacity(end), 0, false);
    for c in text[..end].chars().filter(|c| *c != '\r') {
        if c == '\n' {
            length = 0;
        } else if length == FOLD {
            out.push('\n');
            (length, folded) = (1, true);
        } else {
            length += 1;
        }
        out.push(c);
    }
    let note = match (end < text.len(), folded) {
        (true, _) => "Only the start is shown. Copy and Save to file have all of it",
        (false, true) => "Long lines are folded here, but not in Copy and Save to file",
        _ => "",
    };
    (out, note)
}

impl HttpView {
    pub fn new(request: Request, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let line = |hint: &'static str, cx: &mut Context<Self>| cx.new(|cx| TextField::line(hint, cx));
        let secret = |hint: &'static str, cx: &mut Context<Self>| cx.new(|cx| TextField::password(hint, cx));
        let url = line("https://example.com/path, or paste a cURL command", cx);
        let auth = AuthFields {
            kind: AuthKind::None,
            token: secret("Token", cx),
            user: line("User", cx),
            password: secret("Password", cx),
            name: line("Name, e.g. X-API-Key", cx),
            value: secret("Value", cx),
            in_url: false,
        };
        let text = cx.new(|cx| TextField::area("Body", cx));
        let output = cx.new(|cx| {
            let mut field = TextField::area("", cx);
            field.set_read_only(true);
            field
        });
        let mut events = vec![cx.subscribe_in(&url, window, |this, _, event, window, cx| match event {
            TextEvent::Changed => this.url_changed(window, cx),
            TextEvent::Submit => this.send(window, cx),
            _ => {}
        })];
        for field in [&auth.token, &auth.user, &auth.password, &auth.name, &auth.value] {
            events.push(cx.subscribe_in(field, window, |this, _, event, window, cx| {
                if matches!(event, TextEvent::Submit) {
                    this.send(window, cx);
                }
            }));
        }
        events.push(cx.subscribe_in(&text, window, |this, _, event, window, cx| match event {
            TextEvent::Changed => this.check(cx),
            TextEvent::Submit => this.send(window, cx),
            _ => {}
        }));
        ui::focus(&url, window, cx);
        let mut this = Self {
            method: String::new(),
            url,
            part: Part::Params,
            tables: Default::default(),
            auth,
            body: Body::None,
            raw: Raw::Json,
            text,
            problem: None,
            insecure: false,
            stay: false,
            answer: None,
            show: Show::Raw,
            wanted: None,
            scroll: ListState::new(0, ListAlignment::Top, px(400.)),
            served: None,
            output,
            note: "",
            menu: None,
            split: 0.42,
            status: Status::default(),
            _events: events,
        };
        this.fill(request, window, cx);
        this
    }

    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn url<'a>(&self, cx: &'a App) -> &'a str {
        self.url.read(cx).text()
    }

    pub fn say(&mut self, text: String, cx: &mut Context<Self>) {
        self.status.say(text);
        cx.notify();
    }

    /// The request as it is on the screen.
    pub fn request(&self, cx: &App) -> Request {
        let text = |field: &Entity<TextField>| field.read(cx).text().to_string();
        let auth = &self.auth;
        Request {
            method: self.method.clone(),
            url: text(&self.url),
            params: self.pairs(Table::Params, cx),
            headers: self.pairs(Table::Headers, cx),
            auth: Auth {
                kind: auth.kind,
                token: text(&auth.token),
                user: text(&auth.user),
                password: text(&auth.password),
                name: text(&auth.name),
                value: text(&auth.value),
                in_url: auth.in_url,
            },
            body: self.body,
            form: self.pairs(Table::Form, cx),
            encoded: self.pairs(Table::Encoded, cx),
            raw: self.raw,
            text: text(&self.text),
            insecure: self.insecure,
            stay: self.stay,
        }
    }

    fn pairs(&self, table: Table, cx: &App) -> Vec<Pair> {
        let lines = self.tables[table as usize].iter().map(|line| Pair {
            name: line.name.read(cx).text().into(),
            value: line.value.read(cx).text().into(),
            off: line.off,
            file: line.file,
        });
        lines.filter(|pair| !pair.name.is_empty() || !pair.value.is_empty()).collect()
    }

    fn fill(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let Request { method, url, params, headers, auth, body, form, encoded, raw, text, insecure, stay } =
            request;
        (self.method, self.body, self.raw) = (method, body, raw);
        (self.insecure, self.stay) = (insecure, stay);
        (self.auth.kind, self.auth.in_url) = (auth.kind, auth.in_url);
        for (field, text) in [
            (&self.url, url),
            (&self.text, text),
            (&self.auth.token, auth.token),
            (&self.auth.user, auth.user),
            (&self.auth.password, auth.password),
            (&self.auth.name, auth.name),
            (&self.auth.value, auth.value),
        ] {
            field.update(cx, |field, cx| field.set_text(text, cx));
        }
        self.set_table(Table::Params, params, window, cx);
        self.set_table(Table::Headers, headers, window, cx);
        self.set_table(Table::Form, form, window, cx);
        self.set_table(Table::Encoded, encoded, window, cx);
        self.check(cx);
    }

    /// Colors the raw body for its type, and looks for mistakes in it.
    fn check(&mut self, cx: &mut Context<Self>) {
        let raw = self.raw;
        self.problem = self.text.update(cx, |field, cx| {
            field.set_syntax(raw.syntax(), cx);
            let problem = match raw {
                _ if field.text().trim().is_empty() => None,
                Raw::Json => syntax::check_json(field.text()),
                Raw::Xml => syntax::check_xml(field.text()),
                _ => None,
            };
            field.set_problem(problem.as_ref().map(|problem| problem.at), cx);
            problem
        });
        cx.notify();
    }

    /// Puts line breaks into the raw body.
    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.text.read(cx).text();
        let pretty = if self.raw == Raw::Json { http::pretty(text) } else { syntax::pretty_xml(text) };
        match pretty {
            Some(pretty) => self.text.update(cx, |field, cx| field.replace(&pretty, window, cx)),
            // What is not valid has its own message.
            None => self.status.say("Not formatted, because this XML has text next to tags, where spaces matter"),
        }
        cx.notify();
    }

    fn set_table(&mut self, table: Table, pairs: Vec<Pair>, window: &mut Window, cx: &mut Context<Self>) {
        self.tables[table as usize].clear();
        for pair in pairs.into_iter().chain([Pair::default()]) {
            self.add_line(table, pair, window, cx);
        }
    }

    fn add_line(&mut self, table: Table, pair: Pair, window: &mut Window, cx: &mut Context<Self>) {
        let field = |hint: &'static str, text: String, cx: &mut Context<Self>| {
            let field = cx.new(|cx| {
                let mut field = TextField::line(hint, cx);
                field.set_text(text, cx);
                field
            });
            let events = cx.subscribe_in(&field, window, move |this, _, event, window, cx| match event {
                TextEvent::Changed => this.table_changed(table, window, cx),
                TextEvent::Submit => this.send(window, cx),
                _ => {}
            });
            (field, events)
        };
        let (name, name_events) = field("Name", pair.name, cx);
        let (value, value_events) = field("Value", pair.value, cx);
        let (off, file) = (pair.off, pair.file);
        let line = Line { name, value, off, file, _events: [name_events, value_events] };
        self.tables[table as usize].push(line);
    }

    /// Keeps an empty line at the end, and the parameters in the URL.
    fn table_changed(&mut self, table: Table, window: &mut Window, cx: &mut Context<Self>) {
        let empty = |field: &Entity<TextField>| field.read(cx).text().is_empty();
        let last = self.tables[table as usize].last();
        if !last.is_some_and(|line| empty(&line.name) && empty(&line.value)) {
            self.add_line(table, Pair::default(), window, cx);
        }
        if table == Table::Params {
            let url = http::join_query(self.url(cx), &self.pairs(table, cx));
            self.url.update(cx, |field, cx| field.set_text(url, cx));
        }
        cx.notify();
    }

    fn url_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let old = self.pairs(Table::Params, cx);
        let mut new = http::split_query(self.url(cx)).into_iter();
        // Parameters that are switched off are not in the URL, and keep their place.
        let mut params: Vec<_> =
            old.iter().filter_map(|pair| if pair.off { Some(pair.clone()) } else { new.next() }).collect();
        params.extend(new);
        if params != old {
            self.set_table(Table::Params, params, window, cx);
        }
        cx.notify();
    }

    /// Fills the request from a curl command in the clipboard. False if there is none.
    fn paste_curl(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let text = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        let start = text.trim_start().trim_start_matches("$ ");
        if !["curl ", "curl.exe ", "curl\t"].iter().any(|name| start.starts_with(name)) {
            return false;
        }
        let new = match Request::from_curl(&text) {
            Ok(new) => new,
            Err(err) => {
                self.status.fail(&err.context("Could not read the cURL command"));
                cx.notify();
                return true;
            }
        };
        let fill = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            this.part = match () {
                _ if new.body != Body::None => Part::Body,
                _ if !new.params.is_empty() || new.headers.is_empty() => Part::Params,
                _ => Part::Headers,
            };
            this.fill(new, window, cx);
            this.status.say("Filled from the cURL command");
        };
        let old = self.request(cx);
        let (method, url, params) = (old.method.clone(), old.url.clone(), old.params.clone());
        if old == (Request { method, url, params, ..Default::default() }) {
            fill(self, window, cx);
        } else {
            let detail = "Its headers, body and settings are lost.";
            confirm("Replace this request with the cURL command?", detail, "Replace", window, cx, fill);
        }
        true
    }

    fn copy_curl(&mut self, cx: &mut Context<Self>) {
        match self.request(cx).to_curl() {
            Ok(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.status.say(match self.auth.kind {
                    AuthKind::None => "Copied as cURL",
                    _ => "Copied as cURL, with the password or token in plain text",
                });
            }
            Err(err) => self.status.fail(&err),
        }
        cx.notify();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status.busy() {
            return;
        }
        let request = self.request(cx);
        // An old response next to a new error would mislead.
        self.answer = None;
        let job = async move {
            let response = request.send().await?;
            net::blocking(move || Ok(Answer::new(response))).await
        };
        self.work("Sending…", job, window, cx, |this, answer, _, cx| {
            let Response { url, moved, cut, .. } = &answer.response;
            if *cut {
                this.status.say("The response is too long. Only its first 50 MB were kept");
            } else if *moved {
                this.status.say(format!("Redirected to {url}"));
            }
            this.answer = Some(answer);
            let shows = this.answer.as_ref().map(Answer::shows).unwrap_or_default();
            let Some((_, first)) = shows.first() else { return };
            let wanted = this.wanted.filter(|(_, sort)| sort == first).map(|(wanted, _)| wanted);
            // A picture without text has no source.
            let wanted = wanted.filter(|wanted| shows.iter().any(|(_, show)| show == wanted));
            this.show(wanted.unwrap_or(*first), cx);
        });
    }

    fn show(&mut self, show: Show, cx: &mut Context<Self>) {
        self.show = show;
        let Some(answer) = &self.answer else { return };
        if show == Show::Preview {
            let cut = answer.page.as_ref().is_some_and(|page| {
                self.scroll.reset(page.len());
                page.cut
            });
            self.note = if cut { "Only a part of the page is shown" } else { "" };
            return cx.notify();
        }
        let syntax = answer.syntax.filter(|_| show != Show::Headers);
        let headers;
        let text = match show {
            Show::Headers => {
                let lines = answer.response.headers.iter();
                let lines: Vec<_> = lines.map(|(name, value)| format!("{name}: {value}")).collect();
                headers = lines.join("\n");
                Some(&headers)
            }
            Show::Pretty => answer.pretty.as_ref(),
            _ => answer.text.as_ref(),
        };
        let (text, note) = match text {
            Some(text) => shorten(text),
            None => (String::new(), "This is not text. Save it to a file to open it"),
        };
        self.note = if answer.response.body.is_empty() && show != Show::Headers {
            "The body is empty"
        } else {
            note
        };
        self.output.update(cx, |field, cx| {
            field.set_syntax(syntax, cx);
            field.set_text(text, cx);
            field.scroll_to_start();
        });
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(answer) = &self.answer else { return };
        let text = match self.show {
            Show::Headers => Some(self.output.read(cx).text().to_string()),
            Show::Pretty => answer.pretty.clone(),
            _ => answer.text.clone(),
        };
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.status.say("Copied");
            cx.notify();
        }
    }

    fn open_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Answer { response, .. }) = &self.answer else { return };
        let job = http::serve(response.clone());
        self.work("Opening…", job, window, cx, |this, (url, served), _, cx| {
            this.served = Some(served);
            cx.open_url(&url);
            this.status.say("Opened in the browser. It can load the page until this tab is closed");
        });
    }

    /// Writes the body to a file, byte for byte.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Answer { response, .. }) = &self.answer else { return };
        let ty = response.headers.iter().find(|(name, _)| name == "content-type");
        let kind = ty.and_then(|(_, ty)| ty.split(['/', ';', '+']).nth(1)).unwrap_or_default();
        let end = match kind.trim() {
            "plain" => "txt",
            "javascript" => "js",
            kind if !kind.is_empty() && kind.chars().all(|c| c.is_ascii_alphanumeric()) => kind,
            _ => "bin",
        };
        let (name, body) = (format!("response.{end}"), response.body.clone());
        let home = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        let picked = cx.prompt_for_new_path(&home, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let picked = picked.await;
            this.update_in(cx, |this, window, cx| match picked {
                Ok(Ok(Some(path))) => {
                    let done = format!("Saved to {}", path.display());
                    let job = net::blocking(move || Ok(std::fs::write(path, body)?));
                    this.work("Saving…", job, window, cx, |this, (), _, _| this.status.say(done));
                }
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

    fn pick_file(&mut self, value: Entity<TextField>, cx: &mut Context<Self>) {
        let options =
            PathPromptOptions { files: true, directories: false, multiple: false, prompt: None };
        let picked = cx.prompt_for_paths(options);
        cx.spawn(async move |this, cx| {
            let picked = picked.await;
            this.update(cx, |this, cx| {
                match picked {
                    Ok(Ok(Some(paths))) => {
                        let path = paths.first().map(PathBuf::as_path).unwrap_or("".as_ref());
                        let path = path.to_string_lossy().into_owned();
                        value.update(cx, |field, cx| field.set_text(path, cx));
                    }
                    Ok(Err(err)) => this.status.fail(&err),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pick_method(&mut self, at: gpui::Point<gpui::Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let menu = Menu::open(at, |this: &mut Self| &mut this.menu, window, cx);
        self.menu = Some(METHODS.into_iter().fold(menu, |menu, method| {
            menu.item(method, move |this, _, cx| {
                this.method = method.into();
                cx.notify();
            })
        }));
    }

    fn switch(
        &self,
        id: &'static str,
        name: &str,
        on: bool,
        cx: &mut Context<Self>,
        flip: fn(&mut Self),
    ) -> impl IntoElement + use<> {
        check(id, name.to_string(), on).on_click(cx.listener(move |this, _, _, cx| {
            flip(this);
            cx.notify();
        }))
    }

    fn render_table(&self, table: Table, cx: &mut Context<Self>) -> Div {
        let lines = &self.tables[table as usize];
        let last = lines.len().saturating_sub(1);
        let lines = lines.iter().enumerate().map(|(ix, line)| {
            let flip = cx.listener(move |this: &mut Self, _, window, cx| {
                let line = &mut this.tables[table as usize][ix];
                line.off = !line.off;
                this.table_changed(table, window, cx);
            });
            let remove = cx.listener(move |this: &mut Self, _, window, cx| {
                this.tables[table as usize].remove(ix);
                this.table_changed(table, window, cx);
            });
            let used = check(("used", ix), "", !line.off)
                .gap_0()
                .aria_label("Send this line")
                .tooltip(ui::tip("Send this line"));
            let file = (table == Table::Form).then(|| {
                choice(("file", ix), "File", line.file).tooltip(ui::tip("The value is a file")).on_click(
                    cx.listener(move |this, _, _, cx| {
                        let line = &mut this.tables[table as usize][ix];
                        line.file = !line.file;
                        cx.notify();
                    }),
                )
            });
            let browse = line.file.then(|| {
                let (value, icon) = (line.value.clone(), include_bytes!("../../assets/icons/folder-open.svg"));
                icon_button(("browse", ix), "Pick a file", icon)
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_file(value.clone(), cx)))
            });
            let icon = include_bytes!("../../assets/icons/trash-2.svg");
            row()
                .child(when_able(used, ix < last, flip))
                .child(div().w(relative(0.32)).child(line.name.clone()))
                .child(div().flex_1().min_w_0().child(line.value.clone()))
                .children(browse)
                .children(file)
                .child(when_able(icon_button(("remove", ix), "Remove", icon), ix < last, remove))
        });
        col().gap_1().children(lines)
    }

    fn render_auth(&self, cx: &mut Context<Self>) -> Div {
        let kinds = [
            ("None", AuthKind::None),
            ("Bearer token", AuthKind::Bearer),
            ("Basic", AuthKind::Basic),
            ("API key", AuthKind::Key),
        ];
        let kinds = kinds.map(|(name, kind)| {
            choice(name, name, self.auth.kind == kind).on_click(cx.listener(move |this, _, _, cx| {
                this.auth.kind = kind;
                cx.notify();
            }))
        });
        let auth = &self.auth;
        let fields: &[_] = match auth.kind {
            AuthKind::None => &[],
            AuthKind::Bearer => &[("Token", &auth.token)],
            AuthKind::Basic => &[("User", &auth.user), ("Password", &auth.password)],
            AuthKind::Key => &[("Name", &auth.name), ("Value", &auth.value)],
        };
        let fields = fields.iter().map(|(name, field)| {
            row().child(label(*name).w(px(80.))).child(div().flex_1().max_w(px(560.)).child((*field).clone()))
        });
        let place = (auth.kind == AuthKind::Key).then(|| {
            self.switch("in-url", "Send it in the URL, not as a header", auth.in_url, cx, |this| {
                this.auth.in_url = !this.auth.in_url
            })
        });
        let own = self.pairs(Table::Headers, cx).iter().any(|pair| {
            !pair.off && pair.name.trim().eq_ignore_ascii_case("authorization")
        });
        let note = (own && matches!(auth.kind, AuthKind::Bearer | AuthKind::Basic))
            .then(|| label("Not used, because Headers already has an Authorization").text_color(theme::warn()));
        col()
            .gap_2()
            .child(row().children(kinds))
            .children(fields)
            .children(place.map(|place| row().child(place)))
            .children(note)
    }

    fn render_body(&self, cx: &mut Context<Self>) -> Div {
        let kinds = [
            ("None", Body::None),
            ("form-data", Body::Form),
            ("x-www-form-urlencoded", Body::Encoded),
            ("raw", Body::Raw),
        ];
        let kinds = kinds.map(|(name, body)| {
            choice(name, name, self.body == body).on_click(cx.listener(move |this, _, _, cx| {
                this.body = body;
                cx.notify();
            }))
        });
        let types = (self.body == Body::Raw).then(|| {
            Raw::ALL.map(|raw| {
                choice(raw.label(), raw.label(), self.raw == raw).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.raw = raw;
                        this.check(cx);
                    },
                ))
            })
        });
        let kinds = row().flex_none().flex_wrap().children(kinds).when_some(types, |el, types| {
            let format = cx.listener(|this: &mut Self, _, window, cx| this.format(window, cx));
            let able = self.problem.is_none() && !self.text.read(cx).text().trim().is_empty();
            el.child(div().w(px(1.)).h(px(16.)).bg(theme::border()))
                .children(types)
                .child(div().flex_1())
                .when(matches!(self.raw, Raw::Json | Raw::Xml), |el| {
                    el.child(when_able(button("format", "Format"), able, format))
                })
        });
        let problem = self.problem.as_ref().filter(|_| self.body == Body::Raw).map(|problem| {
            label(problem.text.clone()).text_color(theme::danger()).truncate()
        });
        let body = col().gap_2().child(kinds);
        match self.body {
            Body::None => body,
            Body::Form => body.child(self.render_table(Table::Form, cx)),
            Body::Encoded => body.child(self.render_table(Table::Encoded, cx)),
            Body::Raw => body.size_full().child(div().flex_1().min_h(px(60.)).child(self.text.clone()))
                .children(problem),
        }
    }

    fn render_request(&self, cx: &mut Context<Self>) -> Div {
        let named = |name: &str, table| match self.pairs(table, cx).iter().filter(|pair| !pair.off).count() {
            0 => name.to_string(),
            n => format!("{name} ({n})"),
        };
        let parts = [
            (named("Params", Table::Params), Part::Params),
            ("Auth".into(), Part::Auth),
            (named("Headers", Table::Headers), Part::Headers),
            ("Body".into(), Part::Body),
            ("Settings".into(), Part::Settings),
        ];
        let parts = parts.map(|(name, part)| {
            let filled = match part {
                Part::Auth => self.auth.kind != AuthKind::None,
                Part::Body => self.body != Body::None,
                _ => false,
            };
            choice(("part", part as usize), name, self.part == part)
                .flex()
                .items_center()
                .gap_1()
                .children(filled.then(ui::dot))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.part = part;
                    cx.notify();
                }))
        });
        let content = match self.part {
            Part::Params => self.render_table(Table::Params, cx),
            Part::Headers => self.render_table(Table::Headers, cx),
            Part::Auth => self.render_auth(cx),
            Part::Body => self.render_body(cx),
            Part::Settings => col()
                .items_start()
                .gap_1()
                .child(self.switch("follow", "Follow redirects", !self.stay, cx, |this| {
                    this.stay = !this.stay
                }))
                .child(self.switch(
                    "insecure",
                    "Skip the TLS check, for servers with a certificate of their own",
                    self.insecure,
                    cx,
                    |this| this.insecure = !this.insecure,
                )),
        };
        // The id keeps the scroll positions apart.
        let content = div()
            .id(("request", self.part as usize))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .child(content);
        col().size_full().child(toolbar().gap_1().children(parts)).child(content)
    }

    fn render_response(&self, cx: &mut Context<Self>) -> Div {
        let Some(answer) = &self.answer else {
            let hint = if self.status.busy() { "Waiting for the response…" } else { "The response shows here" };
            return col().size_full().items_center().justify_center().child(label(hint));
        };
        let response = &answer.response;
        let color = match response.code {
            200..300 => theme::ok(),
            400.. => theme::danger(),
            _ => theme::warn(),
        };
        let time = match response.time.as_millis() {
            ms @ 0..10_000 => format!("{ms} ms"),
            ms => format!("{:.1} s", ms as f64 / 1000.),
        };
        let shows = answer.shows();
        // Without a choice nothing was picked.
        let (picks, first) = (shows.len() > 2, shows[0].1);
        let shows = shows.into_iter().map(|(name, show)| {
            choice(("show", show as usize), name, self.show == show).on_click(cx.listener(
                move |this, _, _, cx| {
                    if picks && show != Show::Headers {
                        this.wanted = Some((show, first));
                    }
                    this.show(show, cx)
                },
            ))
        });
        let browser = answer.page.is_some().then(|| {
            button("browser", "Open in browser")
                .tooltip(ui::tip("Shows the real page. Its scripts run in the browser"))
                .on_click(cx.listener(|this, _, window, cx| this.open_page(window, cx)))
        });
        let text = answer.text.is_some() || self.show == Show::Headers;
        let bar = toolbar()
            .gap_1()
            .child(div().px_1().text_sm().text_color(color).child(response.status.clone()))
            .child(label(format!("{time} · {}", size(response.body.len() as _))).pr_2())
            .children(shows)
            .child(label(self.note).flex_1().min_w_0().truncate())
            .children(browser)
            .child(when_able(button("copy", "Copy"), text, cx.listener(|this, _, _, cx| this.copy(cx))))
            .child(
                button("save", "Save to file")
                    .tooltip(ui::tip("Save the body to a file"))
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            );
        let body: AnyElement = match (self.show, &answer.page, &answer.image) {
            (Show::Preview, Some(page), _) => html::render(page, &self.scroll),
            (Show::Preview, None, Some(image)) => {
                let broken = || label("This picture cannot be shown").into_any_element();
                let image = img(image.clone())
                    .id("picture")
                    .max_w_full()
                    .max_h_full()
                    .object_fit(ObjectFit::ScaleDown)
                    .with_fallback(broken);
                row().size_full().p_3().justify_center().child(image).into_any_element()
            }
            _ => self.output.clone().into_any_element(),
        };
        col().size_full().child(bar).child(div().flex_1().min_h_0().child(body))
    }
}

impl Render for HttpView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let method = button("method", self.method.clone())
            .flex()
            .items_center()
            .gap_1()
            .child(ui::arrow(true))
            .aria_label("Method")
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                this.pick_method(event.position(), window, cx)
            }));
        let url = div()
            .flex_1()
            .min_w(px(160.))
            // Before the field sees it, which would turn line breaks into spaces.
            .capture_action(cx.listener(|this, _: &Paste, window, cx| {
                if this.paste_curl(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(self.url.clone());
        let send = match self.status.busy() {
            false => primary("send", "Send")
                .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
            true => danger("cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                this.status.stop();
                this.status.say("Stopped. The server may still have handled the request");
                cx.notify();
            })),
        };
        let save = button("keep", "Save")
            .tooltip(ui::tip("Save the request to the sidebar (Ctrl/Cmd+S)"))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(SaveRequest)));
        let curl = button("curl", "Copy as cURL")
            .on_click(cx.listener(|this, _, _, cx| this.copy_curl(cx)));
        let tools = toolbar().child(method).child(url).child(send).child(save).child(curl);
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
            .child(div().h(relative(self.split)).flex_none().child(self.render_request(cx)))
            .child(
                div()
                    .id("splitter")
                    .flex_none()
                    .h(px(5.))
                    .bg(theme::raised())
                    .cursor_row_resize()
                    .on_drag(Splitter, |_, _, _, cx| cx.new(|_| Empty)),
            )
            .child(div().flex_1().min_h_0().child(self.render_response(cx)));
        col()
            .key_context("Http")
            .on_action(cx.listener(|_, _: &Save, _, cx| cx.emit(SaveRequest)))
            .size_full()
            .child(tools)
            .child(split)
            .child(self.status.bar())
            .children(self.menu.as_ref().map(|menu| menu.render(cx)))
    }
}
