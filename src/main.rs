#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 850.0])
            .with_min_inner_size([940.0, 620.0])
            .with_title("Exeditor · Большие данные, лёгкая работа"),
        ..Default::default()
    };
    let path = std::env::args_os().nth(1).map(std::path::PathBuf::from);
    eframe::run_native(
        "Exeditor",
        options,
        Box::new(move |cc| Ok(Box::new(app::ExeditorApp::new(cc, path)))),
    )
}
