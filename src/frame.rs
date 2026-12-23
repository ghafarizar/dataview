//! Title bar and resize edges, for desktops such as GNOME on Wayland that leave them to the app.
//! Everywhere else the system draws its own, and this adds nothing.

use std::sync::{Arc, LazyLock};

use gpui::{
    App, ClickEvent, CursorStyle, Decorations, Div, ElementId, Hsla, Image, ImageFormat, MouseButton,
    ResizeEdge, Role, Stateful, Window, div, img, prelude::*, px,
};

use crate::theme;
use crate::ui::{col, icon, row};

static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
    let svg = include_bytes!("../assets/logo.svg").to_vec();
    Arc::new(Image::from_bytes(ImageFormat::Svg, svg))
});

/// `buttons` go next to the title.
pub fn frame(content: impl IntoElement, buttons: Div, window: &mut Window, cx: &mut App) -> Div {
    let root = col().relative().size_full().bg(theme::bg()).text_color(theme::text());
    let content = div().flex_1().min_h_0().child(content);
    let Decorations::Client { tiling } = window.window_decorations() else {
        return root.child(content);
    };
    let filled = window.is_maximized() || window.is_fullscreen();
    let edges = [
        (ResizeEdge::Top, !tiling.top),
        (ResizeEdge::Bottom, !tiling.bottom),
        (ResizeEdge::Left, !tiling.left),
        (ResizeEdge::Right, !tiling.right),
        // Corners come last, so they lie on top of the sides.
        (ResizeEdge::TopLeft, !tiling.top && !tiling.left),
        (ResizeEdge::TopRight, !tiling.top && !tiling.right),
        (ResizeEdge::BottomLeft, !tiling.bottom && !tiling.left),
        (ResizeEdge::BottomRight, !tiling.bottom && !tiling.right),
    ];
    let edges = edges.into_iter().filter(|(_, free)| *free && !filled).map(|(edge, _)| grip(edge));
    root.when(!filled, |el| el.border_1().border_color(theme::border()))
        .child(title_bar(filled, buttons, window, cx))
        .child(content)
        .children(edges)
}

fn title_bar(filled: bool, buttons: Div, window: &mut Window, cx: &mut App) -> impl IntoElement {
    // Set by a press on the bar itself, so dragging a text selection over it moves nothing.
    let pressed = window.use_keyed_state("title-pressed", cx, |_, _| false);
    let (press, release) = (pressed.clone(), pressed.clone());
    let can = window.window_controls();
    let (size_name, size_icon): (_, &[u8]) = match filled {
        true => ("Restore", include_bytes!("../assets/icons/copy.svg")),
        false => ("Maximize", include_bytes!("../assets/icons/square.svg")),
    };
    let (minimize, close) =
        (include_bytes!("../assets/icons/minus.svg"), include_bytes!("../assets/icons/x.svg"));
    row()
        .id("title-bar")
        .flex_none()
        .h(px(34.))
        .bg(theme::panel())
        .border_b_1()
        .border_color(theme::border())
        .on_mouse_down(MouseButton::Left, move |_, _, cx| press.write(cx, true))
        .on_mouse_up(MouseButton::Left, move |_, _, cx| release.write(cx, false))
        // Not on the press already: the desktop then takes the mouse, and no double click arrives.
        .on_mouse_move(move |event, window, cx| {
            if pressed.update(cx, |pressed, _| std::mem::take(pressed)) && event.dragging() {
                window.start_window_move();
            }
        })
        .on_click(|event, window, _| {
            if event.click_count() == 2 {
                toggle_size(window);
            }
        })
        .child(img(LOGO.clone()).ml_3().size(px(18.)).flex_none())
        .child(div().text_sm().text_color(theme::muted()).child("Dataview"))
        // A press here must not drag the window.
        .child(buttons.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()))
        .child(div().flex_1())
        .child(
            row()
                .gap_0()
                .h_full()
                .when(can.minimize, |el| {
                    let click = |_: &ClickEvent, window: &mut Window, _: &mut App| {
                        window.minimize_window()
                    };
                    el.child(control("Minimize", minimize, theme::hover()).on_click(click))
                })
                .when(can.maximize, |el| {
                    el.child(
                        control(size_name, size_icon, theme::hover())
                            .on_click(|_, window, _| toggle_size(window)),
                    )
                })
                .child(control("Close", close, theme::close()).on_click(|_, window, cx| {
                    // Quits, but asks first when something is not saved.
                    window.dispatch_action(Box::new(crate::Quit), cx)
                })),
        )
}

fn toggle_size(window: &mut Window) {
    if window.is_fullscreen() { window.toggle_fullscreen() } else { window.zoom_window() }
}

fn control(name: &'static str, data: &'static [u8], hover: Hsla) -> Stateful<Div> {
    div()
        .id(ElementId::from(name))
        .role(Role::Button)
        .aria_label(name)
        .flex()
        .items_center()
        .justify_center()
        .w(px(44.))
        .h_full()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        // A press here must not drag the window.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(icon(data, 16.).text_color(theme::text()))
}

fn grip(edge: ResizeEdge) -> impl IntoElement {
    let (side, corner) = (px(5.), px(10.));
    let el = div().absolute().occlude();
    let el = match edge {
        ResizeEdge::Top => el.top_0().left_0().w_full().h(side),
        ResizeEdge::Bottom => el.bottom_0().left_0().w_full().h(side),
        ResizeEdge::Left => el.left_0().top_0().h_full().w(side),
        ResizeEdge::Right => el.right_0().top_0().h_full().w(side),
        ResizeEdge::TopLeft => el.top_0().left_0().size(corner),
        ResizeEdge::TopRight => el.top_0().right_0().size(corner),
        ResizeEdge::BottomLeft => el.bottom_0().left_0().size(corner),
        ResizeEdge::BottomRight => el.bottom_0().right_0().size(corner),
    };
    let cursor = match edge {
        ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
        ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
    };
    el.cursor(cursor)
        .on_mouse_down(MouseButton::Left, move |_, window, _| window.start_window_resize(edge))
}
