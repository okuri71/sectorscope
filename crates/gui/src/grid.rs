use eframe::egui::{self, Color32, Rect, Sense, Stroke, StrokeKind, Vec2};
use sectorscope_core::scan::TileState;

pub fn color_for(state: TileState) -> Color32 {
    match state {
        TileState::Unchecked => Color32::from_rgb(42, 48, 60),
        TileState::Ok => Color32::from_rgb(46, 204, 113),
        TileState::Slow => Color32::from_rgb(241, 196, 15),
        TileState::Error => Color32::from_rgb(231, 76, 60),
        TileState::Skipped => Color32::from_rgb(90, 100, 115),
    }
}

fn blend(from: Color32, to: Color32, amount: f32) -> Color32 {
    let amount = amount.clamp(0.0, 1.0);
    let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * amount) as u8;
    Color32::from_rgba_unmultiplied(
        lerp(from.r(), to.r()),
        lerp(from.g(), to.g()),
        lerp(from.b(), to.b()),
        255,
    )
}

/// Draw the whole-disk map.  Each square is a fixed byte range; the square
/// currently being read pulses white/blue so the user can see the head move.
pub fn draw(
    ui: &mut egui::Ui,
    tiles: &[TileState],
    current: usize,
    tile_size: u64,
    running: bool,
) -> Option<usize> {
    if tiles.is_empty() {
        ui.label("No block map yet. Start a scan to build it.");
        return None;
    }

    let width = ui.available_width().max(120.0);
    let columns = ((width / 10.0).floor() as usize).clamp(8, 128);
    let rows = tiles.len().div_ceil(columns);
    let cell = (width / columns as f32).min(16.0).max(3.0);
    let size = Vec2::new(columns as f32 * cell, rows as f32 * cell);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    let time = ui.input(|input| input.time) as f32;

    for (index, state) in tiles.iter().enumerate() {
        let column = index % columns;
        let row = index / columns;
        let min = rect.min + Vec2::new(column as f32 * cell, row as f32 * cell);
        let cell_rect = Rect::from_min_size(min, Vec2::new(cell - 1.0, cell - 1.0));
        let mut color = color_for(*state);
        if running && index == current {
            let pulse = 0.45 + 0.55 * (0.5 + 0.5 * (time * 9.0).sin());
            color = blend(color, Color32::WHITE, pulse);
        }
        painter.rect_filled(cell_rect, 1.0, color);
        if running && index == current {
            painter.rect_stroke(
                cell_rect,
                1.0,
                Stroke::new(1.5_f32, Color32::WHITE),
                StrokeKind::Inside,
            );
        }
    }

    let hovered = response.hover_pos().and_then(|position| {
        if !rect.contains(position) {
            return None;
        }
        let column = ((position.x - rect.min.x) / cell).floor() as usize;
        let row = ((position.y - rect.min.y) / cell).floor() as usize;
        let index = row.saturating_mul(columns).saturating_add(column);
        (index < tiles.len()).then_some(index)
    });
    if let Some(index) = hovered {
        let start = index as u64 * tile_size;
        let end = (start + tile_size).min(tile_size.saturating_mul(tiles.len() as u64));
        let state = tiles[index];
        response.on_hover_text(format!(
            "Tile {index} / {}\n{}\n{} – {}\nCurrent: {}",
            tiles.len(),
            state_label(state),
            sectorscope_core::util::human_bytes(start),
            sectorscope_core::util::human_bytes(end),
            if index == current { "yes" } else { "no" }
        ));
    }
    hovered
}

pub fn state_label(state: TileState) -> &'static str {
    match state {
        TileState::Unchecked => "not checked",
        TileState::Ok => "read OK",
        TileState::Slow => "slow read",
        TileState::Error => "unreadable",
        TileState::Skipped => "skipped",
    }
}

pub fn legend(ui: &mut egui::Ui, tiles: &[TileState]) {
    let counts = [
        ("OK", TileState::Ok),
        ("slow", TileState::Slow),
        ("error", TileState::Error),
        ("unchecked", TileState::Unchecked),
    ];
    ui.horizontal_wrapped(|ui| {
        for (label, state) in counts {
            let count = tiles.iter().filter(|tile| **tile == state).count();
            let (rect, _) = ui.allocate_exact_size(Vec2::new(11.0, 11.0), Sense::hover());
            ui.painter().rect_filled(rect, 2.0, color_for(state));
            ui.label(format!("{label} ({count})"));
            ui.add_space(6.0);
        }
    });
}

