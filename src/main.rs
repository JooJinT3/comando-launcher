// app GUI — sem janela de console (cmd) ao iniciar no Windows
#![windows_subsystem = "windows"]

mod api;
mod app;
mod genre;
mod image_cache;
mod model;
mod poster;
mod torrent;
mod tmdb;
mod mal;

use std::sync::Arc;

use api::Api;
use app::LauncherApp;

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([960.0, 600.0])
        .with_title("Comando Launcher");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Comando Launcher",
        options,
        Box::new(|cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            // loader próprio com cache em disco — registrado depois tem
            // prioridade (egui tenta os loaders do mais novo pro mais velho)
            let bytes_loader = Arc::new(image_cache::CachedHttpLoader::new(
                cc.egui_ctx.clone(),
            ));
            cc.egui_ctx.add_bytes_loader(bytes_loader.clone());
            // decode de imagem em workers — o loader padrão decodifica na
            // thread de UI e engasga o scroll quando muitos pôsteres chegam
            cc.egui_ctx.add_image_loader(Arc::new(image_cache::DecodeLoader::new(
                cc.egui_ctx.clone(),
                bytes_loader.clone(),
            )));
            style_dark(&cc.egui_ctx);

            let api = Api::new().expect("falha ao iniciar API");
            let download_dir = dirs_download();
            let tm = torrent::spawn(download_dir.clone());
            let app = LauncherApp::new(Arc::new(api), tm, bytes_loader);
            Ok(Box::new(app))
        }),
    )
}

/// ícone da janela (title bar + taskbar) — decodifica o icon.png embutido
fn window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../icon.png"))
        .ok()?
        .to_rgba8();
    let (width, height) = (img.width(), img.height());
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn dirs_download() -> std::path::PathBuf {
    // <pasta do exe>/ComandoLauncher/Downloads
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("ComandoLauncher")
        .join("Downloads")
}

/// cor de destaque estilo streaming (vermelho)
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(229, 9, 20);
/// variação mais clara do accent para textos/bordas
pub const ACCENT_SOFT: egui::Color32 = egui::Color32::from_rgb(255, 70, 85);

fn style_dark(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    // fundo quase preto azulado — clima de cinema/streaming
    style.visuals.window_fill = egui::Color32::from_rgb(10, 10, 14);
    style.visuals.panel_fill = egui::Color32::from_rgb(16, 16, 22);
    style.visuals.faint_bg_color = egui::Color32::from_rgb(24, 24, 33);
    style.visuals.extreme_bg_color = egui::Color32::from_rgb(7, 7, 10);
    style.visuals.hyperlink_color = egui::Color32::from_rgb(96, 165, 250);
    style.visuals.selection.bg_fill = egui::Color32::from_rgba_premultiplied(229, 9, 20, 90);
    style.visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT_SOFT);
    // botões: cantos mais arredondados e preenchimento sutil
    style.visuals.widgets.noninteractive.bg_stroke.color = egui::Color32::from_rgb(38, 38, 50);
    style.visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(32, 32, 44);
    style.visuals.widgets.inactive.bg_stroke.color = egui::Color32::from_rgb(48, 48, 64);
    style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(48, 48, 66);
    style.visuals.widgets.hovered.bg_stroke.color = egui::Color32::from_rgb(70, 70, 95);
    style.visuals.widgets.active.bg_fill = ACCENT;
    style.visuals.widgets.active.bg_stroke.color = ACCENT_SOFT;
    style.visuals.widgets.open.bg_fill = egui::Color32::from_rgb(40, 40, 56);
    // cantos arredondados nos widgets
    for w in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(8);
    }
    ctx.set_style(style);
}
