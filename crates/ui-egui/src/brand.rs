//! Clean-room application mark drawn with Tidal Strata vector geometry.

use craft::ui::display::PictureSize;

/// Clean geometric mark placeholder at `size`.
pub(crate) fn mark(ui: &mut egui::Ui, size: PictureSize) {
    let side = match size {
        PictureSize::Thumb(_) => 24.0,
        _ => 20.0,
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    ui.painter().rect_filled(rect, 5.0, egui::Color32::from_rgb(0x08, 0x7f, 0x9c));
}
