//! An HTTP request as the user builds it: sending it, and reading and writing it as a curl command.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, multipart, redirect};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::{Url, form_urlencoded};

use crate::net;
use crate::syntax::Syntax;

/// The most that is kept of a response.
const KEEP: usize = 50_000_000;

pub const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// A line in one of the tables, such as a header.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pair {
    pub name: String,
    pub value: String,
    /// Kept, but not sent.
    pub off: bool,
    /// The value is the path of a file. Only in form-data.
    pub file: bool,
}

impl Pair {
    fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self { name: name.into(), value: value.into(), ..Default::default() }
    }

    fn sent(&self) -> bool {
        !self.off && !self.name.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum AuthKind {
    #[default]
    None,
    Bearer,
    Basic,
    Key,
}

/// What was typed for the other kinds is kept too.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Auth {
    pub kind: AuthKind,
    pub token: String,
    pub user: String,
    pub password: String,
    pub name: String,
    pub value: String,
    /// The key goes into the URL, not into a header.
    pub in_url: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Body {
    #[default]
    None,
    Form,
    Encoded,
    Raw,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Raw {
    #[default]
    Json,
    Text,
    Xml,
    Html,
    JavaScript,
}

impl Raw {
    pub const ALL: [Self; 5] = [Self::Json, Self::Text, Self::Xml, Self::Html, Self::JavaScript];

    pub fn syntax(self) -> Option<Syntax> {
        match self {
            Self::Json => Some(Syntax::Json),
            Self::Text => None,
            Self::Xml | Self::Html => Some(Syntax::Markup),
            Self::JavaScript => Some(Syntax::Script),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Text => "Text",
            Self::Xml => "XML",
            Self::Html => "HTML",
            Self::JavaScript => "JavaScript",
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Text => "text/plain",
            Self::Xml => "application/xml",
            Self::Html => "text/html",
            Self::JavaScript => "application/javascript",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Request {
    pub method: String,
    /// With the parameters that are sent.
    pub url: String,
    /// The same parameters as a table, and those that are switched off.
    pub params: Vec<Pair>,
    pub headers: Vec<Pair>,
    pub auth: Auth,
    pub body: Body,
    pub form: Vec<Pair>,
    pub encoded: Vec<Pair>,
    pub raw: Raw,
    pub text: String,
    /// Accept any TLS certificate.
    pub insecure: bool,
    /// Show a redirect instead of following it.
    pub stay: bool,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            method: "GET".into(),
            url: String::new(),
            params: vec![],
            headers: vec![],
            auth: Auth::default(),
            body: Body::None,
            form: vec![],
            encoded: vec![],
            raw: Raw::Json,
            text: String::new(),
            insecure: false,
            stay: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Response {
    /// Code and reason.
    pub status: String,
    pub code: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The body was longer than what is kept.
    pub cut: bool,
    pub time: Duration,
    /// Where it came from.
    pub url: Url,
    /// That is not where the request went first.
    pub moved: bool,
}

impl Request {
    fn address(&self) -> Result<Url> {
        let text = self.url.trim();
        if text.is_empty() {
            bail!("Enter a URL");
        }
        // "localhost:3000" would be read as a scheme named localhost.
        let text = if text.contains("://") { text.into() } else { format!("http://{text}") };
        let mut url = Url::parse(&text).with_context(|| format!("\"{text}\" is not a valid URL"))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("Only http and https are supported");
        }
        let auth = &self.auth;
        if auth.kind == AuthKind::Key && auth.in_url && !auth.name.is_empty() {
            url.query_pairs_mut().append_pair(&auth.name, &auth.value);
        }
        Ok(url)
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers.iter().any(|pair| pair.sent() && pair.name.trim().eq_ignore_ascii_case(name))
    }

    /// Headers from the table, then those that follow from the other tabs. The table wins.
    fn all_headers(&self) -> Vec<(String, String)> {
        let skipped = |name: &str| {
            // The length is always counted, and only the form itself knows its boundary.
            name.eq_ignore_ascii_case("content-length")
                || self.body == Body::Form && name.eq_ignore_ascii_case("content-type")
        };
        let table = self.headers.iter().filter(|pair| pair.sent() && !skipped(pair.name.trim()));
        let mut all: Vec<_> =
            table.map(|pair| (pair.name.trim().to_string(), pair.value.trim().to_string())).collect();
        let auth = &self.auth;
        match auth.kind {
            AuthKind::Bearer if !self.has_header("authorization") => {
                all.push(("Authorization".into(), format!("Bearer {}", auth.token.trim())));
            }
            AuthKind::Key if !auth.in_url && !auth.name.is_empty() && !self.has_header(&auth.name) => {
                all.push((auth.name.trim().into(), auth.value.trim().into()));
            }
            _ => {}
        }
        if self.body == Body::Raw && !self.has_header("content-type") {
            all.push(("Content-Type".into(), self.raw.content_type().into()));
        }
        all
    }

    fn basic(&self) -> Option<(&str, &str)> {
        let used = self.auth.kind == AuthKind::Basic && !self.has_header("authorization");
        used.then_some((&*self.auth.user, &*self.auth.password))
    }

    pub async fn send(self) -> Result<Response> {
        let mut url = self.address()?;
        // Never sent, and it would make the answer look redirected.
        url.set_fragment(None);
        let method = Method::from_bytes(self.method.as_bytes()).context("The method is not valid")?;
        let mut headers = HeaderMap::new();
        for (name, value) in self.all_headers() {
            let place = || format!("The header \"{name}\" is not valid");
            let key = HeaderName::from_bytes(name.as_bytes()).with_context(place)?;
            headers.append(key, HeaderValue::from_bytes(value.as_bytes()).with_context(place)?);
        }
        let follow = if self.stay { redirect::Policy::none() } else { redirect::Policy::limited(10) };
        let client = Client::builder()
            .connect_timeout(net::CONNECT_TIMEOUT)
            .user_agent(concat!("dataview/", env!("CARGO_PKG_VERSION")))
            .redirect(follow)
            // It would hand the parameters of the first URL to the next server.
            .referer(false)
            .tls_danger_accept_invalid_certs(self.insecure)
            .build()?;
        let mut request = client.request(method, url.clone()).headers(headers);
        if let Some((user, password)) = self.basic() {
            request = request.basic_auth(user, Some(password));
        }
        request = match self.body {
            Body::None => request,
            Body::Raw => request.body(self.text.clone()),
            Body::Encoded => {
                if !self.has_header("content-type") {
                    request = request.header("Content-Type", "application/x-www-form-urlencoded");
                }
                let pairs = self.encoded.iter().filter(|pair| pair.sent());
                let pairs = pairs.map(|pair| (&pair.name, &pair.value));
                request.body(form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish())
            }
            Body::Form => {
                let mut form = multipart::Form::new();
                for pair in self.form.iter().filter(|pair| pair.sent()) {
                    let part = match pair.file {
                        false => multipart::Part::text(pair.value.clone()),
                        true => multipart::Part::file(&pair.value)
                            .await
                            .with_context(|| format!("Could not read \"{}\"", pair.value))?,
                    };
                    form = form.part(pair.name.clone(), part);
                }
                request.multipart(form)
            }
        };
        let started = Instant::now();
        let response = request.send().await?;
        let status = response.status();
        let headers = response.headers().iter();
        let headers = headers
            .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into()))
            .collect();
        let (from, moved) = (response.url().clone(), *response.url() != url);
        let (mut body, mut cut) = (vec![], false);
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            body.extend_from_slice(&chunk.context("The response was cut off")?);
            if body.len() > KEEP {
                body.truncate(KEEP);
                cut = true;
                break;
            }
        }
        let status_text = format!("{} {}", status.as_u16(), status.canonical_reason().unwrap_or(""));
        Ok(Response {
            status: status_text.trim().into(),
            code: status.as_u16(),
            headers,
            body,
            cut,
            time: started.elapsed(),
            url: from,
            moved,
        })
    }

    /// The request as a command for a Unix shell.
    pub fn to_curl(&self) -> Result<String> {
        let url = self.address()?;
        let mut parts = vec![];
        let usual = if self.body == Body::None { "GET" } else { "POST" };
        if self.method == "HEAD" && self.body == Body::None {
            // With --request curl would wait for a body.
            parts.push("--head".into());
        } else if self.method != usual {
            parts.push(format!("--request {}", quote(&self.method)));
        }
        parts.push(quote(url.as_str()));
        if url.as_str().contains(['[', ']', '{', '}']) {
            parts.push("--globoff".into());
        }
        if !self.stay {
            parts.push("--location".into());
        }
        if self.insecure {
            parts.push("--insecure".into());
        }
        for (name, value) in self.all_headers() {
            let header = if value.is_empty() { format!("{name};") } else { format!("{name}: {value}") };
            parts.push(format!("--header {}", quote(&header)));
        }
        if let Some((user, password)) = self.basic() {
            parts.push(format!("--user {}", quote(&format!("{user}:{password}"))));
        }
        match self.body {
            Body::None => {}
            Body::Raw => parts.push(format!("--data-raw {}", quote(&self.text))),
            Body::Encoded => {
                let sent = self.encoded.iter().filter(|pair| pair.sent());
                let mut sent = sent
                    .map(|pair| {
                        // curl encodes the value, but not the name.
                        let name: String = form_urlencoded::byte_serialize(pair.name.as_bytes()).collect();
                        format!("--data-urlencode {}", quote(&format!("{name}={}", pair.value)))
                    })
                    .peekable();
                if sent.peek().is_none() {
                    parts.push("--data ''".into());
                }
                parts.extend(sent);
            }
            Body::Form => parts.extend(self.form.iter().filter(|pair| pair.sent()).map(|pair| {
                if pair.file {
                    let path = pair.value.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("--form {}", quote(&format!("{}=@\"{path}\"", pair.name)))
                } else {
                    format!("--form-string {}", quote(&format!("{}={}", pair.name, pair.value)))
                }
            })),
        }
        Ok(format!("curl {}", parts.join(" \\\n  ")))
    }

    /// Reads a curl command as written for a Unix shell. Fails on what cannot be kept.
    pub fn from_curl(text: &str) -> Result<Self> {
        let mut words = words(text)?.into_iter();
        if !words.next().is_some_and(|word| word == "curl" || word == "curl.exe") {
            bail!("This is not a curl command");
        }
        let mut request = Self { stay: true, ..Default::default() };
        let (mut method, mut data) = (None, Vec::<String>::new());
        let (mut in_url, mut head, mut json) = (false, false, false);
        while let Some(word) = words.next() {
            // An option, and the value if it is written in the same word.
            let mut options: Vec<(String, Option<String>)> = vec![];
            if word.starts_with("--") {
                options.push((word, None));
            } else if word.starts_with('-') && word.len() > 1 {
                for (ix, letter) in word.char_indices().skip(1) {
                    let rest = &word[ix + letter.len_utf8()..];
                    let name = long(letter).unwrap_or_else(|| format!("-{letter}"));
                    if takes_value(&name) {
                        options.push((name, (!rest.is_empty()).then(|| rest.to_string())));
                        break;
                    }
                    options.push((name, None));
                }
            } else {
                options.push(("--url".into(), Some(word)));
            }
            for (name, value) in options {
                let value = match value {
                    None if takes_value(&name) => {
                        words.next().with_context(|| format!("The value of {name} is missing"))?
                    }
                    value => value.unwrap_or_default(),
                };
                let no_file = |what: &str| match what.starts_with('@') {
                    true => bail!("{name} reads from a file, which is not supported here"),
                    false => anyhow::Ok(()),
                };
                match &*name {
                    "--url" if request.url.is_empty() => request.url = value,
                    "--url" => bail!("The command has more than one URL"),
                    "--request" => method = Some(value),
                    "--header" => {
                        no_file(&value)?;
                        match value.split_once(':') {
                            // "Name:" only takes away a header that curl adds itself.
                            Some((_, value)) if value.trim().is_empty() => {}
                            Some((name, value)) => {
                                request.headers.push(Pair::new(name.trim(), value.trim()));
                            }
                            None => request.headers.push(Pair::new(value.trim_end_matches(';'), "")),
                        }
                    }
                    "--user-agent" => request.headers.push(Pair::new("User-Agent", value)),
                    "--referer" => request.headers.push(Pair::new("Referer", value)),
                    "--cookie" if !value.contains('=') => {
                        bail!("--cookie reads from a file, which is not supported here")
                    }
                    "--cookie" => request.headers.push(Pair::new("Cookie", value)),
                    "--user" => {
                        let (user, password) = value.split_once(':').unwrap_or((&value, ""));
                        let (user, password) = (user.to_string(), password.to_string());
                        request.auth = Auth { kind: AuthKind::Basic, user, password, ..Default::default() };
                    }
                    "--data" | "--data-ascii" | "--data-binary" => {
                        no_file(&value)?;
                        data.push(value);
                    }
                    "--data-raw" => data.push(value),
                    "--json" => {
                        no_file(&value)?;
                        json = true;
                        data.push(value);
                    }
                    "--data-urlencode" => {
                        let (field, content) = value.split_once('=').unwrap_or(("", &value));
                        if field.contains('@') || !value.contains('=') && value.contains('@') {
                            bail!("{name} reads from a file, which is not supported here");
                        }
                        let content: String = form_urlencoded::byte_serialize(content.as_bytes()).collect();
                        let sign = if field.is_empty() { "" } else { "=" };
                        data.push(format!("{field}{sign}{content}"));
                    }
                    "--form" | "--form-string" => {
                        let (field, content) = value.split_once('=').context("A form field has no value")?;
                        let mut pair = Pair::new(field, content);
                        if name == "--form" {
                            form_value(&mut pair)?;
                        }
                        request.form.push(pair);
                    }
                    "--get" => in_url = true,
                    "--head" => head = true,
                    "--location" | "--location-trusted" => request.stay = false,
                    "--insecure" => request.insecure = true,
                    // Only about what curl prints, how long it waits, or how it talks to the server.
                    _ if IGNORED.contains(&&*name) => {}
                    _ => bail!("The curl option {name} is not supported"),
                }
            }
        }
        if json {
            for name in ["Content-Type", "Accept"] {
                if !request.has_header(name) {
                    request.headers.push(Pair::new(name, "application/json"));
                }
            }
        }
        let data = (!data.is_empty()).then(|| data.join(if json { "" } else { "&" }));
        if data.is_some() && !request.form.is_empty() {
            bail!("The command has both data and a form");
        }
        match data {
            Some(data) if in_url => {
                let sign = if request.url.contains('?') { "&" } else { "?" };
                request.url += &format!("{sign}{data}");
            }
            Some(data) => request.take_data(data),
            None if !request.form.is_empty() => request.body = Body::Form,
            None => {}
        }
        let usual = match request.body {
            _ if head => "HEAD",
            Body::None => "GET",
            _ => "POST",
        };
        request.method = method.unwrap_or_else(|| usual.into()).to_uppercase();
        request.params = split_query(&request.url);
        Ok(request)
    }

    /// Finds the body tab that `--data` fits in.
    fn take_data(&mut self, data: String) {
        let typed = |pair: &Pair| pair.name.eq_ignore_ascii_case("content-type");
        let ty = self.headers.iter().find(|pair| typed(pair)).map(|pair| pair.value.to_lowercase());
        let encoded = "application/x-www-form-urlencoded";
        if ty.as_deref().is_none_or(|ty| ty == encoded) {
            // JSON is often sent like this by mistake. Then the type stays, to send the same thing.
            let plain = |c: char| c.is_alphanumeric() || "_-.[]%+*~$".contains(c);
            let field = |part: &str| {
                part.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.chars().all(plain))
            };
            if data.is_empty() || data.split('&').all(field) {
                self.headers.retain(|pair| !typed(pair));
                self.body = Body::Encoded;
                let pairs = form_urlencoded::parse(data.as_bytes());
                self.encoded = pairs.map(|(name, value)| Pair::new(name, value)).collect();
                return;
            }
            if ty.is_none() {
                self.headers.push(Pair::new("Content-Type", encoded));
            }
        }
        self.body = Body::Raw;
        self.text = data;
        let known = Raw::ALL.into_iter().find(|raw| Some(raw.content_type()) == ty.as_deref());
        self.raw = known.unwrap_or(Raw::Text);
        if known.is_some() {
            self.headers.retain(|pair| !typed(pair));
        }
    }
}

/// `@file`, or text. Both can be quoted.
fn form_value(pair: &mut Pair) -> Result<()> {
    if pair.value.starts_with('<') {
        bail!("--form reads a field from a file, which is not supported here");
    }
    let rest = pair.value.strip_prefix('@');
    pair.file = rest.is_some();
    let rest = rest.unwrap_or(&pair.value);
    let (value, after) = match rest.strip_prefix('"') {
        None => rest.split_once(';').map_or((rest.to_string(), ""), |(value, after)| (value.into(), after)),
        Some(quoted) => {
            let (mut value, mut chars) = (String::new(), quoted.chars());
            loop {
                match chars.next().context("A quote in a form field is not closed")? {
                    '"' => break,
                    '\\' => value.extend(chars.next()),
                    c => value.push(c),
                }
            }
            (value, chars.as_str())
        }
    };
    if !after.is_empty() {
        bail!("Extra settings of a form field, such as ;type=, are not supported");
    }
    pair.value = value;
    Ok(())
}

const IGNORED: [&str; 27] = [
    "--silent", "--show-error", "--verbose", "--include", "--fail", "--fail-with-body", "--globoff",
    "--no-buffer", "--progress-bar", "--compressed", "--http1.0", "--http1.1", "--http2", "--http3",
    "--http2-prior-knowledge", "--ipv4", "--ipv6", "--tlsv1.2", "--tlsv1.3", "--no-progress-meter",
    "--output", "--write-out", "--max-time", "--connect-timeout", "--retry", "--dump-header",
    "--max-redirs",
];

fn takes_value(name: &str) -> bool {
    const VALUES: [&str; 24] = [
        "--url", "--request", "--header", "--user-agent", "--referer", "--cookie", "--user", "--data",
        "--data-ascii", "--data-binary", "--data-raw", "--data-urlencode", "--json", "--form",
        "--form-string", "--output", "--write-out", "--max-time", "--connect-timeout", "--retry",
        "--dump-header", "--max-redirs", "--proxy", "--upload-file",
    ];
    VALUES.contains(&name)
}

fn long(letter: char) -> Option<String> {
    let name = match letter {
        'X' => "request",
        'H' => "header",
        'A' => "user-agent",
        'e' => "referer",
        'b' => "cookie",
        'u' => "user",
        'd' => "data",
        'F' => "form",
        'G' => "get",
        'I' => "head",
        'L' => "location",
        'k' => "insecure",
        's' => "silent",
        'S' => "show-error",
        'v' => "verbose",
        'i' => "include",
        'f' => "fail",
        'g' => "globoff",
        'N' => "no-buffer",
        '#' => "progress-bar",
        '0' => "http1.0",
        '4' => "ipv4",
        '6' => "ipv6",
        'o' => "output",
        'w' => "write-out",
        'm' => "max-time",
        'D' => "dump-header",
        'x' => "proxy",
        'T' => "upload-file",
        _ => return None,
    };
    Some(format!("--{name}"))
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Splits a command like a Unix shell, up to its end or to a pipe.
fn words(text: &str) -> Result<Vec<String>> {
    let mut chars = text.trim().trim_start_matches("$ ").chars().peekable();
    let mut words = vec![];
    // The word being read, and whether any of it was quoted.
    let mut word: Option<(String, bool)> = None;
    let open = "A quote in the command is not closed";
    loop {
        let next = chars.next();
        let Some(c) = next.filter(|c| !c.is_whitespace()) else {
            if let Some((done, quoted)) = word.take() {
                if !quoted && matches!(&*done, "|" | "||" | "&" | "&&" | ";" | ">" | ">>") {
                    break;
                }
                if done.starts_with('^') {
                    bail!("This command is for Windows cmd. Copy it as cURL for bash instead");
                }
                words.push(done);
            }
            match next {
                None | Some('\n') => break,
                _ => continue,
            }
        };
        if c == '\\' {
            let spaced = word.is_none() && chars.peek() == Some(&' ');
            match chars.next() {
                // The line goes on. Pasting into a single line turns the line break into a space.
                Some('\n') => {}
                _ if spaced => {}
                Some('\r') => drop(chars.next_if_eq(&'\n')),
                Some(c) => word.get_or_insert_default().0.push(c),
                None => {}
            }
            continue;
        }
        let (text, quoted) = word.get_or_insert_default();
        match c {
            '\'' => {
                *quoted = true;
                loop {
                    match chars.next().context(open)? {
                        '\'' => break,
                        c => text.push(c),
                    }
                }
            }
            '"' => {
                *quoted = true;
                loop {
                    match chars.next().context(open)? {
                        '"' => break,
                        '\\' => match chars.next().context(open)? {
                            '\n' => {}
                            c if "$`\"\\".contains(c) => text.push(c),
                            c => text.extend(['\\', c]),
                        },
                        c => text.push(c),
                    }
                }
            }
            '$' if chars.next_if_eq(&'\'').is_some() => {
                *quoted = true;
                loop {
                    match chars.next().context(open)? {
                        '\'' => break,
                        '\\' => text.push(escape(&mut chars).context(open)?),
                        c => text.push(c),
                    }
                }
            }
            c => text.push(c),
        }
    }
    Ok(words)
}

/// What follows a backslash inside `$'…'`.
fn escape(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<char> {
    let number = |chars: &mut std::iter::Peekable<std::str::Chars>, most: usize| {
        let mut value = 0;
        for _ in 0..most {
            let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) else { break };
            value = value * 16 + digit;
            chars.next();
        }
        char::from_u32(value)
    };
    Some(match chars.next()? {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        'x' => number(chars, 2)?,
        'u' => number(chars, 4)?,
        'U' => number(chars, 8)?,
        c => c,
    })
}

/// Parameters as they are written in a URL.
pub fn split_query(url: &str) -> Vec<Pair> {
    let url = url.split('#').next().unwrap_or_default();
    let Some((_, query)) = url.split_once('?') else { return vec![] };
    let parts = query.split('&').filter(|part| !part.is_empty());
    parts
        .map(|part| {
            let (name, value) = part.split_once('=').unwrap_or((part, ""));
            Pair::new(name, value)
        })
        .collect()
}

/// Puts parameters into a URL, in place of those it has.
pub fn join_query(url: &str, params: &[Pair]) -> String {
    let (url, end) = url.find('#').map_or((url, ""), |at| url.split_at(at));
    let start = url.split('?').next().unwrap_or_default();
    // Only what would end the parameter. The rest is encoded when it is sent.
    let safe = |text: &str| text.replace('&', "%26").replace('#', "%23");
    let params = params.iter().filter(|pair| pair.sent());
    let params: Vec<_> = params
        .map(|pair| format!("{}={}", safe(&pair.name).replace('=', "%3D"), safe(&pair.value)))
        .collect();
    let sign = if params.is_empty() { "" } else { "?" };
    format!("{start}{sign}{}{end}", params.join("&"))
}

impl Response {
    /// The content type without its settings, in lower case.
    pub fn content_type(&self) -> String {
        let ty = self.headers.iter().find(|(name, _)| name == "content-type");
        let ty = ty.and_then(|(_, ty)| ty.split(';').next()).unwrap_or_default();
        ty.trim().to_lowercase()
    }

    /// `None` if it is not text.
    pub fn text(&self) -> Option<String> {
        if self.body.iter().take(8000).any(|byte| *byte == 0) {
            return None;
        }
        if let Ok(text) = std::str::from_utf8(&self.body) {
            return Some(text.to_string());
        }
        let ty = self.headers.iter().find(|(name, _)| name == "content-type");
        let charset = ty.map(|(_, ty)| ty.to_lowercase()).unwrap_or_default();
        let ty = self.content_type();
        if charset.contains("8859-1") || charset.contains("windows-1252") {
            return Some(self.body.iter().map(|byte| char::from(*byte)).collect());
        }
        let text = ["text/", "json", "xml", "javascript"].iter().any(|kind| ty.contains(kind));
        text.then(|| String::from_utf8_lossy(&self.body).into())
    }
}

/// Lets the page look for its styles and pictures where it came from.
fn with_base(html: &[u8], url: &Url) -> Vec<u8> {
    let start = html[..html.len().min(100_000)].to_ascii_lowercase();
    let find = |tag: &[u8]| start.windows(tag.len()).position(|part| part == tag);
    if find(b"<base").is_some() {
        return html.to_vec();
    }
    let after = |tag: &[u8]| {
        let mut from = find(tag)?;
        // Not the start of a longer name, such as header.
        while !matches!(start.get(from + tag.len()), Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            from += 1 + start[from + 1..].windows(tag.len()).position(|part| part == tag)?;
        }
        Some(from + start[from..].iter().position(|byte| *byte == b'>')? + 1)
    };
    let at = after(b"<head").or_else(|| after(b"<html")).or_else(|| after(b"<!doctype")).unwrap_or(0);
    let base = format!("<base href=\"{url}\">");
    [&html[..at], base.as_bytes(), &html[at..]].concat()
}

/// Offers a page to the browser on this computer, until the job is dropped. A file would not do, as
/// browsers installed as a snap or flatpak cannot open it.
pub async fn serve(response: Response) -> Result<(String, net::Job<()>)> {
    // Hashers start with random keys. Other users of this computer cannot guess the address.
    let random = || std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), 0);
    let path = format!("/{:016x}{:016x}", random(), random());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = format!("http://{}{path}", listener.local_addr()?);
    let page = with_base(&response.body, &response.url);
    let ty = response.headers.iter().find(|(name, _)| name == "content-type");
    let ty = ty.map_or("text/html; charset=utf-8", |(_, ty)| ty);
    // The sandbox keeps the page away from cookies of other programs on this computer.
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nContent-Security-Policy: sandbox allow-scripts allow-forms \
         allow-modals allow-popups allow-popups-to-escape-sandbox\r\nConnection: close\r\n\r\n",
        page.len()
    );
    let answer = Arc::new([head.as_bytes(), &page].concat());
    let wanted = format!("GET {path} ");
    let job = net::run(async move {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let (answer, wanted) = (answer.clone(), wanted.clone());
            tokio::spawn(tokio::time::timeout(Duration::from_secs(30), async move {
                let mut asked = vec![];
                while !asked.windows(4).any(|end| end == b"\r\n\r\n") && asked.len() < 100_000 {
                    if socket.read_buf(&mut asked).await? == 0 {
                        break;
                    }
                }
                let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let found = asked.starts_with(wanted.as_bytes());
                socket.write_all(if found { &answer } else { missing }).await?;
                socket.shutdown().await
            }));
        }
    });
    Ok((address, job))
}

/// JSON with line breaks. Nothing else changes, so long numbers stay as the server wrote them.
pub fn pretty(text: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    let (mut out, mut depth) = (String::with_capacity(text.len() * 2), 0);
    let line = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    let (mut quoted, mut escaped) = (false, false);
    let mut chars = text.chars().filter(|c| *c != '\r').peekable();
    while let Some(c) = chars.next() {
        if quoted {
            out.push(c);
            quoted = escaped || c != '"';
            escaped = !escaped && c == '\\';
            continue;
        }
        match c {
            ' ' | '\t' | '\n' => {}
            '{' | '[' => {
                out.push(c);
                while chars.next_if(|c| c.is_whitespace()).is_some() {}
                match chars.next_if(|c| matches!(c, '}' | ']')) {
                    Some(end) => out.push(end),
                    None => {
                        depth += 1;
                        line(&mut out, depth);
                    }
                }
            }
            '}' | ']' => {
                depth -= 1;
                line(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                line(&mut out, depth);
            }
            ':' => out.push_str(": "),
            _ => {
                quoted = c == '"';
                out.push(c);
            }
        }
    }
    Some(out)
}
