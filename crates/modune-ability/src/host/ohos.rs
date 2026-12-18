//! OpenHarmony lifecycle, sandbox persistence and native egui hosting.

use super::logging;
use openharmony_ability::OpenHarmonyApp;
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::SystemTime,
};

const ICON_PNG: &[u8] = include_bytes!("../../../../branding/modune-128.png");

struct OhosLogger(logging::AppLogger);

impl log::Log for OhosLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        self.0.log(record);
        let thread = std::thread::current();
        let line = logging::format_line(
            &logging::timestamp(SystemTime::now()),
            record.level(),
            thread.name().unwrap_or("?"),
            record.target(),
            &record.args().to_string(),
        );
        let message = line.trim_end_matches('\n').replace('\0', "");
        match record.level() {
            log::Level::Error => ohos_hilog_binding::error(message),
            log::Level::Warn => ohos_hilog_binding::warn(message),
            log::Level::Info => ohos_hilog_binding::info(message),
            log::Level::Debug | log::Level::Trace => ohos_hilog_binding::debug(message),
        }
    }

    fn flush(&self) {
        self.0.flush();
    }
}

fn install_logger() -> Option<&'static logging::AppLogger> {
    static LOGGER: OnceLock<OhosLogger> = OnceLock::new();
    let spec = std::env::var("RUST_LOG").ok().filter(|spec| !spec.trim().is_empty());
    let filter = logging::Filter::parse(spec.as_deref().unwrap_or(logging::DEFAULT_FILTER));
    let max = filter.max();
    let logger = LOGGER.get_or_init(|| OhosLogger(logging::AppLogger::new(filter, true)));
    log::set_logger(logger).ok()?;
    log::set_max_level(max);
    Some(&logger.0)
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let trace = std::backtrace::Backtrace::capture();
        let report = if trace.status() == std::backtrace::BacktraceStatus::Captured {
            format!("internal error: {info}\n{trace}")
        } else {
            format!("internal error: {info}")
        };
        if log::log_enabled!(log::Level::Error) {
            log::error!("{report}");
        } else {
            let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("modune: {report}\n"));
        }
    }));
}

pub(super) fn start(ability: OpenHarmonyApp) -> Result<(), String> {
    let logger = install_logger();
    install_panic_hook();
    let directory = ability
        .pref_path()
        .or_else(|| ability.base_path())
        .map(PathBuf::from)
        .ok_or("Ability did not provide an application data directory")?;
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("Cannot create application data directory {}: {error}", directory.display()))?;
    if let Some(logger) = logger {
        match logger.attach_dir(&directory.join("logs")) {
            Ok(path) => log::info!("Modune {}, log file {}", env!("CARGO_PKG_VERSION"), path.display()),
            Err(error) => log::warn!("Cannot open session log: {error}"),
        }
    }
    let icon = eframe::icon_data::from_png_bytes(ICON_PNG).map_err(|error| format!("Cannot decode the Modune icon: {error}"))?;
    // Subscribe before surface creation so launch Wants (a file opened with Modune) reach the first frame.
    let events = winit::platform::ohos::events::subscribe();

    // Settings::save writes to Settings::path(). Pin it in-process to the same application data
    // directory the session uses so saves never fall back to a sandboxed user config dir with EPERM.
    craft_anything_engine::settings::set_config_dir(Some(directory.clone()));
    let mut session = craft_anything_engine::Session::isolated(&directory);
    let plugins = craft_anything_engine::plugins::install(&mut session);
    let mut layer_tools = craft_anything_ai::tools();
    layer_tools.extend(craft_anything_setup::tools::specs());
    let engine = craft_anything_engine::Engine::shared_with(session, layer_tools, plugins);
    let hub = Arc::new(craft_anything_ai::AiHub::new(engine.clone()));

    let mut options = eframe::NativeOptions {
        openharmony_app: Some(ability),
        viewport: egui::ViewportBuilder::default()
            .with_title("Modune")
            .with_app_id("com.richerfu.modune")
            .with_icon(icon)
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([760.0, 480.0])
            .with_drag_and_drop(true),
        persistence_path: Some(directory.join("ui.ron")),
        system_font_fallback: false,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    zaoyu_ohos_common::gpu::configure_native_options(&mut options);
    eframe::run_native(
        "Modune",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_embed_viewports(true);
            craft_anything_ui_egui::CraftApp::setup_context(&cc.egui_ctx);
            let mut app = craft_anything_ui_egui::CraftApp::new(engine, hub);
            app.branding = Some(craft_anything_ui_egui::Branding {
                name: "Modune",
                icon_png: ICON_PNG,
                attribution: "Modune · 造隅。Based on Craft Anything, copyright the original contributors. MIT OR Apache-2.0; see packaged licenses.",
            });
            app.load_prefs(cc.storage);
            log::info!("Modune OpenHarmony workbench ready");
            let (opening, opened) = std::sync::mpsc::channel();
            Ok(Box::new(HostApp { app, events, opening, opened }))
        }),
    )
    .map_err(|error| error.to_string())
}

/// The upstream app plus the platform events the host handles for it.
struct HostApp {
    app: craft_anything_ui_egui::CraftApp,
    events: std::sync::mpsc::Receiver<winit::platform::ohos::events::PlatformEvent>,
    /// Hands a Want's path from the worker that persisted its read grant to the UI thread.
    opening: std::sync::mpsc::Sender<PathBuf>,
    opened: std::sync::mpsc::Receiver<PathBuf>,
}

impl HostApp {
    /// Open a file Modune was started with from another app's "open with".
    fn open_wants(&mut self, ctx: &egui::Context) {
        for event in self.events.try_iter() {
            if let winit::platform::ohos::events::PlatformEvent::Want { uri, .. } = event
                && !uri.is_empty()
            {
                // A file URI is a permission grant, not only a path: persist and activate the read
                // grant before opening it, as the file picker opening does. The file share call
                // belongs on a worker, so the path comes back to the UI thread through `opened`.
                let opening = self.opening.clone();
                let ctx = ctx.clone();
                winit::platform::ohos::task::spawn(async move {
                    match winit::platform::ohos::file_access::persist_paths(std::slice::from_ref(&uri), false) {
                        Ok(paths) => match paths.into_iter().next() {
                            Some(path) => {
                                let _ = opening.send(path);
                            }
                            None => log::warn!("The opened file URI resolved to no path: {uri}"),
                        },
                        Err(error) => log::warn!("Cannot resolve the opened file URI: {uri}: {error}"),
                    }
                    ctx.request_repaint();
                });
            }
        }
        for path in self.opened.try_iter() {
            log::info!("Opening {} from a Want", path.display());
            self.app.open_path(path);
        }
    }
}

impl eframe::App for HostApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.open_wants(ui.ctx());
        self.app.ui(ui, frame);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.app.raw_input_hook(ctx, input);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.app.save(storage);
    }

    fn on_exit(&mut self) {
        self.app.on_exit();
    }
}
