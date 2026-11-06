//! Drawing the main window.
//!
//! ```text
//! ┌──────────┬───────────────────────────┬──────────────┐
//! │ sidebar  │ page (Send/Activity/      │ activity     │
//! │ nav      │       Settings)           │ (wide only)  │
//! │ this PC  │                           │              │
//! ├──────────┴───────────────────────────┴──────────────┤
//! │ status bar: a request, the running transfer, or idle│
//! └──────────────────────────────────────────────────────┘
//! ```
//!
//! The look is in [`super::style`].

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonRounded, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::Input;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Selectable, Sizable, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;

use super::style::{dot, icon, icon_tile, muted, section_label, tile_gradient};
use super::*;

const SIDEBAR_W: f32 = 232.;
const SIDEBAR_COMPACT_W: f32 = 64.;
const ASIDE_W: f32 = 340.;
/// Below this window width the sidebar shows icons only.
const COMPACT_BELOW: f32 = 760.;
/// From this window width up, activity sits in a panel beside the page.
const ASIDE_FROM: f32 = 1000.;

/// What fits in the window right now.
#[derive(Clone, Copy)]
struct Layout {
    compact: bool,
    /// The activity panel is showing.
    aside: bool,
    /// The window is wide enough for the panel (shown or not).
    room_for_aside: bool,
}

fn device_icon(t: Option<&DeviceType>) -> IconName {
    match t {
        Some(DeviceType::Phone) => IconName::Smartphone,
        Some(DeviceType::Tablet) => IconName::Tablet,
        Some(DeviceType::Laptop) => IconName::Laptop,
        _ => IconName::MonitorSmartphone,
    }
}

fn transfer_icon(t: &Transfer) -> IconName {
    device_icon(t.meta.as_ref().and_then(|m| m.source.as_ref()).map(|s| &s.device_type))
}

fn medium_icon(m: TransferMedium) -> IconName {
    match m {
        TransferMedium::Bluetooth => IconName::Bluetooth,
        _ => IconName::Wifi,
    }
}

fn medium_short(m: TransferMedium) -> &'static str {
    match m {
        TransferMedium::WifiLan => "Same Wi-Fi",
        TransferMedium::Bluetooth => "Bluetooth",
        TransferMedium::HostedHotspot => "Direct Wi-Fi",
        TransferMedium::PeerNetwork => "Phone's Wi-Fi",
    }
}

/// An incoming request waiting for Accept or Decline.
fn needs_you(t: &Transfer) -> bool {
    t.kind == TransferKind::Inbound && t.state == TransferState::WaitingForUserConsent
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Percent done, and "N MB/s · Ts left" when there's a rate to go on.
fn progress_of(t: &Transfer, m: &TransferMetadata) -> (f32, Option<String>) {
    let pct = (m.ack_bytes as f32 / m.total_bytes.max(1) as f32 * 100.0).clamp(0.0, 100.0);
    let rate = t.rate.filter(|r| r.bytes_per_sec > 0.0).map(|r| {
        let mut s = format!("{}/s", human_bytes(r.bytes_per_sec));
        // On Bluetooth the rate is a trickle until the switch to Wi-Fi; an
        // estimate from it ("5h left") would mislead.
        if m.medium != Some(TransferMedium::Bluetooth) {
            let remaining = m.total_bytes.saturating_sub(m.ack_bytes) as f64 / r.bytes_per_sec;
            s.push_str(&format!(" · {} left", human_duration(remaining)));
        }
        s
    });
    (pct, rate)
}

fn state_color(t: &Transfer, theme: &Theme) -> Hsla {
    match t.state {
        TransferState::Finished => theme.success,
        TransferState::Disconnected | TransferState::Rejected => theme.danger,
        _ => theme.muted_foreground,
    }
}

/// A settings group: an uppercase label over rounded rows with hairlines
/// between them.
fn settings_group(label: &'static str, rows: Vec<Div>, theme: &Theme) -> Div {
    let border = theme.border;
    v_flex().gap_2().child(section_label(label, theme)).child(
        v_flex()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .children(rows.into_iter().enumerate().map(move |(i, r)| r.when(i > 0, |r| r.border_t_1().border_color(border)))),
    )
}

/// A settings row: what it is on the left, its control on the right.
fn settings_row(title: &'static str, desc: Option<String>, control: impl IntoElement, theme: &Theme) -> Div {
    h_flex()
        .px_4()
        .py_3()
        .gap_4()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .when_some(desc, |d, desc| d.child(muted(desc, theme).text_xs())),
        )
        .child(div().flex_shrink_0().child(control))
}

/// A settings row whose control is too wide to sit beside its title.
fn settings_block(title: &'static str, desc: Option<&'static str>, theme: &Theme) -> Div {
    v_flex()
        .px_4()
        .py_3()
        .gap_2()
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
        .when_some(desc, |d, desc| d.child(muted(desc, theme).text_xs()))
}

impl Render for QuickShareApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_tray();
        let width = window.viewport_size().width;
        let room_for_aside = width >= px(ASIDE_FROM);
        let layout = Layout {
            compact: width < px(COMPACT_BELOW),
            aside: self.show_aside && room_for_aside && self.page != Page::Activity,
            room_for_aside,
        };
        let page = match self.page {
            Page::Send => self.render_send(layout, cx).into_any_element(),
            Page::Activity => self.render_activity_page(cx).into_any_element(),
            Page::Settings => {
                let input = self.ensure_name_input(window, cx);
                self.render_settings(input, cx).into_any_element()
            }
        };
        let theme = cx.theme().clone();

        v_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.quit()))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(layout, cx))
                    .child(
                        div()
                            .id("page")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            // Files dropped anywhere on the page are queued to send.
                            .drag_over::<ExternalPaths>(|s, _, _, cx| s.bg(cx.theme().drop_target))
                            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                                this.add_outgoing(paths.paths().iter().cloned());
                                this.navigate(Page::Send, cx);
                                cx.notify();
                            }))
                            .child(page),
                    )
                    .when(layout.aside, |d| d.child(self.render_aside(cx))),
            )
            .child(self.render_status_bar(cx))
    }
}

impl QuickShareApp {
    // ---------------------------------------------------------------- sidebar

    fn render_sidebar(&self, layout: Layout, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let compact = layout.compact;
        let waiting = self.transfers.iter().filter(|t| needs_you(t)).count();
        let running = self.transfers.iter().filter(|t| !t.is_done() && !needs_you(t)).count();
        let activity_badge = match (waiting, running) {
            (0, 0) => None,
            (0, n) => Some((n, false)),
            (n, _) => Some((n, true)),
        };

        v_flex()
            .h_full()
            .w(px(if compact { SIDEBAR_COMPACT_W } else { SIDEBAR_W }))
            .flex_shrink_0()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .px_3()
            .py_3()
            .gap_1()
            .child(
                h_flex()
                    .px_1()
                    .pb_4()
                    .gap_2()
                    .when(compact, |d| d.justify_center().px_0())
                    .child(
                        h_flex()
                            .size(px(28.))
                            .rounded(px(7.))
                            .bg(tile_gradient(&theme))
                            .justify_center()
                            .child(icon(IconName::Send).size(px(15.)).text_color(gpui_kit::white())),
                    )
                    .when(!compact, |d| d.child(div().font_weight(FontWeight::SEMIBOLD).child("GuickShare"))),
            )
            .child(self.nav_item(Page::Send, IconName::Send, "Send", None, compact, &theme, cx))
            .child(self.nav_item(Page::Activity, IconName::ArrowDownUp, "Activity", activity_badge, compact, &theme, cx))
            .child(self.nav_item(Page::Settings, IconName::Settings, "Settings", None, compact, &theme, cx))
            .child(div().flex_1())
            .child(self.render_this_pc(compact, &theme, cx))
    }

    #[allow(clippy::too_many_arguments)]
    fn nav_item(
        &self,
        page: Page,
        ic: IconName,
        label: &'static str,
        badge: Option<(usize, bool)>,
        compact: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.page == page;
        let hover_bg = theme.sidebar_accent.opacity(0.6);
        let hover_fg = theme.sidebar_foreground;
        let badge_el = |n: usize, urgent: bool| {
            let (bg, fg) = if urgent {
                (theme.primary, theme.primary_foreground)
            } else {
                (theme.muted, theme.muted_foreground)
            };
            h_flex()
                .min_w(px(18.))
                .h(px(18.))
                .px_1()
                .rounded_full()
                .bg(bg)
                .text_color(fg)
                .text_xs()
                .justify_center()
                .child(n.to_string())
        };

        h_flex()
            .id(label)
            .relative()
            .h(px(36.))
            .px_3()
            .gap_3()
            .rounded(theme.radius)
            .text_sm()
            .cursor_pointer()
            .text_color(if selected { theme.sidebar_accent_foreground } else { theme.muted_foreground })
            .when(selected, |d| d.bg(theme.sidebar_accent).font_weight(FontWeight::MEDIUM))
            .when(!selected, |d| d.hover(move |s| s.bg(hover_bg).text_color(hover_fg)))
            .when(compact, |d| d.justify_center().px_0())
            .child(icon(ic).size(px(18.)))
            .when(!compact, |d| d.child(div().flex_1().child(label)))
            .when_some(badge, |d, (n, urgent)| {
                if compact {
                    d.child(div().absolute().top(px(6.)).right(px(8.)).child(dot(if urgent {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    })))
                } else {
                    d.child(badge_el(n, urgent))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.navigate(page, cx);
                cx.notify();
            }))
    }

    /// Who we are and whether phones can see us, with the visibility switch.
    fn render_this_pc(&self, compact: bool, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let visible = self.settings.visible;
        if compact {
            return h_flex()
                .justify_center()
                .child(
                    Button::new("visible-compact")
                        .ghost()
                        .icon(icon(if visible { IconName::Eye } else { IconName::EyeOff }))
                        .tooltip(if visible { "Visible to nearby devices" } else { "Hidden from nearby devices" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_visible(!visible);
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        let name = self.settings.device_name.clone().unwrap_or_else(hostname);
        let (color, status) = match self.status {
            EngineStatus::Starting => (theme.warning, "Starting…".to_string()),
            EngineStatus::Running if visible => (theme.success, "Visible to nearby devices".into()),
            EngineStatus::Running => (theme.muted_foreground, "Hidden from nearby devices".into()),
            EngineStatus::Failed => (
                theme.danger,
                format!("Couldn't start: {}", self.status_detail.clone().unwrap_or_default()),
            ),
        };
        v_flex()
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.sidebar_border)
            .child(section_label("THIS PC", theme))
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(name))
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().pt(px(4.)).child(dot(color)))
                    .child(div().flex_1().min_w_0().child(status)),
            )
            .child(
                Switch::new("visible")
                    .label("Visible")
                    .checked(visible)
                    .on_change(cx.listener(|this, v: &bool, _, cx| {
                        this.set_visible(*v);
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    // ---------------------------------------------------------------- banners

    /// Things that need fixing or noticing, above the page.
    fn render_banners(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<Div> {
        let banner = |ic: IconName, color: Hsla, text: String| {
            h_flex()
                .p_3()
                .gap_3()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.35))
                .child(icon(ic).size(px(18.)).text_color(color))
                .child(div().flex_1().min_w_0().text_sm().child(text))
        };
        let mut out = Vec::new();

        if self.bluetooth == Some(BluetoothState::Off) {
            out.push(
                banner(
                    IconName::BluetoothOff,
                    theme.warning,
                    "Bluetooth is off. You can only share with devices on the same Wi-Fi network.".into(),
                )
                .child(
                    Button::new("bt-on")
                        .small()
                        .outline()
                        .label("Turn on")
                        .loading(self.bluetooth_busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.enable_bluetooth();
                            cx.notify();
                        })),
                ),
            );
        }

        if self.firewall != Firewall::None && !self.firewall_rules_current() {
            let row = banner(
                IconName::ShieldCheck,
                theme.warning,
                format!("{} is active and may block files sent to this PC.", self.firewall.name()),
            )
            .child(
                Button::new("fw-allow")
                    .small()
                    .primary()
                    .label("Allow Quick Share")
                    .loading(self.firewall_busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.allow_firewall(cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("fw-dismiss")
                    .ghost()
                    .small()
                    .label("Dismiss")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings.firewall_rule_added = true;
                        this.settings.firewall_rules_version = firewall::RULES_VERSION;
                        this.settings.save();
                        cx.notify();
                    })),
            );
            out.push(match self.firewall_msg.clone() {
                Some(m) => v_flex().gap_1().child(row).child(muted(m, theme).text_xs().px_3()),
                None => row,
            });
        }

        if !self.skipped_empty.is_empty() {
            out.push(
                banner(
                    IconName::Info,
                    theme.muted_foreground,
                    format!(
                        "Left out {}: it's empty, and phones refuse empty files.",
                        self.skipped_empty.join(", ")
                    ),
                )
                .child(
                    Button::new("dismiss-empty")
                        .ghost()
                        .small()
                        .label("OK")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.skipped_empty.clear();
                            cx.notify();
                        })),
                ),
            );
        }

        if self.nearby_hint {
            out.push(
                banner(
                    IconName::Radar,
                    theme.primary,
                    "A nearby device is trying to share. Turn on visibility to receive.".into(),
                )
                .child(
                    Button::new("make-visible")
                        .primary()
                        .small()
                        .label("Turn on")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_visible(true);
                            cx.notify();
                        })),
                ),
            );
        }

        (!out.is_empty()).then(|| v_flex().gap_2().children(out))
    }

    // ------------------------------------------------------------- send page

    fn render_send(&self, layout: Layout, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let n = self.outgoing.len();
        let total: u64 = self
            .outgoing
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        let (title, meta) = match n {
            0 => (
                "Share files".to_string(),
                "Drop files anywhere in this window, choose them, or paste with Ctrl+V.".to_string(),
            ),
            1 => (file_name(&self.outgoing[0]), format!("{} · pick a nearby device below", human_bytes(total as f64))),
            n => (format!("{n} files"), format!("{} · pick a nearby device below", human_bytes(total as f64))),
        };
        let tile = if layout.compact { 96. } else { 152. };

        let hero = h_flex()
            .gap_6()
            .items_end()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .size(px(tile))
                    .rounded(px(tile * 0.12))
                    .bg(tile_gradient(&theme))
                    .justify_center()
                    .child(icon(IconName::Send).size(px(tile * 0.38)).text_color(gpui_kit::white())),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(section_label("SEND", &theme))
                    .child(div().text_3xl().font_weight(FontWeight::BOLD).truncate().child(title))
                    .child(muted(meta, &theme).text_sm())
                    .child(
                        h_flex()
                            .mt_2()
                            .gap_2()
                            .child(
                                Button::new("choose")
                                    .primary()
                                    .rounded(ButtonRounded::Large)
                                    .icon(icon(IconName::Plus))
                                    .label(if n == 0 { "Choose files" } else { "Add files" })
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                            )
                            .child(
                                Button::new("paste")
                                    .outline()
                                    .rounded(ButtonRounded::Large)
                                    .icon(icon(IconName::ClipboardPaste))
                                    .tooltip("Paste files or text (Ctrl+V)")
                                    .on_click(cx.listener(|this, _, window, cx| this.paste(&Paste, window, cx))),
                            )
                            .when(n > 0, |d| {
                                d.child(
                                    Button::new("clear")
                                        .outline()
                                        .rounded(ButtonRounded::Large)
                                        .icon(icon(IconName::X))
                                        .tooltip("Clear the list")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_outgoing();
                                            cx.notify();
                                        })),
                                )
                            })
                            .when(layout.room_for_aside && !self.show_aside, |d| {
                                d.child(div().flex_1()).child(
                                    Button::new("show-aside")
                                        .ghost()
                                        .icon(icon(IconName::PanelRight))
                                        .tooltip("Show activity beside the page")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_aside = true;
                                            cx.notify();
                                        })),
                                )
                            }),
                    ),
            );

        let mut page = v_flex()
            .w_full()
            .max_w(px(920.))
            .px_8()
            .py_7()
            .gap_8()
            .when_some(self.render_banners(&theme, cx), |d, b| d.child(b))
            .child(hero);

        if n == 0 {
            page = page.child(
                v_flex()
                    .id("drop-hint")
                    .h(px(200.))
                    .rounded_xl()
                    .border_2()
                    .border_dashed()
                    .border_color(theme.border)
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted.opacity(0.3)))
                    .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx)))
                    .child(icon(IconName::Upload).size(px(28.)).text_color(theme.muted_foreground))
                    .child(div().font_weight(FontWeight::MEDIUM).child("Drop files to send"))
                    .child(
                        muted("Phones nearby can also send to this PC while it's visible.", &theme)
                            .text_sm()
                            .text_center()
                            .px_4(),
                    ),
            );
            return page;
        }

        page.child(self.render_file_table(&theme, cx)).child(self.render_nearby(&theme, cx))
    }

    fn render_file_table(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let border = theme.border;
        let hover = theme.table_hover;
        let head = h_flex()
            .h(px(36.))
            .px_4()
            .gap_4()
            .text_xs()
            .text_color(theme.table_head_foreground)
            .bg(theme.table_head)
            .child(div().w(px(24.)).child("#"))
            .child(div().flex_1().child("Name"))
            .child(div().w(px(80.)).flex().justify_end().child("Size"))
            .child(div().w(px(24.)));
        let rows = self.outgoing.iter().enumerate().map(|(i, p)| {
            let size = std::fs::metadata(p).map(|m| human_bytes(m.len() as f64)).unwrap_or_default();
            h_flex()
                .id(("file", i))
                .h(px(44.))
                .px_4()
                .gap_4()
                .text_sm()
                .border_t_1()
                .border_color(border)
                .hover(move |s| s.bg(hover))
                .child(muted((i + 1).to_string(), theme).w(px(24.)))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(icon(IconName::File).size(px(16.)).text_color(theme.muted_foreground))
                        .child(div().min_w_0().truncate().child(file_name(p))),
                )
                .child(muted(size, theme).w(px(80.)).flex().justify_end())
                .child(
                    Button::new(("remove-file", i))
                        .ghost()
                        .xsmall()
                        .icon(icon(IconName::X))
                        .tooltip("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_outgoing(i);
                            cx.notify();
                        })),
                )
        });
        v_flex()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .child(head)
            .children(rows.collect::<Vec<_>>())
    }

    fn render_nearby(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let devices = self.visible_devices();
        let hover = theme.list_hover;
        let mut list = v_flex().gap_1();
        if devices.is_empty() {
            list = list.child(
                h_flex()
                    .p_4()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .child(icon(IconName::Radar).size(px(20.)).text_color(theme.muted_foreground))
                    .child(
                        muted(
                            "Open Quick Share on your phone (or pull down Quick Settings → Quick Share) and keep the screen on.",
                            theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .text_sm(),
                    ),
            );
        }
        for ei in devices {
            let id = ei.id.clone();
            let id_btn = id.clone();
            let connecting = self.connecting_id.as_deref() == Some(id.as_str());
            let busy = self.connecting_id.is_some();
            let how = match (ei.ble_addr.is_some(), ei.name.is_some()) {
                (true, _) => "Bluetooth",
                (false, true) => "On this network",
                (false, false) => "On this network · name appears once connected",
            };
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("dev-{id}")))
                    .p_2()
                    .pr_3()
                    .gap_3()
                    .rounded_lg()
                    .when(connecting, |d| d.bg(theme.list_active))
                    .when(!busy, |d| {
                        d.cursor_pointer().hover(move |s| s.bg(hover)).on_click(cx.listener(move |this, _, _, cx| {
                            this.send_to(&id);
                            cx.notify();
                        }))
                    })
                    .child(icon_tile(device_icon(ei.rtype.as_ref()), px(44.), theme))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::MEDIUM).truncate().child(endpoint_label(ei)))
                            .child(muted(how, theme).text_xs()),
                    )
                    .child(if connecting {
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(Spinner::new().small())
                            .child("Connecting…")
                            .into_any_element()
                    } else {
                        Button::new(SharedString::from(format!("send-{id_btn}")))
                            .primary()
                            .small()
                            .rounded(ButtonRounded::Large)
                            .icon(icon(IconName::Send))
                            .label("Send")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send_to(&id_btn);
                                cx.notify();
                            }))
                            .into_any_element()
                    }),
            );
        }
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .child(div().text_xl().font_weight(FontWeight::BOLD).child("Nearby devices"))
                    .child(Spinner::new().small().color(theme.muted_foreground))
                    .child(muted("Looking…", theme).text_sm()),
            )
            .child(list)
    }

    // --------------------------------------------------------------- activity

    fn render_aside(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let any_done = self.transfers.iter().any(|t| t.is_done());
        v_flex()
            .w(px(ASIDE_W))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .h(px(48.))
                    .flex_shrink_0()
                    .px_4()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(section_label("ACTIVITY", &theme).flex_1())
                    .when(any_done, |d| d.child(self.clear_finished_button(cx)))
                    .child(
                        Button::new("hide-aside")
                            .ghost()
                            .small()
                            .icon(icon(IconName::PanelRightClose))
                            .tooltip("Hide this panel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_aside = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("aside-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.render_activity_list(&theme, cx).p_4()),
            )
    }

    fn render_activity_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let any_done = self.transfers.iter().any(|t| t.is_done());
        v_flex()
            .w_full()
            .max_w(px(760.))
            .px_8()
            .py_7()
            .gap_6()
            .when_some(self.render_banners(&theme, cx), |d, b| d.child(b))
            .child(
                h_flex()
                    .child(div().flex_1().text_3xl().font_weight(FontWeight::BOLD).child("Activity"))
                    .when(any_done, |d| d.child(self.clear_finished_button(cx))),
            )
            .child(self.render_activity_list(&theme, cx))
    }

    fn clear_finished_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("clear-done").ghost().xsmall().label("Clear finished").on_click(cx.listener(|this, _, _, cx| {
            this.transfers.retain(|t| !t.is_done());
            cx.notify();
        }))
    }

    /// Requests first, then what's running, then what's finished; newest
    /// first within each.
    fn render_activity_list(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        if self.transfers.is_empty() {
            return v_flex()
                .py_10()
                .gap_2()
                .items_center()
                .child(icon(IconName::ArrowDownUp).size(px(28.)).text_color(theme.muted_foreground))
                .child(div().font_weight(FontWeight::MEDIUM).child("No transfers yet"))
                .child(muted("Files you send or receive show up here.", theme).text_sm().text_center());
        }
        type Group = (&'static str, fn(&Transfer) -> bool);
        let groups: [Group; 3] = [
            ("NEEDS YOU", needs_you),
            ("IN PROGRESS", |t| !t.is_done() && !needs_you(t)),
            ("RECENT", |t| t.is_done()),
        ];
        let mut out = v_flex().gap_6();
        for (label, belongs) in groups {
            let items: Vec<_> = self
                .transfers
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, t)| belongs(t))
                .map(|(i, t)| self.render_transfer(i, t, theme, cx).into_any_element())
                .collect();
            if !items.is_empty() {
                out = out.child(v_flex().gap_2().child(section_label(label, theme)).children(items));
            }
        }
        out
    }

    fn render_transfer(&self, ix: usize, t: &Transfer, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let id = t.id.clone();
        let inbound = t.kind == TransferKind::Inbound;
        let meta = t.meta.as_ref();
        let needs = needs_you(t);

        let summary = meta.and_then(payload_summary);
        let mut card = v_flex()
            .p_3()
            .gap_2()
            .rounded_lg()
            .when(needs, |d| d.border_1().border_color(theme.primary).bg(theme.list_active))
            .when(!needs && !t.is_done(), |d| d.bg(theme.muted.opacity(0.35)))
            .child(
                h_flex()
                    .gap_3()
                    .child(icon_tile(transfer_icon(t), px(40.), theme))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        icon(if inbound { IconName::ArrowDown } else { IconName::ArrowUp })
                                            .size(px(13.))
                                            .text_color(theme.muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .truncate()
                                            .child(t.peer_name()),
                                    ),
                            )
                            .when_some(summary, |d, s| d.child(muted(s, theme).text_xs().truncate())),
                    ),
            )
            .child(div().text_xs().text_color(state_color(t, theme)).child(state_label(t)));

        if let Some(note) = link_note(t) {
            let m = meta.and_then(|m| m.medium);
            card = card.child(
                h_flex()
                    .gap_1p5()
                    .items_start()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when_some(m, |d, m| d.child(div().pt(px(1.)).child(icon(medium_icon(m)).size(px(13.)))))
                    .child(div().flex_1().min_w_0().child(note)),
            );
        }

        // Why this link: explain the routing choice and offer to change it.
        if let Some(rn) = meta.and_then(|m| m.route_note)
            && t.is_active()
        {
            card = card.child(
                v_flex()
                    .gap_1()
                    .child(muted(route_note_text(rn), theme).text_xs())
                    .child(
                        h_flex()
                            .gap_1()
                            .when(rn == RouteNote::NetworkBlockedBefore, |d| {
                                d.child(
                                    Button::new(SharedString::from(format!("route-forget-{ix}")))
                                        .ghost()
                                        .xsmall()
                                        .label("Try same Wi-Fi next time")
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            rqs_lib::hdl::route::forget_blocking_networks();
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!("route-change-{ix}")))
                                    .ghost()
                                    .xsmall()
                                    .label("Change")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.navigate(Page::Settings, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        // PIN: both sides must show the same code.
        if let Some(pin) = meta.and_then(|m| m.pin_code.clone())
            && !t.is_done()
            && !t.is_active()
        {
            card = card.child(
                h_flex()
                    .gap_2()
                    .child(icon(IconName::KeyRound).size(px(14.)).text_color(theme.muted_foreground))
                    .child(div().text_lg().font_weight(FontWeight::BOLD).child(pin))
                    .child(muted("make sure it matches the other device", theme).text_xs()),
            );
        }

        if let Some(m) = meta
            && t.is_active()
            && m.total_bytes > 0
        {
            let (pct, rate) = progress_of(t, m);
            let mut detail = format!("{} of {}", human_bytes(m.ack_bytes as f64), human_bytes(m.total_bytes as f64));
            if let Some(r) = rate {
                detail.push_str(&format!(" · {r}"));
            }
            card = card
                .child(Progress::new(SharedString::from(format!("progress-{ix}"))).value(pct))
                .child(muted(detail, theme).text_xs());
        }

        let mut actions: Vec<AnyElement> = Vec::new();
        if needs {
            let trust = t.trust_sender;
            let (id_a, id_d, id_t) = (id.clone(), id.clone(), id.clone());
            card = card.child(
                Checkbox::new(SharedString::from(format!("trust-{ix}")))
                    .label("Always accept from this device")
                    .checked(trust)
                    .on_click(cx.listener(move |this, v: &bool, _, cx| {
                        if let Some(t) = this.transfers.iter_mut().find(|t| t.id == id_t) {
                            t.trust_sender = *v;
                        }
                        cx.notify();
                    })),
            );
            actions.push(
                Button::new(SharedString::from(format!("decline-{ix}")))
                    .outline()
                    .rounded(ButtonRounded::Large)
                    .label("Decline")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.respond(&id_d, false);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            actions.push(
                Button::new(SharedString::from(format!("accept-{ix}")))
                    .primary()
                    .rounded(ButtonRounded::Large)
                    .label("Accept")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.respond(&id_a, true);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        } else if !t.is_done() && t.state != TransferState::Initial {
            actions.push(self.cancel_button(&format!("cancel-{ix}"), &id, false, cx).into_any_element());
        } else if t.state == TransferState::Finished
            && inbound
            && let Some(m) = meta
        {
            let small = |id: String, ic: IconName, label: &'static str| {
                Button::new(SharedString::from(id)).outline().small().icon(icon(ic)).label(label)
            };
            match &m.payload {
                Some(TransferPayload::Files(_)) => {
                    if let Some(first) = m.saved_paths.as_ref().and_then(|p| p.first()).cloned() {
                        if m.saved_paths.as_ref().is_some_and(|p| p.len() == 1) {
                            let f = PathBuf::from(&first);
                            actions.push(
                                small(format!("open-{ix}"), IconName::ExternalLink, "Open")
                                    .on_click(move |_, _, cx| cx.open_with_system(&f))
                                    .into_any_element(),
                            );
                        }
                        let f = PathBuf::from(first);
                        actions.push(
                            small(format!("reveal-{ix}"), IconName::FolderOpen, "Show in folder")
                                .on_click(move |_, _, cx| cx.reveal_path(&f))
                                .into_any_element(),
                        );
                    } else if let Some(dir) = m.destination.clone() {
                        let d = PathBuf::from(dir);
                        actions.push(
                            small(format!("folder-{ix}"), IconName::FolderOpen, "Open folder")
                                .on_click(move |_, _, cx| cx.open_with_system(&d))
                                .into_any_element(),
                        );
                    }
                }
                Some(TransferPayload::Text(s)) | Some(TransferPayload::Url(s)) => {
                    card = card.child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(theme.muted)
                            .text_sm()
                            .child(s.chars().take(500).collect::<String>()),
                    );
                    let text = s.clone();
                    actions.push(
                        small(format!("copy-{ix}"), IconName::Copy, "Copy")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())))
                            .into_any_element(),
                    );
                    if matches!(m.payload, Some(TransferPayload::Url(_))) {
                        let url = s.clone();
                        actions.push(
                            small(format!("openurl-{ix}"), IconName::Link, "Open link")
                                .on_click(move |_, _, cx| cx.open_url(&url))
                                .into_any_element(),
                        );
                    }
                }
                Some(TransferPayload::Wifi { ssid, password, .. }) => {
                    card = card.child(div().text_sm().child(format!("Network: {ssid}")));
                    let pw = password.clone();
                    actions.push(
                        small(format!("copypw-{ix}"), IconName::Copy, "Copy password")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(pw.clone())))
                            .into_any_element(),
                    );
                }
                None => {}
            }
        }

        if !actions.is_empty() {
            card = card.child(h_flex().gap_2().flex_wrap().justify_end().children(actions));
        }
        card
    }

    fn cancel_button(&self, el_id: &str, id: &str, icon_only: bool, cx: &mut Context<Self>) -> Button {
        let id = id.to_string();
        let b = Button::new(SharedString::from(el_id.to_string()));
        let b = if icon_only {
            b.ghost().icon(icon(IconName::X)).tooltip("Cancel")
        } else {
            b.outline().small().label("Cancel")
        };
        b.on_click(cx.listener(move |this, _, _, cx| {
            this.engine.send(Command::Action { id: id.clone(), action: TransferAction::TransferCancel });
            cx.notify();
        }))
    }

    // ------------------------------------------------------------- status bar

    /// The strip along the bottom: a request waiting for an answer, else the
    /// running transfer, else whether we're ready to receive.
    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let bar = h_flex()
            .h(px(68.))
            .flex_shrink_0()
            .px_4()
            .gap_6()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar);
        let who = |tile: AnyElement, title: String, subtitle: Option<String>| {
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_3()
                .child(tile)
                .child(
                    v_flex()
                        .min_w_0()
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(title))
                        .when_some(subtitle, |d, s| d.child(muted(s, &theme).text_xs().truncate())),
                )
        };
        let newest = |f: fn(&Transfer) -> bool| self.transfers.iter().enumerate().rev().find(|(_, t)| f(t));

        if let Some((ix, t)) = newest(needs_you) {
            let summary = t.meta.as_ref().and_then(payload_summary);
            let pin = t.meta.as_ref().and_then(|m| m.pin_code.clone());
            let (id_a, id_d) = (t.id.clone(), t.id.clone());
            return bar
                .child(who(
                    icon_tile(transfer_icon(t), px(44.), &theme).into_any_element(),
                    format!("{} wants to share", t.peer_name()),
                    summary,
                ))
                .when_some(pin, |d, pin| {
                    d.child(
                        h_flex()
                            .gap_2()
                            .child(muted("PIN", &theme).text_xs())
                            .child(div().text_lg().font_weight(FontWeight::BOLD).child(pin)),
                    )
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(SharedString::from(format!("bar-decline-{ix}")))
                                .outline()
                                .rounded(ButtonRounded::Large)
                                .label("Decline")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.respond(&id_d, false);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("bar-accept-{ix}")))
                                .primary()
                                .rounded(ButtonRounded::Large)
                                .label("Accept")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.respond(&id_a, true);
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element();
        }

        if let Some((ix, t)) = newest(|t| !t.is_done()) {
            let inbound = t.kind == TransferKind::Inbound;
            let meta = t.meta.as_ref();
            let title = format!("{} {}", if inbound { "From" } else { "To" }, t.peer_name());
            let summary = meta.and_then(payload_summary);
            let mut bar = bar.child(who(icon_tile(transfer_icon(t), px(44.), &theme).into_any_element(), title, summary));
            match meta.filter(|m| t.is_active() && m.total_bytes > 0) {
                Some(m) => {
                    let (pct, rate) = progress_of(t, m);
                    let headline = match rate {
                        Some(r) => format!("{} · {r}", state_label(t)),
                        None => state_label(t),
                    };
                    bar = bar.child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(muted(headline, &theme).text_xs().text_center().truncate())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(human_bytes(m.ack_bytes as f64))
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Progress::new(SharedString::from(format!("bar-progress-{ix}"))).value(pct)),
                                    )
                                    .child(human_bytes(m.total_bytes as f64)),
                            ),
                    );
                }
                None => {
                    bar = bar.child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .justify_center()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(Spinner::new().small())
                            .child(div().truncate().child(state_label(t))),
                    );
                }
            }
            let medium = meta.and_then(|m| m.medium);
            return bar
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .justify_end()
                        .when_some(medium, |d, m| {
                            d.child(
                                h_flex()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(icon(medium_icon(m)).size(px(14.)))
                                    .child(medium_short(m)),
                            )
                        })
                        .when(t.state != TransferState::Initial, |d| {
                            d.child(self.cancel_button(&format!("bar-cancel-{ix}"), &t.id, true, cx))
                        }),
                )
                .into_any_element();
        }

        // Idle.
        let name = self.settings.device_name.clone().unwrap_or_else(hostname);
        let (color, title, subtitle) = match self.status {
            EngineStatus::Starting => (theme.warning, "Starting…".to_string(), None),
            EngineStatus::Running if self.settings.visible => {
                (theme.success, "Ready to receive".into(), Some(format!("Visible to nearby devices as “{name}”")))
            }
            EngineStatus::Running => (
                theme.muted_foreground,
                "Hidden".into(),
                Some("Nearby devices can't see this PC. Turn on Visible to receive.".into()),
            ),
            EngineStatus::Failed => (theme.danger, "Couldn't start".into(), self.status_detail.clone()),
        };
        let (bt_icon, bt_text) = match &self.bluetooth {
            None => (IconName::Bluetooth, "Checking Bluetooth…"),
            Some(BluetoothState::On) => (IconName::Bluetooth, "Bluetooth on"),
            Some(BluetoothState::Off) => (IconName::BluetoothOff, "Bluetooth off"),
            Some(BluetoothState::NoAdapter) => (IconName::BluetoothOff, "No Bluetooth"),
            Some(BluetoothState::Unavailable(_)) => (IconName::BluetoothOff, "Bluetooth unavailable"),
        };
        bar.child(who(
            h_flex().size(px(44.)).justify_center().child(dot(color).size(px(10.))).into_any_element(),
            title,
            subtitle,
        ))
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(icon(bt_icon).size(px(14.)))
                .child(bt_text),
        )
        .into_any_element()
    }

    // --------------------------------------------------------------- settings

    fn render_settings(&self, name_input: Entity<InputState>, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let download_dir = self.settings.effective_download_dir();

        let appearance = ButtonGroup::new("appearance")
            .small()
            .outline()
            .child(Button::new("appearance-system").label("System").selected(self.settings.appearance == Appearance::System))
            .child(Button::new("appearance-light").label("Light").selected(self.settings.appearance == Appearance::Light))
            .child(Button::new("appearance-dark").label("Dark").selected(self.settings.appearance == Appearance::Dark))
            .on_click(cx.listener(|this, clicked: &Vec<usize>, window, cx| {
                let Some(&i) = clicked.first() else { return };
                let value = [Appearance::System, Appearance::Light, Appearance::Dark][i.min(2)];
                this.settings.appearance = value;
                this.settings.save();
                apply_appearance(value, window, cx);
                cx.notify();
            }));

        const CONNECTIONS: [(Connection, &str); 4] = [
            (Connection::Automatic, "Automatic"),
            (Connection::Bluetooth, "Bluetooth only"),
            (Connection::SameWifi, "Same Wi-Fi network"),
            (Connection::DirectWifi, "Direct Wi-Fi"),
        ];
        let connection = ButtonGroup::new("connection")
            .small()
            .outline()
            .children(CONNECTIONS.iter().enumerate().map(|(i, (value, label))| {
                Button::new(("conn", i)).label(*label).selected(self.settings.connection == *value)
            }))
            .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                let Some(&i) = clicked.first() else { return };
                let value = CONNECTIONS[i.min(3)].0;
                this.settings.connection = value;
                this.settings.save();
                rqs_lib::hdl::route::set_connection_preference(value.to_engine());
                cx.notify();
            }));
        let connection_desc = match self.settings.connection {
            Connection::Automatic => {
                "Bluetooth for small files, your shared Wi-Fi when it works, otherwise a direct Wi-Fi link."
            }
            Connection::Bluetooth => {
                "Never switches to Wi-Fi. Your PC stays online, but it's slow: about 25 KB/s (2 MB takes over a minute)."
            }
            Connection::SameWifi => {
                "Only your shared Wi-Fi network. If phone and PC can't reach each other on it, the transfer stays on Bluetooth."
            }
            Connection::DirectWifi => {
                "Always a direct phone-to-PC Wi-Fi link, even on a shared network. Your PC leaves its Wi-Fi during the transfer."
            }
        };
        let blocked = rqs_lib::hdl::route::blocking_networks();
        let connection_block = settings_block(
            "How to connect",
            Some("For transfers without a shared network, or that start over Bluetooth."),
            &theme,
        )
        .child(div().pt_1().child(connection))
        .child(muted(connection_desc, &theme).text_xs())
        .when(!blocked.is_empty(), |d| {
            d.child(
                h_flex()
                    .gap_2()
                    .child(
                        muted(
                            format!(
                                "Skipping the shared Wi-Fi on {} for now: it blocked phone-to-PC connections twice in the last 30 minutes.",
                                blocked.join(", ")
                            ),
                            &theme,
                        )
                        .flex_1()
                        .text_xs(),
                    )
                    .child(
                        Button::new("forget-blocked")
                            .ghost()
                            .small()
                            .label("Forget")
                            .on_click(cx.listener(|_, _, _, cx| {
                                rqs_lib::hdl::route::forget_blocking_networks();
                                cx.notify();
                            })),
                    ),
            )
        });

        let no_tray = self.tray.is_none();
        let background = vec![
            settings_row(
                "Start at login",
                Some("Opens in the tray when you log in.".into()),
                Switch::new("start-at-login").checked(crate::autostart::is_enabled()).disabled(no_tray).on_change(
                    cx.listener(|_, v: &bool, _, cx| {
                        if let Err(e) = crate::autostart::set_enabled(*v) {
                            tracing::warn!("autostart: {e}");
                        }
                        cx.notify();
                    }),
                ),
                &theme,
            ),
            settings_row(
                "Keep running when closed",
                Some(
                    if no_tray {
                        "No system tray is available, so closing the window quits GuickShare."
                    } else {
                        "Keep receiving after the window is closed. Open or quit GuickShare from its tray icon."
                    }
                    .into(),
                ),
                Switch::new("background-on-close").checked(self.runs_in_background()).disabled(no_tray).on_change(
                    cx.listener(|this, v: &bool, _, cx| {
                        this.settings.background_on_close = *v;
                        this.settings.save();
                        this.apply_quit_mode(cx);
                        cx.notify();
                    }),
                ),
                &theme,
            ),
        ];

        let mut trusted = vec![
            settings_block(
                "Accepted without asking",
                Some("Transfers up to 1 GB from these devices. Matching is by device name, which anyone can copy, so larger transfers still ask."),
                &theme,
            )
            .when(self.settings.trusted_devices.is_empty(), |d| {
                d.child(muted("None yet. Tick “Always accept” on an incoming request to add one.", &theme).text_sm())
            }),
        ];
        for (i, name) in self.settings.trusted_devices.iter().enumerate() {
            let n = name.clone();
            trusted.push(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_3()
                    .child(icon(IconName::Smartphone).size(px(16.)).text_color(theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(name.clone()))
                    .child(
                        Button::new(SharedString::from(format!("untrust-{i}")))
                            .ghost()
                            .small()
                            .label("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.trusted_devices.retain(|x| x != &n);
                                this.settings.save();
                                cx.notify();
                            })),
                    ),
            );
        }

        v_flex()
            .w_full()
            .max_w(px(760.))
            .px_8()
            .py_7()
            .gap_8()
            .child(div().text_3xl().font_weight(FontWeight::BOLD).child("Settings"))
            .child(settings_group(
                "GENERAL",
                vec![
                    settings_row(
                        "Device name",
                        Some("How this PC appears on phones. Applied when you leave Settings (sharing restarts).".into()),
                        div().w(px(240.)).child(Input::new(&name_input)),
                        &theme,
                    ),
                    settings_row(
                        "Save received files to",
                        Some(download_dir.display().to_string()),
                        Button::new("pick-dir")
                            .outline()
                            .small()
                            .icon(icon(IconName::FolderOpen))
                            .label("Change…")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_download_dir(cx))),
                        &theme,
                    ),
                    settings_row("Appearance", None, appearance, &theme),
                ],
                &theme,
            ))
            .child(settings_group("CONNECTION", vec![connection_block], &theme))
            .child(settings_group("BACKGROUND", background, &theme))
            .child(settings_group("TRUSTED DEVICES", trusted, &theme))
            .child(self.render_connectivity(&theme, cx))
            .child(settings_group(
                "ABOUT",
                vec![settings_block(
                    "Wi-Fi during transfers",
                    Some("Sending over Bluetooth or without a shared Wi-Fi network uses NetworkManager to join or host a temporary hotspot; your PC's Wi-Fi may briefly disconnect."),
                    &theme,
                )],
                &theme,
            ))
    }

    fn render_connectivity(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let bt = match &self.bluetooth {
            None => "Checking…".to_string(),
            Some(BluetoothState::On) => "On: phones can find this PC without a shared network".into(),
            Some(BluetoothState::Off) => "Off: same-network transfers only".into(),
            Some(BluetoothState::NoAdapter) => "No Bluetooth adapter found".into(),
            Some(BluetoothState::Unavailable(e)) => format!("Unavailable ({e})"),
        };
        let port = if self.lan_port == 0 {
            "Not listening".to_string()
        } else if self.lan_port == firewall::LAN_TCP_PORT as u32 {
            format!("TCP {}", self.lan_port)
        } else {
            format!(
                "TCP {} (port {} was busy, so firewall rules won't match)",
                self.lan_port,
                firewall::LAN_TCP_PORT
            )
        };
        let mut fw_desc = match self.firewall {
            Firewall::None => "None detected".into(),
            fw if self.firewall_rules_current() => format!("{} (rule added)", fw.name()),
            fw => format!("{} (Quick Share ports may be blocked)", fw.name()),
        };
        if let Some(m) = &self.firewall_msg {
            fw_desc.push_str(&format!(". {m}"));
        }
        let fw_button = (self.firewall != Firewall::None).then(|| {
            Button::new("fw-allow-settings")
                .outline()
                .small()
                .label(format!("Allow ports {} and {}", firewall::LAN_TCP_PORT, firewall::HOTSPOT_TCP_PORT))
                .loading(self.firewall_busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.allow_firewall(cx);
                    cx.notify();
                }))
        });

        settings_group(
            "CONNECTIVITY",
            vec![
                settings_row("Bluetooth", Some(bt), div(), theme),
                settings_row("Listening on", Some(port), div(), theme),
                settings_row("Firewall", Some(fw_desc), div().children(fw_button), theme),
                settings_row(
                    "Logs",
                    Some("Useful when reporting a problem.".into()),
                    Button::new("open-logs").outline().small().icon(icon(IconName::FolderOpen)).label("Open log folder").on_click(
                        |_, _, cx| {
                            if let Some(dir) = crate::log_dir() {
                                let _ = std::fs::create_dir_all(&dir);
                                cx.open_with_system(&dir);
                            }
                        },
                    ),
                    theme,
                ),
            ],
            theme,
        )
    }
}
