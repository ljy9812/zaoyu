//! HarmonyOS lifecycle and services for the pinned WordCraft editor.
#![forbid(unsafe_code)]

mod files;
mod logging;
#[path = "../../shared/ohos_files.rs"]
mod picker;
mod preferences;

use craft_quilrune as framework;
use craft_quilrune::ui::shell::embed;
use openharmony_ability::OpenHarmonyApp;
use std::{path::PathBuf, sync::Arc};
use wordcraft_ui_egui::{Branding, Services, UiState, WordApp};

pub(super) fn start(ability: OpenHarmonyApp) -> Result<(), String> {
    logging::install();
    let directory = ability
        .pref_path()
        .or_else(|| ability.base_path())
        .map(PathBuf::from)
        .ok_or("Ability did not provide an application data directory")?;
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::create_dir_all(directory.join("Templates")) {
        log::warn!("could not create templates directory: {error}");
    }
    let (loaded, skipped) = wordcraft_fonts::FontDb::global().load_user_fonts(&directory.join("fonts"));
    log::info!("user fonts: {} loaded, {} skipped", loaded.len(), skipped.len());

    let grants = Arc::new(files::Grants::new(directory.clone()));
    grants.restore();
    let file_ability = ability.clone();

    let mut options = eframe::NativeOptions {
        openharmony_app: Some(ability),
        viewport: egui::ViewportBuilder::default()
            .with_title("Quilrune")
            .with_app_id("com.richerfu.quilrune")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([760.0, 480.0]),
        persistence_path: Some(directory.join("ui.ron")),
        system_font_fallback: false,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    zaoyu_ohos_common::gpu::configure_native_options(&mut options);
    eframe::run_native(
        "Quilrune",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_embed_viewports(true);
            let services = Services {
                branding: Some(Branding {
                    name: "Quilrune",
                    icon_png: include_bytes!("../../../branding/quilrune-128.png"),
                    attribution: "Quilrune · 造隅。Based on WordCraft, copyright the original contributors. MIT OR Apache-2.0; see packaged licenses.",
                }),
                templates_dir: Some(directory.join("Templates")),
                ..Default::default()
            };
            let mut session = wordcraft_engine::Session::new(wordcraft_doc::Document::new());
            let ctx = cc.egui_ctx.clone();
            if let Err(error) = session.enable_recovery(directory.join("recovery"), Arc::new(move || ctx.request_repaint())) {
                log::warn!("local recovery unavailable: {error}");
            }
            let host = Arc::new(
                craft_quilrune::host::Host::builder(wordcraft_ui_egui::APP)
                    .files(Arc::new(picker::Picker::new(file_ability, Arc::clone(&grants), cc.egui_ctx.clone())))
                    .i18n(wordcraft_ui_egui::i18n::catalogs())
                    .lang(craft_quilrune::i18n::Lang::EN)
                    .build(),
            );
            let mut app = WordApp::new(session, services).with_host(host);
            app.ui.theme = wordcraft_ui_egui::theme::Appearance::Dark;
            if let Some(bytes) = preferences::read(&directory) {
                if let Some(ui) = UiState::from_json(&bytes) {
                    app.apply_prefs(ui);
                } else {
                    log::warn!("could not restore ui.json: invalid preferences");
                }
            }
            app.start_screen();
            log::info!("Quilrune {} OpenHarmony workbench ready", env!("CARGO_PKG_VERSION"));
            Ok(Box::new(App { app, directory }))
        }),
    )
    .map_err(|error| error.to_string())
}

struct App {
    app: WordApp,
    directory: PathBuf,
}

impl App {
    fn save_preferences(&self) {
        match serde_json::to_vec_pretty(&self.app.prefs()) {
            Ok(bytes) => {
                if let Err(error) = preferences::write(&self.directory, &bytes) {
                    log::warn!("could not save ui.json: {error}");
                }
            }
            Err(error) => log::warn!("could not serialize preferences: {error}"),
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.app.logic(ctx);
        if self.app.quit_requested && !self.app.printing.busy() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        embed::logic(ctx, || self.app.close_decision());
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        mark_root_input_focused(ctx.viewport_id(), raw);
        self.app.raw_input_hook(ctx, raw);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        embed::before_ui(ui.ctx(), frame);
        self.app.ui(ui);
    }

    fn on_exit(&mut self) {
        self.app.session.finish_recovery();
        self.save_preferences();
        log::logger().flush();
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        self.save_preferences();
    }
}

/// Marks the root viewport's raw input as focused.
///
/// ArkUI only delivers input to the focused window, but egui-winit's `RawInput::focused` stays
/// false on OHOS when the winit focus event arrives before the window is registered. Without it
/// `Response::has_focus()` stays false and the editor never accepts canvas key events.
fn mark_root_input_focused(viewport: egui::ViewportId, raw: &mut egui::RawInput) {
    if viewport == egui::ViewportId::ROOT {
        raw.focused = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UT for `mark_root_input_focused`: the root viewport is focused, a child viewport is left
    /// as the host reported it.
    #[test]
    fn root_viewport_marks_input_focused() {
        let mut root = egui::RawInput { focused: false, ..Default::default() };
        mark_root_input_focused(egui::ViewportId::ROOT, &mut root);
        assert!(root.focused, "root viewport input is focused");

        let child = egui::ViewportId(egui::Id::new("child"));
        let mut unfocused = egui::RawInput { focused: false, ..Default::default() };
        mark_root_input_focused(child, &mut unfocused);
        assert!(!unfocused.focused, "an unfocused child viewport is not changed");

        let mut focused = egui::RawInput { focused: true, ..Default::default() };
        mark_root_input_focused(child, &mut focused);
        assert!(focused.focused, "a focused child viewport keeps its state");
    }
}
