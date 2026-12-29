//! Frame-to-frame cell diffing, wire-byte budgeting, and quantization helpers.

use ratatui::layout::Rect;

use crate::ui::theme::ColorDepth;

use super::super::{BrailleCell, SampledStar};
use super::FieldBuffers;

const MAX_STARFIELD_WIRE_BYTES: usize = 3_150;
const WIRE_OVERHEAD_BYTES: usize = 160;

impl FieldBuffers {
    pub(super) fn populate_target_cells(
        &mut self,
        area: Rect,
        width_cells: usize,
        cell_count: usize,
    ) {
        self.target_cells.resize(cell_count, (None, None));
        self.target_cells.fill((None, None));

        for &cell in &self.sampled.braille {
            let col_off = usize::from(cell.col.saturating_sub(area.x));
            let row_off = usize::from(cell.row.saturating_sub(area.y));
            if let Some(slot) = self.target_cells.get_mut(row_off * width_cells + col_off) {
                slot.0 = Some(cell);
            }
        }
        for &star in &self.sampled.stars {
            let col_off = usize::from(star.col.saturating_sub(area.x));
            let row_off = usize::from(star.row.saturating_sub(area.y));
            if let Some(slot) = self.target_cells.get_mut(row_off * width_cells + col_off) {
                slot.1 = Some(star);
            }
        }
    }

    pub(super) fn commit_budgeted_diffs(&mut self, width_cells: usize, depth: ColorDepth) {
        let mut dirty = Vec::new();
        let mut tracker = WireCostTracker::new(depth);
        let mut full_bytes = WIRE_OVERHEAD_BYTES;

        for idx in 0..self.target_cells.len() {
            let target = self.target_cells[idx];
            if cells_visually_differ(target, self.presented_cells[idx]) {
                let age = self.dirty_age[idx].saturating_add(1);
                self.dirty_age[idx] = age;
                full_bytes += tracker.estimate_cell(idx, width_cells, target);
                dirty.push(DirtyCell {
                    idx,
                    age,
                    is_clear: slot_is_clear(target),
                });
            } else {
                self.dirty_age[idx] = 0;
            }
        }

        if full_bytes > MAX_STARFIELD_WIRE_BYTES {
            dirty.sort_by(|a, b| {
                b.age
                    .cmp(&a.age)
                    .then_with(|| b.is_clear.cmp(&a.is_clear))
                    .then_with(|| a.idx.cmp(&b.idx))
            });
            let mut bounded_tracker = WireCostTracker::new(depth);
            let mut used = WIRE_OVERHEAD_BYTES;
            let mut accepted = 0_usize;
            for item in &dirty {
                let cost = bounded_tracker.estimate_cell(
                    item.idx,
                    width_cells,
                    self.target_cells[item.idx],
                );
                if used + cost > MAX_STARFIELD_WIRE_BYTES && accepted > 0 {
                    break;
                }
                used += cost;
                accepted += 1;
            }
            dirty.truncate(accepted);
        }

        for item in dirty {
            self.presented_cells[item.idx] = self.target_cells[item.idx];
            self.dirty_age[item.idx] = 0;
        }
    }

    pub(super) fn emit_presented_outputs(&mut self) {
        self.sampled.braille.clear();
        self.sampled.stars.clear();
        for &(braille, star) in &self.presented_cells {
            if let Some(b) = braille {
                self.sampled.braille.push(b);
            }
            if let Some(s) = star {
                self.sampled.stars.push(s);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DirtyCell {
    idx: usize,
    age: u16,
    is_clear: bool,
}

struct WireCostTracker {
    last_pos: Option<(u16, u16)>,
    last_fg_tag: Option<u32>,
    color_sgr_bytes: usize,
}

impl WireCostTracker {
    const fn new(depth: ColorDepth) -> Self {
        Self {
            last_pos: None,
            last_fg_tag: None,
            color_sgr_bytes: match depth {
                ColorDepth::TrueColor => 17,
                ColorDepth::Ansi256 => 10,
            },
        }
    }

    fn estimate_cell(
        &mut self,
        idx: usize,
        width_cells: usize,
        slot: (Option<BrailleCell>, Option<SampledStar>),
    ) -> usize {
        let x = u16::try_from(idx % width_cells).unwrap_or(u16::MAX);
        let y = u16::try_from(idx / width_cells).unwrap_or(u16::MAX);
        let move_bytes = match self.last_pos {
            Some((px, py)) if y == py && x == px.saturating_add(1) => 0,
            Some((px, py)) if y == py && x > px.saturating_add(1) => 5,
            _ => 9,
        };
        self.last_pos = Some((x, y));

        let (fg_tag, glyph_bytes) = if let Some(star) = slot.1 {
            (1 + (u32::from(star.luma) << 8) + u32::from(star.tone), 3)
        } else if let Some(braille) = slot.0 {
            (
                1 + (u32::from(braille.luma) << 8) + u32::from(braille.tone),
                3,
            )
        } else {
            (0, 1)
        };

        let fg_bytes = if self.last_fg_tag == Some(fg_tag) {
            0
        } else {
            self.last_fg_tag = Some(fg_tag);
            if fg_tag == 0 { 5 } else { self.color_sgr_bytes }
        };

        move_bytes + fg_bytes + glyph_bytes
    }
}

const fn slot_is_clear(slot: (Option<BrailleCell>, Option<SampledStar>)) -> bool {
    slot.0.is_none() && slot.1.is_none()
}

fn cells_visually_differ(
    a: (Option<BrailleCell>, Option<SampledStar>),
    b: (Option<BrailleCell>, Option<SampledStar>),
) -> bool {
    match (a.1, b.1) {
        (Some(sa), Some(sb)) => sa != sb,
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => a.0 != b.0,
    }
}

pub(super) fn quantize_nearest(value: u8, step: u8) -> u8 {
    let v = u16::from(value);
    let s = u16::from(step);
    let rounded = ((v + s / 2) / s) * s;
    u8::try_from(rounded.min(255)).unwrap_or(255)
}
