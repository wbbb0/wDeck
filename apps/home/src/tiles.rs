//! Read back the actual Slint model. It owns the only retained window and
//! may have been cleared while Home was hidden.
use std::ops::Range;
use wdeck_ui::game_grid::grid_slots;
use wdeck_ui::slint::{Model, ModelRc, VecModel};
use wdeck_ui::sync_rows;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub enum Slots {
    Grid,
    Linear,
}

impl Slots {
    /// Always project in logical order, even for rotated grid slots. This
    /// preserves image request priority and LRU access on unchanged rows.
    pub fn sync<T: Clone + PartialEq + 'static>(
        self,
        current: ModelRc<T>,
        window: Range<usize>,
        mut project: impl FnMut(usize, Option<&T>) -> Option<T>,
        replace: impl FnOnce(ModelRc<T>),
    ) {
        let len = window.len();
        if let Some(items) = current
            .as_any()
            .downcast_ref::<VecModel<T>>()
            .filter(|rows| rows.row_count() == len)
        {
            let first = window.start;
            for i in window {
                let slot = match self {
                    Self::Grid => i % len,
                    Self::Linear => i - first,
                };
                if let Some(row) = project(i, items.row_data(slot).as_ref()) {
                    items.set_row_data(slot, row);
                }
            }
            return;
        }
        // Resizing can change the modulus. Let the existing diff handle
        // shrinking, growing and initial installation of the model.
        let build = |i| project(i, None).expect("new slot requires a tile");
        let rows = match self {
            Self::Grid => grid_slots(window, build),
            Self::Linear => window.map(build).collect(),
        };
        sync_rows(current, rows, replace);
    }
}
