mod bridge;
mod autostart;
mod firewall;
mod instance;
mod notifier;
mod tray;
mod settings;
mod ui;

use gpui_kit::*;

pub fn log_dir() -> Option<std::path::PathBuf> {
    dirs::state_dir()
        .or_else(dirs::cache_dir)
        .map(|d| d.join("guickshare"))
}

/// Logs to stderr and to a daily-rotated file (last 5 days kept), so a failed
/// transfer can be diagnosed after the fact.
fn init_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};

    let filter = || {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,mdns_sd=warn".into())
    };
    let file = log_dir().and_then(|dir| {
        tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("guickshare")
            .filename_suffix("log")
            .max_log_files(5)
            .build(dir)
            .ok()
    });
    let (file_layer, guard) = match file {
        Some(appender) => {
            let (nb, guard) = tracing_appender::non_blocking(appender);
            (
                Some(fmt::layer().with_ansi(false).with_writer(nb).with_filter(filter())),
                Some(guard),
            )
        }
        None => (None, None),
    };
    tracing_subscriber::registry()
        .with(fmt::layer().with_filter(filter()))
        .with(file_layer)
        .init();
    guard
}

fn main() {
    let _log_guard = init_logging();

    // One instance per user: a second launch hands its files over and exits
    // before starting another engine.
    let files = instance::files_from_args();
    let handoffs = match instance::claim(&files) {
        instance::Launch::Secondary => return,
        instance::Launch::Primary(rx) => rx,
    };

    let settings = settings::Settings::load();
    rqs_lib::hdl::route::set_connection_preference(settings.connection.to_engine());
    let (engine, events) = bridge::start(bridge::EngineConfig {
        device_name: Some(settings.device_name.clone().unwrap_or_else(ui::hostname)),
        download_dir: settings.effective_download_dir(),
        visible: settings.visible,
        port: firewall::LAN_TCP_PORT,
    });

    gpui_kit::application().with_assets(ui::Assets).run(move |cx| {
        gpui_kit::init(cx);
        ui::bind_keys(cx);

        // App state outlives the window: with a tray, closing the window
        // keeps receiving in the background.
        let app = cx.new(|cx| ui::QuickShareApp::new(engine, events, settings, cx));
        cx.set_global(ui::AppState(app.clone()));
        let has_files = !files.is_empty();
        let tray = app.update(cx, |a, cx| {
            a.watch_handoffs(handoffs, cx);
            a.add_outgoing(files);
            a.has_tray()
        });
        // Started at login: stay in the tray. Without a tray there'd be no
        // way back to the app, so open the window anyway.
        if !(autostart::launched_in_background() && tray && !has_files) {
            ui::open_main_window(app, cx);
        }
    });
}
