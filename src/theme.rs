//! Colors and fonts, dark and light.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{Hsla, Window, WindowAppearance, rgb, rgba};
use serde::{Deserialize, Serialize};

use crate::config::Kind;

#[cfg(target_os = "macos")]
pub const MONO: &str = "Menlo";
#[cfg(target_os = "windows")]
pub const MONO: &str = "Consolas";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const MONO: &str = "DejaVu Sans Mono";

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Dark,
    Light,
}

static LIGHT: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// Shows the picked theme, or the one of the system.
pub fn apply(picked: Option<Theme>, window: &mut Window) {
    let light = match picked {
        Some(theme) => theme == Theme::Light,
        None => {
            use WindowAppearance::{Light, VibrantLight};
            matches!(window.appearance(), Light | VibrantLight)
        }
    };
    LIGHT.store(light, Ordering::Relaxed);
    window.refresh();
}

macro_rules! colors {
    ($($name:ident = $dark:expr, $light:expr;)*) => {
        $(pub fn $name() -> Hsla { if is_light() { $light.into() } else { $dark.into() } })*
    };
}

colors! {
    bg = rgb(0x1b1d22), rgb(0xfcfcfd);
    panel = rgb(0x22252b), rgb(0xf3f4f7);
    raised = rgb(0x2b2f37), rgb(0xe5e8ee);
    hover = rgb(0x343943), rgb(0xd8dde6);
    input = rgb(0x16181c), rgb(0xffffff);
    border = rgb(0x3a3f4a), rgb(0xcbd1db);
    text = rgb(0xe3e6eb), rgb(0x1f2430);
    muted = rgb(0x949ba8), rgb(0x596273);
    accent = rgb(0x6cb2f7), rgb(0x1f6bc9);
    on_accent = rgb(0x0e1621), rgb(0xffffff);
    ok = rgb(0x8fce8a), rgb(0x2e7d32);
    warn = rgb(0xe8b768), rgb(0x945800);
    danger = rgb(0xf08080), rgb(0xc22f2f);
    close = rgb(0xc0392b), rgb(0xf0a199);
    selection = rgba(0x4a90d955), rgba(0x2f7fe044);
    edited = rgba(0xe8b76833), rgba(0xe8a53355);
    deleted = rgba(0xf0808033), rgba(0xe0505033);
    added = rgba(0x8fce8a2a), rgba(0x3fa04533);
    scrim = rgba(0x000000c0), rgba(0x00000080);
}

/// Logo color of each kind of server, readable on the background.
pub fn brand(kind: Kind) -> Hsla {
    let (dark, light) = match kind {
        Kind::Postgres => (0x6f9be8, 0x336791),
        Kind::ClickHouse => (0xfccc24, 0xa87c00),
        Kind::Scylla => (0x6cd5e7, 0x16839b),
        Kind::Redis => (0xff6b5e, 0xcf352b),
        Kind::S3 => (0xe8965a, 0xb8581a),
        Kind::Nats => (0x4cc38a, 0x1d8757),
    };
    rgb(if is_light() { light } else { dark }).into()
}
