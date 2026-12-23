// app GUI — sem janela de console (cmd) ao iniciar no Windows
#![windows_subsystem = "windows"]

mod api;
mod app;
mod genre;
mod image_cache;
mod model;
mod poster;
mod selfupdate;
mod torrent;
mod tmdb;
mod mal;

use std::sync::Arc;

use api::Api;
use app::LauncherApp;

fn main() -> eframe::Result<()> {
    // se houver uma versão mais nova no GitHub, baixa e reinicia com ela
    if selfupdate::maybe_self_update() {
        std::process::exit(0);
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([960.0, 600.0])
        .with_title("Comando Launcher");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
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
    use egui::{Color32 as C, FontFamily, FontId, TextStyle};
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    // fundo azul-escuro profundo — clima de cinema/streaming
    style.visuals.window_fill = C::from_rgb(11, 12, 19);
    style.visuals.panel_fill = C::from_rgb(14, 15, 23);
    style.visuals.faint_bg_color = C::from_rgb(24, 26, 38);
    style.visuals.extreme_bg_color = C::from_rgb(8, 9, 14);
    style.visuals.code_bg_color = C::from_rgb(24, 26, 38);
    style.visuals.hyperlink_color = C::from_rgb(110, 175, 255);
    style.visuals.window_stroke = egui::Stroke::new(1.0_f32, C::from_rgb(46, 49, 70));
    style.visuals.window_corner_radius = egui::CornerRadius::same(12);
    style.visuals.menu_corner_radius = egui::CornerRadius::same(10);
    style.visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 10],
        blur: 24,
        spread: 0,
        color: C::from_black_alpha(130),
    };
    style.visuals.selection.bg_fill = C::from_rgba_unmultiplied(229, 9, 20, 105);
    style.visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT_SOFT);
    // botões/superfícies: azul-ardósia com bordas sutis e texto mais claro
    style.visuals.widgets.noninteractive.bg_fill = C::from_rgb(20, 22, 33);
    style.visuals.widgets.noninteractive.weak_bg_fill = C::from_rgb(20, 22, 33);
    style.visuals.widgets.noninteractive.bg_stroke =
        egui::Stroke::new(1.0_f32, C::from_rgb(40, 43, 62));
    style.visuals.widgets.noninteractive.fg_stroke =
        egui::Stroke::new(1.0_f32, C::from_rgb(218, 221, 235));
    style.visuals.widgets.inactive.bg_fill = C::from_rgb(30, 32, 47);
    style.visuals.widgets.inactive.weak_bg_fill = C::from_rgb(30, 32, 47);
    style.visuals.widgets.inactive.bg_stroke =
        egui::Stroke::new(1.0_f32, C::from_rgb(52, 56, 80));
    style.visuals.widgets.inactive.fg_stroke =
        egui::Stroke::new(1.0_f32, C::from_rgb(222, 225, 238));
    style.visuals.widgets.hovered.bg_fill = C::from_rgb(46, 49, 72);
    style.visuals.widgets.hovered.weak_bg_fill = C::from_rgb(46, 49, 72);
    style.visuals.widgets.hovered.bg_stroke =
        egui::Stroke::new(1.0_f32, C::from_rgb(88, 94, 132));
    style.visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, C::WHITE);
    style.visuals.widgets.active.bg_fill = ACCENT;
    style.visuals.widgets.active.weak_bg_fill = ACCENT;
    style.visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT_SOFT);
    style.visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, C::WHITE);
    style.visuals.widgets.open.bg_fill = C::from_rgb(38, 41, 62);
    style.visuals.widgets.open.weak_bg_fill = C::from_rgb(38, 41, 62);
    style.visuals.widgets.open.bg_stroke =
        egui::Stroke::new(1.0_f32, C::from_rgb(70, 76, 108));
    style.visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, C::WHITE);
    // cantos arredondados nos widgets
    for w in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(9);
    }
    // tipografia maior e mais legível
    style
        .text_styles
        .insert(TextStyle::Small, FontId::new(12.0, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::new(13.5, FontFamily::Proportional));
    style
        .text_styles
        .insert(TextStyle::Heading, FontId::new(22.0, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(13.0, FontFamily::Monospace),
    );
    // espaçamento mais arejado + scrollbar fina flutuante
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(11.0, 5.0);
    style.spacing.interact_size.y = 24.0;
    style.spacing.scroll = egui::style::ScrollStyle::floating();
    ctx.set_style(style);
}
