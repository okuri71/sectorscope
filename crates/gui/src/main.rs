mod app;
mod grid;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 620.0])
            .with_min_inner_size([960.0, 540.0])
            .with_title("SectorScope — read-only disk triage"),
        ..Default::default()
    };
    eframe::run_native(
        "SectorScope",
        options,
        Box::new(|cc| Ok(Box::new(app::SectorScopeApp::new(cc)))),
    )
}
