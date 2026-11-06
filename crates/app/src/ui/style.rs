//! The look: a teal accent over the stock neutral palette, the icons we
//! bundle, and small building blocks shared by the views.
//!
//! The layout takes its cues from the Sonora music player (a GPUI app too):
//! a quiet near-black or near-white canvas, a sidebar of icon + label rows, a
//! large page header with pill-shaped actions, small uppercase section
//! labels, and a status bar along the bottom. Only the ideas are borrowed;
//! the colours come from our own app icon.

use std::borrow::Cow;

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Theme, ThemeMode, h_flex};
use gpui_kit::*;

use crate::settings::Appearance;

// Teal from the app icon (#14b8a6), lifted for dark and deepened for light so
// that text on it stays readable.
const ACCENT_DARK: u32 = 0x2dd4bf;
const ON_ACCENT_DARK: u32 = 0x042f2e;
const ACCENT_LIGHT: u32 = 0x0d9488;
const ON_ACCENT_LIGHT: u32 = 0xffffff;
/// The icon's second colour, for the header tile's gradient.
const ICON_BLUE: u32 = 0x3b82f6;

/// Applies the light/dark choice, then our accent on top of it. Every switch
/// reloads the stock palette, so the accent has to be laid on again each time.
pub fn apply_appearance(a: Appearance, window: &mut Window, cx: &mut App) {
    match a {
        Appearance::System => Theme::sync_system_appearance(Some(window), cx),
        Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
    // Inter, where installed, as in Sonora: GPUI draws the system UI font
    // (Adwaita Sans on GNOME/COSMIC) at one weight only, flattening headings.
    let inter = cx.text_system().all_font_names().iter().any(|f| f == "Inter");
    Theme::update(cx, |t| {
        if inter {
            t.font_family = "Inter".into();
        }
        let dark = t.is_dark();
        let accent: Hsla = rgb(if dark { ACCENT_DARK } else { ACCENT_LIGHT }).into();
        let on_accent: Hsla = rgb(if dark { ON_ACCENT_DARK } else { ON_ACCENT_LIGHT }).into();
        let hover = accent.opacity(0.85);
        let active = accent.opacity(0.75);
        t.primary = accent;
        t.primary_hover = hover;
        t.primary_active = active;
        t.primary_foreground = on_accent;
        t.button_primary = accent;
        t.button_primary_hover = hover;
        t.button_primary_active = active;
        t.button_primary_foreground = on_accent;
        t.ring = accent;
        t.progress_bar = accent;
        t.list_active = accent.opacity(0.12);
        t.list_active_border = accent;
        t.drag_border = accent;
        t.drop_target = accent.opacity(0.08);
        t.radius = px(8.);
        t.radius_lg = px(12.);
    });
}

/// The gradient behind the page header's tile, after the app icon.
pub fn tile_gradient(theme: &Theme) -> Background {
    let teal: Hsla = rgb(if theme.is_dark() { ACCENT_DARK } else { ACCENT_LIGHT }).into();
    linear_gradient(135., linear_color_stop(teal, 0.), linear_color_stop(rgb(ICON_BLUE), 1.))
}

pub fn icon(name: IconName) -> Icon {
    Icon::new(name)
}

/// A small uppercase label over a group, as in "NEARBY DEVICES".
pub fn section_label(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted_foreground)
        .child(text.into())
}

/// A rounded square holding an icon: the stand-in for Sonora's cover art.
pub fn icon_tile(name: IconName, size: Pixels, theme: &Theme) -> Div {
    h_flex()
        .flex_shrink_0()
        .size(size)
        .rounded(size * 0.22)
        .bg(theme.muted)
        .justify_center()
        .child(icon(name).size(size * 0.5).text_color(theme.foreground))
}

/// Secondary text.
pub fn muted(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div().text_color(theme.muted_foreground).child(text.into())
}

/// A small coloured dot for a status.
pub fn dot(color: Hsla) -> Div {
    div().flex_shrink_0().size(px(8.)).rounded_full().bg(color)
}

// ------------------------------------------------------------------- assets

// Only the icons we draw are embedded; the components' own come from the
// default set.
gpui_kit::assets::icon_assets!(Extra, [
    ArrowDown,
    ArrowUp,
    ArrowDownUp,
    Bluetooth,
    BluetoothOff,
    ClipboardPaste,
    Copy,
    ExternalLink,
    File,
    FileText,
    FolderOpen,
    Inbox,
    Laptop,
    Link,
    MonitorSmartphone,
    PanelRight,
    PanelRightClose,
    Plus,
    Radar,
    Send,
    Settings,
    ShieldCheck,
    Smartphone,
    Tablet,
    TriangleAlert,
    Upload,
    Wifi,
    X,
    Eye,
    EyeOff,
    Info,
    CircleCheck,
    CircleX,
    KeyRound,
]);

/// Our icons first, then the components' defaults.
#[derive(Clone, Copy, Default)]
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match Extra.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = Extra.list(path)?;
        all.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(all)
    }
}
