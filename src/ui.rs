//! Small building blocks shared by every view.

use std::rc::Rc;

use gpui::{
    AnyElement, AnyView, App, ClickEvent, Context, Div, ElementId, Entity, EventEmitter, FocusHandle, Focusable, KeyBinding, MouseButton, Pixels, Point,
    PromptButton, PromptLevel, PromptResponse, Role, SharedString, Stateful, Subscription, Svg,
    Task, Window, actions, anchored, deferred, div, prelude::*, px, svg,
};

use crate::config::Kind;
use crate::net;
use crate::text::{TextEvent, TextField};
use crate::theme;

/// Height of the bars along the bottom, so that left and right line up.
pub const BAR: f32 = 42.;

actions!(dialog, [CloseDialog, CloseMenu]);

pub fn row() -> Div {
    div().flex().flex_row().items_center().gap_2()
}

pub fn col() -> Div {
    div().flex().flex_col()
}

fn base(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .tab_index(0)
        .flex_none()
        .px_2()
        .py_1()
        .rounded_md()
        // Only visible with keyboard focus, but always there so nothing moves.
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|style| style.border_color(theme::accent()))
        .text_sm()
        .whitespace_nowrap()
        .child(label)
}

pub fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base(id, label)
        .bg(theme::raised())
        .cursor_pointer()
        .hover(|style| style.bg(theme::hover()))
}

pub fn primary(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base(id, label)
        .bg(theme::accent())
        .text_color(theme::on_accent())
        .focus_visible(|style| style.border_color(theme::text()))
        .cursor_pointer()
        .hover(|style| style.opacity(0.85))
}

pub fn danger(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    button(id, label).text_color(theme::danger())
}

/// One choice out of several, or an on/off switch.
pub fn choice(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> Stateful<Div> {
    let choice = base(id, label).aria_selected(active).cursor_pointer();
    if active {
        choice.bg(theme::raised()).text_color(theme::accent())
    } else {
        choice.text_color(theme::muted()).hover(|style| style.bg(theme::raised()))
    }
}

/// An on/off switch with a box in front.
pub fn check(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool) -> Stateful<Div> {
    let (yes, no): (&[u8], &[u8]) = (
        include_bytes!("../assets/icons/square-check.svg"),
        include_bytes!("../assets/icons/square.svg"),
    );
    let color = if on { theme::accent() } else { theme::muted() };
    let mark = icon(if on { yes } else { no }, 16.).text_color(color);
    // Reversed, because the label is in there already.
    choice(id, label, on).flex().flex_row_reverse().items_center().gap_1().child(mark)
}

/// A drawn icon, never a character: not every font has those. Icons are from lucide (ISC).
pub fn icon(data: &'static [u8], size: f32) -> Svg {
    svg().data(data).size(px(size)).flex_none().text_color(theme::muted())
}

/// In front of something that folds.
pub fn arrow(open: bool) -> Svg {
    match open {
        true => icon(include_bytes!("../assets/icons/chevron-down.svg"), 14.),
        false => icon(include_bytes!("../assets/icons/chevron-right.svg"), 14.),
    }
}

/// Marks something that is not saved, or that is filled in.
pub fn dot() -> Div {
    div().size(px(6.)).flex_none().rounded_full().bg(theme::accent())
}

/// Quiet square button. The name shows as a tooltip.
pub fn icon_button(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    data: &'static [u8],
) -> Stateful<Div> {
    let name = name.into();
    svg_button(id, name.clone(), icon(data, 16.)).tooltip(tip(name))
}

/// The same with an icon of any color, and without the tooltip.
pub fn svg_button(id: impl Into<ElementId>, name: impl Into<SharedString>, svg: Svg) -> Stateful<Div> {
    let name = name.into();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(name.clone())
        .tab_index(0)
        .flex_none()
        .p(px(6.))
        .rounded_md()
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|style| style.border_color(theme::accent()))
        .cursor_pointer()
        .hover(|style| style.bg(theme::hover()))
        .child(svg)
}

/// Changes between the dark and the light theme.
pub fn theme_button() -> Stateful<Div> {
    let (name, icon): (_, &[u8]) = match theme::is_light() {
        true => ("Dark theme", include_bytes!("../assets/icons/moon.svg")),
        false => ("Light theme", include_bytes!("../assets/icons/sun.svg")),
    };
    icon_button("theme", name, icon)
        .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::SwitchTheme), cx))
}

pub fn logo(kind: Kind, size: f32) -> Svg {
    svg().data(kind.icon()).size(px(size)).flex_none().text_color(theme::brand(kind))
}

/// Text in a small box, for tooltips and for what is being dragged.
pub struct Tip {
    pub text: SharedString,
    /// How far from the usual place.
    pub shift: Point<Pixels>,
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let text = div()
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(theme::border())
            .bg(theme::raised())
            .text_color(theme::text())
            .text_sm()
            .child(self.text.clone());
        div().pl(self.shift.x).pt(self.shift.y).child(text)
    }
}

/// For `.tooltip(…)`.
pub fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let text = text.into();
    move |_, cx| cx.new(|_| Tip { text: text.clone(), shift: Point::default() }).into()
}

pub fn label(text: impl Into<SharedString>) -> Div {
    div().flex_none().text_sm().text_color(theme::muted()).child(text.into())
}

pub fn toolbar() -> Div {
    row().flex_none().flex_wrap().px_2().py(px(6.)).border_b_1().border_color(theme::border())
}

/// Key name with the main shortcut modifier: Cmd on macOS, Ctrl elsewhere.
#[macro_export]
macro_rules! secondary {
    ($key:literal) => {
        if cfg!(target_os = "macos") { concat!("cmd-", $key) } else { concat!("ctrl-", $key) }
    };
}

/// State of the one job a view can have running.
#[derive(Default)]
pub struct Status {
    task: Option<Task<()>>,
    pub text: SharedString,
    pub error: bool,
}

impl Status {
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    pub fn say(&mut self, text: impl Into<SharedString>) {
        self.text = text.into();
        self.error = false;
    }

    pub fn fail(&mut self, err: &anyhow::Error) {
        self.text = format!("{err:#}").into();
        self.error = true;
    }

    /// Shows why the table did not do something, or takes that away again.
    pub fn refused(&mut self, why: &Option<String>) {
        match why {
            Some(why) => self.fail(&anyhow::anyhow!("{why}")),
            None if self.error => self.say(""),
            None => {}
        }
    }

    /// Drops the running job, which also cancels it on the tokio side.
    pub fn stop(&mut self) {
        self.task = None;
    }

    pub fn bar(&self) -> Stateful<Div> {
        div()
            .id("status")
            .role(Role::Status)
            .flex_none()
            .min_h(px(BAR))
            .max_h(px(120.))
            .overflow_y_scroll()
            .px_2()
            .py(px(10.))
            .line_height(px(20.))
            .border_t_1()
            .border_color(theme::border())
            .bg(theme::panel())
            .text_sm()
            .text_color(if self.error { theme::danger() } else { theme::muted() })
            .child(if self.text.is_empty() { "Ready".into() } else { self.text.clone() })
    }
}

/// Views that run one background job at a time and report it in their status bar.
pub trait Work: Sized + 'static {
    fn status(&mut self) -> &mut Status;

    /// Ignored while another job runs, so a stray click cannot cut a save short.
    fn work<T: Send + 'static>(
        &mut self,
        label: impl Into<SharedString>,
        job: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.status().busy() {
            return;
        }
        let job = net::run(job);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| {
                this.status().task = None;
                match result {
                    Ok(value) => {
                        this.status().say("");
                        done(this, value, window, cx);
                    }
                    Err(err) => this.status().fail(&err),
                }
                cx.notify();
            })
            .ok();
        });
        self.status().say(label);
        self.status().task = Some(task);
        cx.notify();
    }
}

/// Asks before something that cannot be undone, then runs `then` if the user agrees.
pub fn confirm<V: 'static>(
    question: &str,
    detail: &str,
    action: &str,
    window: &mut Window,
    cx: &mut Context<V>,
    then: impl FnOnce(&mut V, &mut Window, &mut Context<V>) + 'static,
) {
    let answer =
        window.prompt(PromptLevel::Warning, question, Some(detail), &[action, "Cancel"], cx);
    cx.spawn_in(window, async move |this, cx| {
        if answer.await == Ok(0) {
            this.update_in(cx, then).ok();
        }
    })
    .detach();
}

/// Adds the click handler, or greys the button out. Hiding it instead would move what is below
/// between the two clicks of a double click.
pub fn when_able(
    button: Stateful<Div>,
    able: bool,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    if able { button.on_click(click) } else { button.opacity(0.4).cursor_default() }
}

/// "1 row" or "2 rows", given the plural.
pub fn count(n: usize, plural: &str) -> String {
    let one = match plural.strip_suffix("ies") {
        Some(stem) => format!("{stem}y"),
        None => plural.trim_end_matches('s').into(),
    };
    format!("{n} {}", if n == 1 { &one } else { plural })
}

/// Lists up to a screenful of lines for a confirmation.
pub fn preview(lines: &[String]) -> String {
    const SHOWN: usize = 12;
    let mut text = lines
        .iter()
        .take(SHOWN)
        .map(|line| {
            let short: String = line.chars().take(300).collect();
            if short.len() < line.len() { format!("{short}…") } else { short }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() > SHOWN {
        text += &format!("\n… and {} more", lines.len() - SHOWN);
    }
    text
}

/// A one-line question shown in place, such as a new name.
pub struct Ask {
    title: SharedString,
    field: Entity<TextField>,
    previous: Option<FocusHandle>,
    _events: Subscription,
}

impl Ask {
    pub fn open<V: 'static>(
        title: impl Into<SharedString>,
        value: &str,
        window: &mut Window,
        cx: &mut Context<V>,
        slot: fn(&mut V) -> &mut Option<Ask>,
        then: impl FnOnce(&mut V, String, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let field = cx.new(|cx| {
            let mut field = TextField::line("", cx);
            field.set_text(value, cx);
            field.select_everything(cx);
            field
        });
        let previous = window.focused(cx);
        window.focus(&field.focus_handle(cx), cx);
        let mut then = Some(then);
        let events = cx.subscribe_in(&field, window, move |view, field, event, window, cx| {
            if matches!(event, TextEvent::Changed) {
                return;
            }
            let answer = field.read(cx).text().trim().to_string();
            if let Some(ask) = slot(view).take()
                && let Some(previous) = ask.previous
            {
                window.focus(&previous, cx);
            }
            if matches!(event, TextEvent::Submit)
                && !answer.is_empty()
                && let Some(then) = then.take()
            {
                then(view, answer, window, cx);
            }
            cx.notify();
        });
        Self { title: title.into(), field, previous, _events: events }
    }

    pub fn render(&self) -> Div {
        toolbar()
            .bg(theme::raised())
            .child(label(self.title.clone()))
            .child(div().flex_1().min_w(px(200.)).child(self.field.clone()))
            .child(label("Enter to confirm, Esc to cancel"))
    }
}

type Act<V> = Rc<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

/// Actions at the pointer, opened with a right click.
pub struct Menu<V> {
    at: Point<Pixels>,
    /// `None` is a line between two groups.
    items: Vec<Option<(SharedString, Act<V>)>>,
    slot: fn(&mut V) -> &mut Option<Menu<V>>,
    focus: FocusHandle,
    previous: Option<FocusHandle>,
}

impl<V: 'static> Menu<V> {
    pub fn open(
        at: Point<Pixels>,
        slot: fn(&mut V) -> &mut Option<Menu<V>>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Self {
        let (focus, previous) = (cx.focus_handle(), window.focused(cx));
        window.focus(&focus, cx);
        cx.notify();
        Self { at, items: vec![], slot, focus, previous }
    }

    pub fn item(
        mut self,
        name: impl Into<SharedString>,
        act: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        self.items.push(Some((name.into(), Rc::new(act))));
        self
    }

    pub fn line(mut self) -> Self {
        self.items.push(None);
        self
    }

    fn close(
        view: &mut V,
        slot: fn(&mut V) -> &mut Option<Menu<V>>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        if let Some(previous) = slot(view).take().and_then(|menu| menu.previous) {
            window.focus(&previous, cx);
        }
        cx.notify();
    }

    pub fn render(&self, cx: &mut Context<V>) -> AnyElement {
        let slot = self.slot;
        let items = self.items.iter().enumerate().map(|(ix, item)| {
            let Some((name, act)) = item else {
                return div().my_1().h(px(1.)).bg(theme::border()).into_any_element();
            };
            let act = act.clone();
            div()
                .id(ix)
                .role(Role::MenuItem)
                .aria_label(name.clone())
                .tab_index(0)
                .px_3()
                .py_1()
                .rounded_sm()
                .border_1()
                .border_color(gpui::transparent_black())
                .focus_visible(|style| style.border_color(theme::accent()))
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .child(name.clone())
                .on_click(cx.listener(move |view, _, window, cx| {
                    Self::close(view, slot, window, cx);
                    act(view, window, cx);
                }))
                .into_any_element()
        });
        let list = col()
            .id("menu")
            .role(Role::Menu)
            .key_context("Menu")
            .track_focus(&self.focus)
            .on_action(cx.listener(move |view, _: &CloseMenu, window, cx| {
                Self::close(view, slot, window, cx)
            }))
            .on_mouse_down_out(cx.listener(move |view, _, window, cx| {
                Self::close(view, slot, window, cx)
            }))
            .occlude()
            .min_w(px(190.))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .bg(theme::raised())
            .shadow_lg()
            .text_sm()
            .text_color(theme::text())
            .children(items);
        // Moves away from the edges of the window.
        let placed = anchored().position(self.at).snap_to_window_with_margin(px(8.)).child(list);
        deferred(placed).with_priority(1).into_any_element()
    }
}

pub fn focus(field: &Entity<TextField>, window: &mut Window, cx: &mut App) {
    window.focus(&field.focus_handle(cx), cx);
}

/// Replaces the system's message box, which cuts long statements off on Linux.
struct Dialog {
    question: String,
    detail: Option<String>,
    answers: Vec<PromptButton>,
    focus: FocusHandle,
}

pub fn use_own_dialogs(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseDialog, Some("Dialog")),
        KeyBinding::new("escape", CloseMenu, Some("Menu")),
    ]);
    cx.set_prompt_builder(|_, question, detail, answers, handle, window, cx| {
        let dialog = cx.new(|cx| Dialog {
            question: question.into(),
            detail: detail.map(Into::into),
            answers: answers.into(),
            focus: cx.focus_handle(),
        });
        handle.with_view(dialog, window, cx)
    });
}

impl EventEmitter<PromptResponse> for Dialog {}

impl Focusable for Dialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Dialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The last answer is always the safe one, so Escape picks it.
        let last = self.answers.len().saturating_sub(1);
        let answers = self.answers.iter().enumerate().map(|(ix, answer)| {
            let style = if ix == last { button } else { primary };
            style(ix, answer.label().clone())
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(PromptResponse(ix))))
        });
        let detail = self.detail.clone().filter(|detail| !detail.is_empty()).map(|detail| {
            div()
                .id("detail")
                .max_h(px(360.))
                .overflow_y_scroll()
                .text_sm()
                .text_color(theme::muted())
                .child(detail)
        });
        div()
            .key_context("Dialog")
            .track_focus(&self.focus)
            .on_action(cx.listener(move |_, _: &CloseDialog, _, cx| {
                cx.emit(PromptResponse(last));
            }))
            .size_full()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| cx.emit(PromptResponse(last))),
            )
            .bg(theme::scrim())
            .text_color(theme::text())
            .flex()
            .items_center()
            .justify_center()
            .child(
                col()
                    .id("dialog")
                    .occlude()
                    .role(Role::AlertDialog)
                    .aria_label(self.question.clone())
                    .w(px(560.))
                    .p_4()
                    .gap_3()
                    .bg(theme::panel())
                    .border_1()
                    .border_color(theme::border())
                    .rounded_md()
                    .child(self.question.clone())
                    .children(detail)
                    .child(row().justify_end().children(answers)),
            )
    }
}
