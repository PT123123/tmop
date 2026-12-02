//! The grid of logical-processor cells shared by the Performance page and Summary.

use super::theme::{mix, Palette};
use super::widgets;
use crate::metrics::{Clock, Series};
use eframe::egui::{self, pos2, vec2, Align2, Painter, Rect, Stroke};

/// Smallest cell width, the gap between cells and the cell height (the Performance page's
/// layout, kept here so Summary draws the same cells).
pub(super) const MIN_W: f32 = 96.0;
pub(super) const GAP: f32 = 6.0;
pub(super) const CELL_H: f32 = 56.0;

/// Columns, rows and cell width for `n` cells across `width` (a section's content width).
pub(super) fn grid(width: f32, n: usize) -> (usize, usize, f32) {
    let cols = (((width + GAP) / (MIN_W + GAP)).floor() as usize).clamp(1, n.max(1));
    let rows = n.div_ceil(cols);
    let cell_w = (width - GAP * cols.saturating_sub(1) as f32) / cols as f32;
    (cols, rows, cell_w)
}

/// Height of `rows` cells with the gaps between them.
pub(super) fn cells_height(rows: usize) -> f32 {
    rows as f32 * CELL_H + rows.max(1).saturating_sub(1) as f32 * GAP
}

/// One cell: a sparkline of the core's history, its number and current percentage; `heatmap`
/// fills the cell by load instead (the Performance page's second view).
#[allow(clippy::too_many_arguments)]
pub(super) fn cell(p: &Painter, pal: &Palette, rect: Rect, index: usize, series: &Series, pct: f32, heatmap: bool, clock: Option<Clock<'_>>) {
    let f = (pct / 100.0).clamp(0.0, 1.0);
    if heatmap {
        p.rect_filled(rect, 4.0, mix(pal.well(), pal.accent, f));
        p.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, pal.row_rule()), egui::StrokeKind::Outside);
        let ink = if f > 0.55 { pal.body } else { pal.text };
        p.text(rect.center(), Align2::CENTER_CENTER, format!("{pct:.0}%"), super::theme::mono(11.0), ink);
        return;
    }
    p.rect_filled(rect, 4.0, pal.well());
    widgets::sparkline_timed(
        p,
        Rect::from_min_max(pos2(rect.left() + 1.0, rect.top() + 18.0), rect.max - vec2(1.0, 1.0)),
        &[(series, pal.accent, (0.0, 100.0))],
        0.2,
        false,
        clock,
    );
    p.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, pal.row_rule()), egui::StrokeKind::Outside);
    p.text(rect.left_top() + vec2(6.0, 5.0), Align2::LEFT_TOP, index.to_string(), super::theme::mono(10.0), pal.text_faint);
    p.text(rect.right_top() + vec2(-6.0, 4.0), Align2::RIGHT_TOP, format!("{pct:.0}%"), super::theme::mono(11.0), pal.text_dim);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_stay_at_least_96_wide() {
        let (cols, rows, w) = grid(1000.0, 16);
        assert_eq!((cols, rows), (9, 2));
        assert!((w - (1000.0 - 8.0 * GAP) / 9.0).abs() < 0.01);
        assert!(w >= MIN_W);
        let (cols, rows, _) = grid(300.0, 4);
        assert_eq!((cols, rows), (3, 2));
        assert_eq!(grid(100.0, 0), (1, 0, 100.0));
        assert_eq!(cells_height(0), 0.0);
        assert_eq!(cells_height(2), 2.0 * CELL_H + GAP);
    }
}
