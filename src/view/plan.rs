use std::ops::Range;

use gpui::{
    AnyElement, ClipboardItem, Context, Div, Entity, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point,
    Role, ScrollHandle, Stateful, Window, div, point, prelude::*, px, relative, uniform_list,
};

use crate::db::plan::{Event, Explained, Plan, Step, Trace};
use super::http::shorten;
use crate::syntax::Syntax;
use crate::text::TextField;
use crate::theme;
use crate::ui::{button, choice, col, label, row, tip, toolbar};

const WIDTH: f32 = 236.;
const HEIGHT: f32 = 88.;
const GAP: f32 = 22.;
const DROP: f32 = 44.;
const MARGIN: f32 = 24.;

/// A query plan as a diagram and as text, or a trace as a timeline.
pub struct PlanView {
    shown: Explained,
    /// Shows the text.
    pub raw: bool,
    text: Entity<TextField>,
    note: &'static str,
    /// Top left corner of each step.
    places: Vec<(f32, f32)>,
    size: (f32, f32),
    selected: Option<usize>,
    /// Step to bring into view once the size of the view is known.
    find: Option<usize>,
    scroll: ScrollHandle,
    /// Where a drag began, and the offset then.
    grab: Option<(Point<Pixels>, Point<Pixels>)>,
    dragged: bool,
}

impl PlanView {
    pub fn new(shown: Explained, raw: bool, cx: &mut Context<Self>) -> Self {
        let places = match &shown {
            Explained::Plan(Some(plan), _) => place(&plan.steps),
            _ => vec![],
        };
        let printed = if let Explained::Plan(_, text) = &shown { text } else { "" };
        let (cut, note) = shorten(printed);
        let text = cx.new(|cx| {
            let mut field = TextField::area("", cx);
            field.set_read_only(true);
            field.set_syntax(printed.starts_with('[').then_some(Syntax::Json), cx);
            field.set_text(cut, cx);
            field.scroll_to_start();
            field
        });
        let far = |pick: fn(&(f32, f32)) -> f32| places.iter().map(pick).fold(0., f32::max);
        let size = (far(|at| at.0) + WIDTH + MARGIN, far(|at| at.1) + HEIGHT + MARGIN);
        Self {
            shown,
            raw,
            text,
            note,
            places,
            size,
            selected: None,
            find: Some(0),
            scroll: ScrollHandle::new(),
            grab: None,
            dragged: false,
        }
    }

    fn select(&mut self, step: Option<usize>, cx: &mut Context<Self>) {
        self.selected = step;
        cx.notify();
    }

    fn drag(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((from, offset)) = self.grab.filter(|_| event.dragging()) else {
            self.grab = None;
            return;
        };
        let by = event.position - from;
        self.dragged |= by.x.abs() > px(4.) || by.y.abs() > px(4.);
        if self.dragged {
            self.go(offset + by);
            cx.notify();
        }
    }

    fn go(&self, to: Point<Pixels>) {
        let max = self.scroll.max_offset();
        let zero = px(0.);
        self.scroll.set_offset(point(to.x.min(zero).max(-max.x), to.y.min(zero).max(-max.y)));
    }

    fn render_plan(&self, plan: &Plan, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let view = self.scroll.bounds().size;
        if view.width == px(0.) {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        let offset = self.scroll.offset();
        // Plans over many partitions have thousands of steps, so only draw what can be seen.
        let seen = |x: f32, y: f32, width: f32, height: f32| {
            let (left, top) = (px(x) + offset.x, px(y) + offset.y);
            left < view.width && top < view.height && left + px(width) > px(0.) && top + px(height) > px(0.)
        };
        let line = |x: f32, y: f32, width: f32, height: f32| {
            seen(x, y, width, height).then(|| {
                let line = div().absolute().left(px(x)).top(px(y)).w(px(width)).h(px(height));
                line.bg(theme::border()).into_any_element()
            })
        };
        let mut drawn: Vec<Option<AnyElement>> = vec![];
        // Left and right end of the bar above the children of each step.
        let mut bars: Vec<Option<(f32, f32)>> = vec![None; plan.steps.len()];
        for (step, (x, y)) in plan.steps.iter().zip(&self.places) {
            if let Some(parent) = step.parent {
                let middle = x + WIDTH / 2.;
                let (from, to) = bars[parent].unwrap_or((middle, middle));
                bars[parent] = Some((from.min(middle), to.max(middle)));
                drawn.push(line(middle, y - DROP / 2., 1., DROP / 2.));
            }
        }
        for (bar, (x, y)) in bars.iter().zip(&self.places) {
            if let Some((from, to)) = bar {
                drawn.push(line(x + WIDTH / 2., y + HEIGHT, 1., DROP / 2.));
                drawn.push(line(*from, y + HEIGHT + DROP / 2., to - from + 1., 1.));
            }
        }
        for (ix, (step, (x, y))) in plan.steps.iter().zip(&self.places).enumerate() {
            if seen(*x, *y, WIDTH, HEIGHT) {
                let card = self.render_step(ix, step, cx).absolute().left(px(*x)).top(px(*y));
                drawn.push(Some(card.into_any_element()));
            }
        }
        let canvas = div().relative().flex_none().mx_auto().w(px(self.size.0)).h(px(self.size.1));
        let diagram = div()
            .id("diagram")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    this.grab = Some((event.position, this.scroll.offset()));
                    this.dragged = false;
                }),
            )
            .on_mouse_move(cx.listener(Self::drag))
            .child(canvas.children(drawn.into_iter().flatten()));
        row().gap_0().items_start().size_full().child(diagram).child(self.render_side(plan, cx))
    }

    fn render_step(&self, ix: usize, step: &Step, cx: &mut Context<Self>) -> Stateful<Div> {
        let color = heat(step.share);
        let measure = match (step.time, step.cost) {
            _ if step.skipped => "never ran".to_string(),
            (Some(time), _) => milliseconds(time),
            (None, Some(cost)) => format!("cost {}", number(cost)),
            _ => String::new(),
        };
        let wrong = step.off.and_then(wrong);
        let rows = match (step.rows, step.planned) {
            (Some(rows), Some(planned)) if wrong.is_none() => {
                format!("{}, planned {}", rows_of(rows), number(planned))
            }
            (Some(rows), Some(_)) => format!("{}, {}", rows_of(rows), wrong.as_deref().unwrap_or_default()),
            (Some(rows), None) => rows_of(rows),
            (None, Some(planned)) => format!("{} planned", rows_of(planned)),
            _ => step.note.clone(),
        };
        let bar = step.share.map(|share| {
            let part = div().h_full().w(relative(share as f32)).rounded_sm().bg(color);
            div().h(px(3.)).w_full().rounded_sm().bg(theme::bg()).child(part)
        });
        let line = |text: String| div().text_xs().truncate().child(text);
        col()
            .id(ix)
            .role(Role::Button)
            .aria_label(format!("{} {} {measure}", step.name, step.about))
            .tab_index(0)
            .w(px(WIDTH))
            .h(px(HEIGHT))
            .px(px(10.))
            .py(px(8.))
            .justify_between()
            .rounded_md()
            .border_1()
            .border_color(if self.selected == Some(ix) { theme::accent() } else { theme::border() })
            .focus_visible(|style| style.border_color(theme::accent()))
            .bg(theme::panel())
            .cursor_pointer()
            .hover(|style| style.bg(theme::raised()))
            .when(step.skipped, |el| el.opacity(0.6))
            .child(
                row()
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(step.name.clone()))
                    .child(div().flex_none().text_xs().text_color(color).child(measure)),
            )
            .child(line(step.about.clone()).text_color(theme::muted()))
            .child(line(rows).text_color(if wrong.is_some() { theme::warn() } else { theme::muted() }))
            .children(bar)
            .on_click(cx.listener(move |this, _, _, cx| {
                // Letting go of a drag also counts as a click.
                if !std::mem::take(&mut this.dragged) {
                    this.select(Some(ix), cx);
                }
            }))
    }

    /// The selected step, or the whole plan.
    fn render_side(&self, plan: &Plan, cx: &mut Context<Self>) -> Stateful<Div> {
        let side = col()
            .id("side")
            .w(px(320.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .p_3()
            .gap_2()
            .border_l_1()
            .border_color(theme::border())
            .bg(theme::panel());
        if let Some(step) = self.selected.and_then(|ix| plan.steps.get(ix)) {
            let back = button("overview", "Overview").on_click(cx.listener(|this, _, _, cx| this.select(None, cx)));
            let own = step.time.map(|time| ("Time in this step alone".to_string(), milliseconds(time)));
            return side
                .child(row().child(div().flex_1().min_w_0().truncate().child(step.name.clone())).child(back))
                .children(own.iter().chain(&step.details).map(pair));
        }
        let mut slow: Vec<_> = (0..plan.steps.len()).filter(|ix| plan.steps[*ix].share > Some(0.)).collect();
        slow.sort_by(|a, b| plan.steps[*b].share.partial_cmp(&plan.steps[*a].share).unwrap());
        let timed = plan.steps.iter().any(|step| step.time.is_some());
        let slow = slow.into_iter().take(5).map(|ix| {
            let step = &plan.steps[ix];
            let share = step.share.unwrap_or(0.);
            row()
                .id(("slow", ix))
                .role(Role::Button)
                .aria_label(format!("Show {}", step.name))
                .tab_index(0)
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(gpui::transparent_black())
                .focus_visible(|style| style.border_color(theme::accent()))
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .text_sm()
                .child(div().flex_1().min_w_0().truncate().child(format!("{} {}", step.name, step.about)))
                .child(div().flex_none().text_color(heat(step.share)).child(format!("{:.0}%", share * 100.)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.find = Some(ix);
                    this.select(Some(ix), cx);
                }))
        });
        let slow: Vec<_> = slow.collect();
        let title = if timed { "Slowest steps" } else { "Highest estimated cost" };
        side.children(plan.summary.iter().map(pair))
            .when(!slow.is_empty(), |el| el.child(label(title)).children(slow))
            .child(label("Click a step for its details. Drag to move around.").whitespace_normal())
    }

    fn render_bar(&self, drawn: bool, cx: &mut Context<Self>) -> Div {
        let shows = [("Preview", false), ("Raw", true)].into_iter().filter(|(_, raw)| *raw || drawn);
        let shows = shows.map(|(name, raw)| {
            choice(name, name, raw == (self.raw || !drawn)).on_click(cx.listener(move |this, _, _, cx| {
                this.raw = raw;
                cx.notify();
            }))
        });
        let note = if self.raw || !drawn { self.note } else { "" };
        toolbar().gap_1().children(shows).child(label(note).flex_1().min_w_0().truncate()).child(
            button("copy", "Copy").tooltip(tip("Copy what the server printed")).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Explained::Plan(_, text) = &this.shown {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    }
                },
            )),
        )
    }

    fn render_trace(&self, trace: &Trace, cx: &mut Context<Self>) -> Div {
        let summary = row().flex_none().flex_wrap().gap_4().px_3().py_2().children(
            trace.summary.iter().map(|(name, value)| {
                row().gap_1().child(label(name.clone())).child(div().text_sm().child(value.clone()))
            }),
        );
        let list = uniform_list(
            "events",
            trace.events.len(),
            cx.processor(|this, range: Range<usize>, _, _| {
                let Explained::Trace(trace) = &this.shown else { return vec![] };
                range.map(|ix| event(ix, &trace.events[ix], trace.total)).collect()
            }),
        );
        col().size_full().child(summary).child(list.flex_1().min_h_0())
    }
}

impl Render for PlanView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.scroll.bounds().size;
        if view.width > px(0.)
            && let Some((x, y)) = self.find.take().and_then(|ix| self.places.get(ix))
        {
            let middle = |at: f32, size: f32, view: Pixels| view / 2. - px(at + size / 2.);
            self.go(point(middle(*x, WIDTH, view.width), middle(*y, HEIGHT, view.height)));
        }
        let plan = match &self.shown {
            Explained::Trace(trace) => return self.render_trace(trace, cx),
            Explained::Plan(plan, _) => plan.as_ref(),
        };
        let body = match plan.filter(|_| !self.raw) {
            Some(plan) => self.render_plan(plan, window, cx).into_any_element(),
            None => self.text.clone().into_any_element(),
        };
        let bar = self.render_bar(plan.is_some(), cx);
        col().size_full().child(bar).child(div().flex_1().min_h_0().child(body))
    }
}

/// Puts every step above the middle of the steps it reads from.
fn place(steps: &[Step]) -> Vec<(f32, f32)> {
    let mut places = vec![(0., MARGIN); steps.len()];
    let mut below: Vec<Option<(f32, f32)>> = vec![None; steps.len()];
    let mut leaf = vec![true; steps.len()];
    for (ix, step) in steps.iter().enumerate() {
        if let Some(parent) = step.parent {
            leaf[parent] = false;
            places[ix].1 = places[parent].1 + HEIGHT + DROP;
        }
    }
    let mut next = MARGIN;
    for ix in (0..steps.len()).filter(|ix| leaf[*ix]) {
        places[ix].0 = next;
        next += WIDTH + GAP;
    }
    // Backwards, so the steps below are placed first.
    for ix in (0..steps.len()).rev() {
        if let Some((from, to)) = below[ix] {
            places[ix].0 = (from + to) / 2.;
        }
        if let Some(parent) = steps[ix].parent {
            let x = places[ix].0;
            let (from, to) = below[parent].unwrap_or((x, x));
            below[parent] = Some((from.min(x), to.max(x)));
        }
    }
    places
}

fn event(ix: usize, event: &Event, total: f64) -> AnyElement {
    let took = event.at - event.since;
    let share = |time: f64| relative((time / total.max(1.)) as f32);
    let bar = div().relative().w(px(220.)).flex_none().h(px(6.)).rounded_sm().bg(theme::panel()).child(
        div()
            .absolute()
            .h_full()
            .left(share(event.since))
            .w(share(took))
            .min_w(px(2.))
            .rounded_sm()
            .bg(heat(Some(took / total.max(1.)))),
    );
    let fixed = |width: f32, text: String| {
        div().w(px(width)).flex_none().truncate().text_color(theme::muted()).child(text)
    };
    row()
        .id(ix)
        .w_full()
        .h(px(26.))
        .px_3()
        .text_sm()
        .hover(|style| style.bg(theme::raised()))
        .child(fixed(80., milliseconds(event.at / 1000.)))
        .child(bar)
        .child(fixed(190., format!("{} {}", event.node, event.thread)))
        .child(div().flex_1().min_w_0().truncate().child(event.activity.clone()))
        .tooltip(tip(format!("{} after the event before it: {}", milliseconds(took / 1000.), event.activity)))
        .into_any_element()
}

fn pair((name, value): &(String, String)) -> Div {
    col()
        .flex_none()
        .child(div().text_xs().text_color(theme::muted()).child(name.clone()))
        .child(div().text_sm().child(value.clone()))
}

fn heat(share: Option<f64>) -> Hsla {
    match share {
        Some(share) if share >= 0.4 => theme::danger(),
        Some(share) if share >= 0.1 => theme::warn(),
        _ => theme::muted(),
    }
}

/// Says so if the server expected ten times more or fewer rows.
fn wrong(off: f64) -> Option<String> {
    match off {
        10.0.. => Some(format!("{}× more than planned", number(off))),
        ..=0.1 => Some(format!("{}× fewer than planned", number(1. / off))),
        _ => None,
    }
}

fn milliseconds(time: f64) -> String {
    match time {
        1000.0.. => format!("{:.2} s", time / 1000.),
        10.0.. => format!("{time:.0} ms"),
        1.0.. => format!("{time:.1} ms"),
        _ => format!("{time:.3} ms"),
    }
}

fn rows_of(count: f64) -> String {
    let count = number(count);
    format!("{count} {}", if count == "1" { "row" } else { "rows" })
}

/// Whole, with commas between the thousands.
fn number(value: f64) -> String {
    let digits = format!("{value:.0}");
    let mut out = String::new();
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}
