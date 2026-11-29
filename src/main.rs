#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod audio;
pub mod config;
pub mod hotkeys;
pub mod midi;
pub mod sync;
pub mod ui;
pub mod updater;

use std::sync::Arc;

use eframe::egui;

fn main() -> eframe::Result {
    let cfg = config::AppConfig::load_or_default();
    let audio_engine = audio::AudioEngine::new(&cfg.audio);
    audio_engine.set_allow_overlap(cfg.allow_overlap);
    let sync_handle = sync::SyncServerHandle::start(&cfg, audio_engine.clone());

    let initial_size = cfg.resolved_window_size();
    let initial_pos = cfg.resolved_window_position();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("WaweFX")
        .with_transparent(false)
        .with_inner_size(initial_size)
        .with_min_inner_size([config::MIN_WINDOW_WIDTH, config::MIN_WINDOW_HEIGHT])
        .with_icon(Arc::new(ui::build_window_icon()));
    if let Some(pos) = initial_pos {
        viewport = viewport.with_position(pos);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        vsync: true,
        renderer: eframe::Renderer::Wgpu,
        hardware_acceleration: eframe::HardwareAcceleration::Preferred,
        persist_window: false,
        ..Default::default()
    };

    eframe::run_native(
        "WaweFX",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(ui::WaweFxApp::new(
                &cc.egui_ctx,
                cfg,
                audio_engine,
                sync_handle,
            )))
        }),
    )
}
