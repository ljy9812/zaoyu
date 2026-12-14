//! HarmonyOS lifecycle and persistence for the pinned TextureCraft editor.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use texturecraft_engine::Session;

pub(super) fn start(ability: openharmony_ability::OpenHarmonyApp) -> Result<(), String> {
    install_logger();
    let directory = ability
        .pref_path()
        .or_else(|| ability.base_path())
        .map(PathBuf::from)
        .ok_or("Ability did not provide an application data directory")?;
    std::fs::create_dir_all(&directory).map_err(|error| format!("Cannot create Texune data directory: {error}"))?;

    // Start on the small built-in project at once. Baking the sample (256×64) here held the UI
    // thread before its first frame and tripped the OpenHarmony ANR watchdog; a worker now bakes
    // it, and the first frames adopt it unless the user has already opened or changed a project.
    let session =
        Session::new_project("Material Ball", texturecraft_engine::geom::primitives::material_ball(), "builtin:material_ball", None, 256)
            .map_err(|error| format!("Cannot create Texune initial session: {error}"))?;
    let initial_id = session.project_id;
    let sample = spawn_sample_bake();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Texune")
        .with_app_id("com.richerfu.texune")
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([960.0, 600.0])
        .with_drag_and_drop(true);
    match eframe::icon_data::from_png_bytes(include_bytes!("../../../branding/texune-128.png")) {
        Ok(icon) => viewport = viewport.with_icon(icon),
        Err(error) => log::warn!("Cannot load Texune window icon: {error}"),
    }
    let mut options = eframe::NativeOptions {
        openharmony_app: Some(ability),
        viewport,
        persistence_path: Some(directory.join("ui.ron")),
        system_font_fallback: false,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    zaoyu_ohos_common::gpu::configure_native_options(&mut options);
    eframe::run_native(
        "Texune",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_embed_viewports(true);
            let mut app = texturecraft_ui_egui::TextureCraftApp::new(cc, session);
            app.ui.windows.start = app.ui.prefs.start_window;
            app.services.branding = Some(texturecraft_ui_egui::Branding {
                name: "Texune",
                icon_png: include_bytes!("../../../branding/texune-128.png"),
                attribution: "Texune · 造隅。Based on TextureCraft, copyright the original contributors. MIT OR Apache-2.0; see packaged licenses.",
            });
            log::info!("Texune {} OpenHarmony workbench ready", env!("CARGO_PKG_VERSION"));
            Ok(Box::new(App { app, sample, initial_id }))
        }),
    )
    .map_err(|error| format!("Texune event loop failed: {error}"))
}

/// Bake the sample project on a worker so the UI thread reaches its first frame without waiting
/// for it. `None` when no worker could start, leaving the small initial project in place.
fn spawn_sample_bake() -> Option<Receiver<Result<Session, String>>> {
    let (send, receive) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("texune-sample".into()).spawn(move || {
        let sample =
            texturecraft_engine::sample_session(256, 64).map_err(|error| format!("Cannot build the Texune sample project: {error}"));
        if let Err(error) = send.send(sample) {
            log::warn!("The Texune sample project was ready after the app had gone: {error}");
        }
    });
    match spawned {
        Ok(_) => Some(receive),
        Err(error) => {
            log::warn!("Cannot start the Texune sample worker ({error}); keeping the initial project");
            None
        }
    }
}

fn install_logger() {
    let spec = std::env::var("RUST_LOG").ok().filter(|value| !value.trim().is_empty());
    let filter = ohos_hilog_binding::log::FilterBuilder::new()
        .parse(spec.as_deref().unwrap_or("warn,texturecraft=info,texune_ability=info"))
        .build();
    ohos_hilog_binding::log::init_once(
        ohos_hilog_binding::log::Config::default().with_tag("Texune").with_max_level(log::LevelFilter::Trace).with_filter(filter).format(
            |formatter, record| {
                write!(
                    formatter,
                    "{} {} {}: {}",
                    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"),
                    record.level(),
                    record.target(),
                    record.args()
                )
            },
        ),
    );
}

struct App {
    app: texturecraft_ui_egui::TextureCraftApp,
    /// The worker baking the sample project; `None` once it was adopted or failed.
    sample: Option<Receiver<Result<Session, String>>>,
    /// The initial project's id: the sample replaces only this, never a project the user opened.
    initial_id: u64,
}

impl App {
    /// Adopt the sample project once the worker has it, unless the user has already replaced or
    /// changed the initial project.
    fn adopt_sample(&mut self, ctx: &egui::Context) {
        let Some(receive) = self.sample.as_ref() else { return };
        let received = receive.try_recv();
        match received {
            Ok(Ok(sample)) => {
                self.sample = None;
                if adoptable(&self.app.session, self.initial_id) {
                    self.app.session.switch_to(sample);
                }
            }
            Ok(Err(error)) => {
                self.sample = None;
                log::warn!("{error}");
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.sample = None;
                log::warn!("The Texune sample worker stopped without a result; keeping the initial project");
            }
        }
        if self.sample.is_some() {
            // Keep polling while the worker bakes so adoption does not wait for the next input.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

/// Whether the finished sample may replace `session`: only the untouched initial project, never a
/// project the user opened, edited or is still painting on (a stroke in progress leaves `modified`
/// false until it commits, so it must be excluded explicitly).
fn adoptable(session: &Session, initial_id: u64) -> bool {
    session.project_id == initial_id && !session.modified && session.path.is_none() && !session.stroke_active()
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.adopt_sample(ctx);
        self.app.logic(ctx, frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        texturecraft_ui_egui::framework::before_ui(ui.ctx(), &*frame);
        self.app.ui(ui, frame);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.app.raw_input_hook(ctx, input);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.app.save(storage);
    }

    fn auto_save_interval(&self) -> std::time::Duration {
        self.app.auto_save_interval()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UT for the sample adoption predicate: only the untouched initial project is replaced.
    ///
    /// The `!stroke_active()` clause stays structural: a live stroke's state is private and cannot
    /// be started here, so the active-stroke path is left to on-device acceptance.
    #[test]
    fn adoptable_only_for_the_untouched_initial_project() {
        let mut session = Session::closed().expect("an empty session");
        let id = session.project_id;
        assert!(adoptable(&session, id), "the fresh initial project is replaced");
        assert!(!adoptable(&session, id + 1), "a project the user opened is kept");

        session.modified = true;
        assert!(!adoptable(&session, id), "an edited project is kept");
        session.modified = false;

        session.path = Some("painted.tcraft".into());
        assert!(!adoptable(&session, id), "an opened project is kept");
    }
}
