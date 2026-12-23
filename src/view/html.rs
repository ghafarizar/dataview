//! A page from its HTML alone: text, links, lists and tables, without its styles or scripts.

use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, FontStyle, FontWeight, HighlightStyle, InteractiveText, ListState,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, Window, div, list, prelude::*, px,
};
use html5ever::tendril::TendrilSink;
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{ParseOpts, parse_document};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use url::Url;

use crate::theme;
use crate::ui::{row, tip};

/// The most HTML that is read, the most blocks that are made of it, and the longest block.
const READ: usize = 5_000_000;
const BLOCKS: usize = 20_000;
const LONGEST: usize = 20_000;
const PATIENCE: Duration = Duration::from_secs(3);
/// Deeper than any real page. Walking the tree takes stack for every level.
const DEEPEST: usize = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Look {
    bold: bool,
    italic: bool,
    code: bool,
    strike: bool,
}

/// Text with styles and links. The ranges are in order and do not overlap.
#[derive(Clone, Debug, Default)]
struct Rich {
    text: String,
    looks: Vec<(Range<usize>, Look)>,
    links: Vec<(Range<usize>, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Plain,
    Heading(u8),
    Code,
}

#[derive(Debug)]
enum Block {
    Text { kind: Kind, indent: usize, mark: Option<String>, rich: Rich },
    Row { cells: Vec<Rich>, head: bool, indent: usize },
    Line,
}

pub struct Page {
    blocks: Vec<Block>,
    /// Some of it is missing.
    pub cut: bool,
}

impl Page {
    /// `url` is what the links are relative to.
    pub fn new(html: &str, url: &Url) -> Self {
        let mut end = html.len().min(READ);
        while !html.is_char_boundary(end) {
            end -= 1;
        }
        // Without scripts, so what a page says to browsers that have none is shown.
        let tree_builder = TreeBuilderOpts { scripting_enabled: false, ..Default::default() };
        let options = ParseOpts { tree_builder, ..Default::default() };
        let mut parser = parse_document(RcDom::default(), options);
        // Tags nested by the thousands take the parser minutes, and a thread cannot be stopped.
        let (started, mut at) = (Instant::now(), 0);
        while at < end && started.elapsed() < PATIENCE {
            let mut next = (at + 4096).min(end);
            while !html.is_char_boundary(next) {
                next += 1;
            }
            parser.process(html[at..next].into());
            at = next;
        }
        let dom = parser.finish();
        let mut walker = Walker::new(url);
        walker.cut = at < html.len();
        walker.walk(&dom.document, 0);
        walker.flush();
        Self { blocks: walker.blocks, cut: walker.cut }
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }
}

struct Walker<'a> {
    url: &'a Url,
    blocks: Vec<Block>,
    cut: bool,
    rich: Rich,
    look: Look,
    link: Option<String>,
    kind: Kind,
    indent: usize,
    mark: Option<String>,
    /// The lists around this place, with the next number if they have them.
    lists: Vec<Option<usize>>,
}

fn tag(node: &Handle) -> &str {
    match &node.data {
        NodeData::Element { name, .. } => &name.local,
        _ => "",
    }
}

fn attribute(node: &Handle, wanted: &str) -> Option<String> {
    let NodeData::Element { attrs, .. } = &node.data else { return None };
    let attrs = attrs.borrow();
    attrs.iter().find(|attr| &*attr.name.local == wanted).map(|attr| attr.value.to_string())
}

fn is_hidden(node: &Handle) -> bool {
    let style = attribute(node, "style").unwrap_or_default().replace(' ', "").to_lowercase();
    attribute(node, "hidden").is_some() || style.contains("display:none")
}

/// Finds an element inside `node` that would not fit into the cell of a table.
fn has_blocks(node: &Handle, depth: usize) -> bool {
    const BLOCKS: [&str; 12] =
        ["table", "ul", "ol", "pre", "form", "h1", "h2", "h3", "h4", "article", "section", "nav"];
    depth > DEEPEST
        || node.children.borrow().iter().any(|child| {
            BLOCKS.contains(&tag(child)) || has_blocks(child, depth + 1)
        })
}

fn rows(table: &Handle, found: &mut Vec<Handle>) {
    for child in table.children.borrow().iter() {
        match tag(child) {
            "tr" => found.push(child.clone()),
            "thead" | "tbody" | "tfoot" => rows(child, found),
            _ => {}
        }
    }
}

impl<'a> Walker<'a> {
    fn new(url: &'a Url) -> Self {
        Self {
            url,
            blocks: vec![],
            cut: false,
            rich: Rich::default(),
            look: Look::default(),
            link: None,
            kind: Kind::Plain,
            indent: 0,
            mark: None,
            lists: vec![],
        }
    }

    /// Ends the block of text.
    fn flush(&mut self) {
        let mut rich = std::mem::take(&mut self.rich);
        let end = rich.text.trim_end().len();
        if end == 0 {
            return;
        }
        rich.text.truncate(end);
        rich.looks.retain_mut(|(range, _)| {
            range.end = range.end.min(end);
            range.start < range.end
        });
        rich.links.retain_mut(|(range, _)| {
            range.end = range.end.min(end);
            range.start < range.end
        });
        let (kind, indent, mark) = (self.kind, self.indent, self.mark.take());
        self.blocks.push(Block::Text { kind, indent, mark, rich });
    }

    fn text(&mut self, text: &str) {
        if self.rich.text.len() > LONGEST {
            self.flush();
        }
        let out = &mut self.rich.text;
        let start = out.len();
        if self.kind == Kind::Code {
            out.extend(text.chars().filter(|c| *c != '\r'));
            if start == 0 && out.starts_with('\n') {
                out.remove(0);
            }
        } else {
            for c in text.chars() {
                if !c.is_ascii_whitespace() {
                    out.push(c);
                } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            }
        }
        let range = start..out.len();
        if range.is_empty() {
            return;
        }
        if self.look != Look::default() {
            self.rich.looks.push((range.clone(), self.look));
        }
        if let Some(link) = &self.link {
            self.rich.links.push((range, link.clone()));
        }
    }

    fn children(&mut self, node: &Handle, depth: usize) {
        for child in node.children.borrow().iter() {
            self.walk(child, depth + 1);
        }
    }

    /// A block of its own, with what `change` sets only for it.
    fn block(&mut self, node: &Handle, depth: usize, change: impl FnOnce(&mut Self)) {
        self.flush();
        let (kind, indent) = (self.kind, self.indent);
        change(self);
        self.children(node, depth);
        self.flush();
        (self.kind, self.indent) = (kind, indent);
    }

    fn inline(&mut self, node: &Handle, depth: usize, change: impl FnOnce(&mut Look)) {
        let look = self.look;
        change(&mut self.look);
        self.children(node, depth);
        self.look = look;
    }

    fn walk(&mut self, node: &Handle, depth: usize) {
        if depth > DEEPEST || self.blocks.len() >= BLOCKS {
            self.cut = true;
            return;
        }
        if let NodeData::Text { contents } = &node.data {
            return self.text(&contents.borrow());
        }
        if is_hidden(node) {
            return;
        }
        match tag(node) {
            "head" | "script" | "style" | "template" | "iframe" | "object" | "svg" | "canvas"
            | "audio" | "video" | "select" | "textarea" => {}
            "br" => self.rich.text.push('\n'),
            "hr" => {
                self.flush();
                self.blocks.push(Block::Line);
            }
            "img" => {
                let alt = attribute(node, "alt").filter(|alt| !alt.trim().is_empty());
                if let Some(alt) = alt {
                    let italic = std::mem::replace(&mut self.look.italic, true);
                    self.text(&format!("[{}]", alt.trim()));
                    self.look.italic = italic;
                }
            }
            "b" | "strong" => self.inline(node, depth, |look| look.bold = true),
            "i" | "em" | "cite" | "var" | "dfn" => self.inline(node, depth, |look| look.italic = true),
            "code" | "kbd" | "samp" | "tt" => self.inline(node, depth, |look| look.code = true),
            "s" | "del" | "strike" => self.inline(node, depth, |look| look.strike = true),
            "a" => {
                let url = attribute(node, "href").and_then(|href| self.url.join(&href).ok());
                let url = url.filter(|url| matches!(url.scheme(), "http" | "https" | "mailto"));
                let before = std::mem::replace(&mut self.link, url.map(Into::into));
                self.children(node, depth);
                self.link = before;
            }
            name @ ("h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
                let level = name.as_bytes()[1] - b'0';
                self.block(node, depth, |this| this.kind = Kind::Heading(level))
            }
            "pre" => self.block(node, depth, |this| this.kind = Kind::Code),
            name @ ("ul" | "ol" | "menu") => {
                let start = attribute(node, "start").and_then(|start| start.parse().ok()).unwrap_or(1);
                self.lists.push((name == "ol").then_some(start));
                self.block(node, depth, |this| this.indent += 1);
                self.lists.pop();
            }
            "li" => {
                self.flush();
                self.mark = Some(match self.lists.last_mut() {
                    Some(Some(next)) => {
                        let mark = format!("{next}.");
                        *next = next.saturating_add(1);
                        mark
                    }
                    _ => "•".into(),
                });
                self.block(node, depth, |_| {});
                self.mark = None;
            }
            "blockquote" | "dd" => self.block(node, depth, |this| this.indent += 1),
            "table" => self.table(node, depth),
            "div" | "p" | "section" | "article" | "header" | "footer" | "nav" | "main" | "aside"
            | "form" | "fieldset" | "figure" | "figcaption" | "address" | "dl" | "dt" | "tr" | "td"
            | "th" | "caption" | "details" | "summary" | "legend" | "title" | "center" => {
                self.block(node, depth, |_| {})
            }
            _ => self.children(node, depth),
        }
    }

    fn table(&mut self, table: &Handle, depth: usize) {
        let mut found = vec![];
        rows(table, &mut found);
        let cells = |row: &Handle| -> Vec<Handle> {
            let children = row.children.borrow();
            children.iter().filter(|cell| matches!(tag(cell), "td" | "th")).cloned().collect()
        };
        let columns = found.iter().map(|row| cells(row).len()).max().unwrap_or(0);
        // Many old pages use tables only to place things.
        if columns < 2 || has_blocks(table, depth) {
            return self.block(table, depth, |_| {});
        }
        self.flush();
        for child in table.children.borrow().iter().filter(|child| tag(child) == "caption") {
            self.walk(child, depth + 1);
        }
        for row in found {
            if self.blocks.len() >= BLOCKS {
                self.cut = true;
                return;
            }
            let cells = cells(&row);
            let head = cells.iter().all(|cell| tag(cell) == "th");
            let mut cells: Vec<_> = cells.iter().map(|cell| self.cell(cell, depth)).collect();
            if cells.iter().any(|cell| !cell.text.is_empty()) {
                cells.resize_with(columns, Rich::default);
                self.blocks.push(Block::Row { cells, head, indent: self.indent });
            }
        }
    }

    fn cell(&self, node: &Handle, depth: usize) -> Rich {
        let mut walker = Walker::new(self.url);
        walker.children(node, depth);
        walker.flush();
        let mut cell = Rich::default();
        for block in walker.blocks {
            let Block::Text { rich, .. } = block else { continue };
            if !cell.text.is_empty() {
                cell.text.push('\n');
            }
            let start = cell.text.len();
            let moved = |range: Range<usize>| range.start + start..range.end + start;
            cell.text += &rich.text;
            cell.looks.extend(rich.looks.into_iter().map(|(range, look)| (moved(range), look)));
            cell.links.extend(rich.links.into_iter().map(|(range, link)| (moved(range), link)));
        }
        cell
    }
}

/// GPUI draws no bold or italic from the variable fonts that Linux desktops use for their windows.
fn styled_font(cx: &App) -> Option<SharedString> {
    static FONT: OnceLock<Option<&str>> = OnceLock::new();
    let find = || {
        let names = cx.text_system().all_font_names();
        ["Noto Sans", "DejaVu Sans"].into_iter().find(|wanted| names.iter().any(|name| name == wanted))
    };
    FONT.get_or_init(|| cfg!(target_os = "linux").then(find).flatten()).map(Into::into)
}

fn render_rich(rich: &Rich, id: (&'static str, usize), cx: &App) -> AnyElement {
    let looks = rich.looks.iter().map(|(range, look)| {
        let style = HighlightStyle {
            font_weight: look.bold.then_some(FontWeight::BOLD),
            font_style: look.italic.then_some(FontStyle::Italic),
            background_color: look.code.then(theme::raised),
            strikethrough: look
                .strike
                .then(|| StrikethroughStyle { thickness: px(1.), color: Some(theme::muted()) }),
            ..Default::default()
        };
        (range.clone(), style)
    });
    let links = rich.links.iter().map(|(range, _)| {
        let underline = UnderlineStyle { thickness: px(1.), color: None, wavy: false };
        let style = HighlightStyle {
            color: Some(theme::accent()),
            underline: Some(underline),
            ..Default::default()
        };
        (range.clone(), style)
    });
    let text = StyledText::new(rich.text.clone());
    let text = text.with_highlights(gpui::combine_highlights(looks, links).collect::<Vec<_>>());
    let fonts = styled_font(cx).into_iter().flat_map(|font| {
        let styled = rich.looks.iter().filter(|(_, look)| look.bold || look.italic);
        styled.map(move |(range, _)| (range.clone(), font.clone()))
    });
    let text = text.with_font_family_overrides(fonts);
    if rich.links.is_empty() {
        return text.into_any_element();
    }
    let ranges = rich.links.iter().map(|(range, _)| range.clone()).collect();
    let (links, hints) = (rich.links.clone(), rich.links.clone());
    InteractiveText::new(id, text)
        .on_click(ranges, move |ix, _, cx| cx.open_url(&links[ix].1))
        // A link can say one thing and lead to another.
        .tooltip(move |at, window, cx| {
            let (_, link) = hints.iter().find(|(range, _)| range.contains(&at))?;
            Some(tip(link.clone())(window, cx))
        })
        .into_any_element()
}

fn render_block(page: &Page, ix: usize, cx: &App) -> AnyElement {
    let bold = |el: gpui::Div| {
        el.font_weight(FontWeight::BOLD).when_some(styled_font(cx), |el, font| el.font_family(font))
    };
    let base = div().w_full().px_4().text_size(px(14.)).line_height(px(21.));
    match &page.blocks[ix] {
        Block::Line => base.py_3().child(div().h(px(1.)).bg(theme::border())).into_any_element(),
        Block::Text { kind, indent, mark, rich } => {
            let text = div().flex_1().min_w_0().child(render_rich(rich, ("text", ix), cx));
            let text = match kind {
                Kind::Plain => text,
                Kind::Heading(level) => {
                    let size = [24., 20., 17., 15.][(*level as usize - 1).min(3)];
                    bold(text.text_size(px(size)).line_height(px(size * 1.4)))
                }
                Kind::Code => text.p_2().rounded_md().bg(theme::panel()).font_family(theme::MONO),
            };
            let space = if matches!(kind, Kind::Heading(_)) { 10. } else { 4. };
            let mark = mark.clone().map(|mark| {
                div().flex_none().min_w(px(14.)).text_color(theme::muted()).child(mark)
            });
            let line = row().items_start().pl(px(20. * *indent as f32)).children(mark).child(text);
            base.pt(px(space)).pb(px(4.)).child(line).into_any_element()
        }
        Block::Row { cells, head, indent } => {
            let cells = cells.iter().enumerate().map(|(column, cell)| {
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme::border())
                    .when(*head, |el| bold(el.bg(theme::raised())))
                    .child(render_rich(cell, ("cell", ix * 1000 + column), cx))
            });
            let row = div().flex().ml(px(20. * *indent as f32)).children(cells);
            base.child(row).into_any_element()
        }
    }
}

pub fn render(page: &Arc<Page>, state: &ListState) -> AnyElement {
    let page = page.clone();
    let draw = move |ix: usize, _: &mut Window, cx: &mut App| render_block(&page, ix, cx);
    div().size_full().py_2().child(list(state.clone(), draw).size_full()).into_any_element()
}
