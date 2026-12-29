//! Flowing star river, stratified background stars, and additive-like Braille splatting.

mod diff;
mod layers;
mod raster;

use ratatui::layout::Rect;

use crate::ui::theme::ColorDepth;

use super::builder::build_layers;
use super::noise::{f32_to_u8_clamped, f32_to_u16_bounded};
use super::{
    BrailleCell, SafeRect, SafeZone, SampledStar, SampledStarfield, StarTier, StarfieldMask,
};
use diff::quantize_nearest;
use raster::{combined_safe_rect_attenuation, insert_star_slot};

const MIN_BRAILLE_LUMA: f32 = 28.0;
const MIN_STAR_LUMA: f32 = 34.0;
const BRAILLE_LUMA_QUANT_STEP: u8 = 36;
const STAR_LUMA_QUANT_STEP: u8 = 28;
const TONE_QUANT_STEP: u8 = 128;

#[derive(Debug, Clone, Copy)]
pub(super) struct BgStar {
    pub col: u16,
    pub row: u16,
    pub tier: StarTier,
    pub base_luma: f32,
    pub phase: f32,
    pub twinkle_hz: f32,
    pub tone: f32,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct StaticNebulaDot {
    pub cell_idx: usize,
    pub col: u16,
    pub row: u16,
    pub dot_bit: u8,
    pub base_luma: f32,
    pub tone: f32,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RiverDust {
    pub u0: f32,
    pub v_off: f32,
    pub depth: f32,
    pub speed: f32,
    pub base_luma: f32,
    pub tone: f32,
}

/// Flowing L0 star or fixed L1/L2 point in the Vela constellation.
#[derive(Debug, Clone, Copy)]
pub(super) struct RiverGem {
    pub u0: f32,
    pub v_off: f32,
    pub fixed_u: f32,
    pub fixed_v: f32,
    pub depth: f32,
    pub speed: f32,
    pub phase: f32,
    pub tier: StarTier,
    pub base_luma: f32,
    pub tone: f32,
}

/// Cached spatial starfield layers and reusable per-frame output buffer.
#[derive(Debug, Clone)]
pub struct FieldBuffers {
    seed: u64,
    cached_size: (u16, u16),
    bg_stars: Vec<BgStar>,
    static_nebula: Vec<StaticNebulaDot>,
    river_dust: Vec<RiverDust>,
    river_gems: Vec<RiverGem>,
    braille_masks: Vec<u8>,
    braille_lumas: Vec<f32>,
    braille_tones: Vec<f32>,
    star_slots: Vec<Option<SampledStar>>,
    touched_braille: Vec<usize>,
    touched_stars: Vec<usize>,
    target_cells: Vec<(Option<BrailleCell>, Option<SampledStar>)>,
    presented_cells: Vec<(Option<BrailleCell>, Option<SampledStar>)>,
    dirty_age: Vec<u16>,
    presented_area: Option<Rect>,
    sampled: SampledStarfield,
}

impl FieldBuffers {
    /// Creates empty field buffers seeded with `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            cached_size: (0, 0),
            bg_stars: Vec::new(),
            static_nebula: Vec::new(),
            river_dust: Vec::new(),
            river_gems: Vec::new(),
            braille_masks: Vec::new(),
            braille_lumas: Vec::new(),
            braille_tones: Vec::new(),
            star_slots: Vec::new(),
            touched_braille: Vec::new(),
            touched_stars: Vec::new(),
            target_cells: Vec::new(),
            presented_cells: Vec::new(),
            dirty_age: Vec::new(),
            presented_area: None,
            sampled: SampledStarfield {
                braille: Vec::new(),
                stars: Vec::new(),
            },
        }
    }

    /// Rebuilds spatial layers when viewport dimensions change, then samples `elapsed_secs`.
    pub fn sample_into(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: SafeZone,
    ) -> &SampledStarfield {
        self.sample_masked_into(
            area,
            elapsed_secs,
            StarfieldMask {
                zone: safe_zone,
                popup: None,
            },
        )
    }

    fn prepare_sample(&mut self, area: Rect) -> bool {
        self.sampled.braille.clear();
        self.sampled.stars.clear();
        if area.width == 0 || area.height == 0 {
            return false;
        }
        for idx in self.touched_braille.drain(..) {
            self.braille_masks[idx] = 0;
            self.braille_lumas[idx] = 0.0;
            self.braille_tones[idx] = 0.0;
        }
        for idx in self.touched_stars.drain(..) {
            self.star_slots[idx] = None;
        }
        if self.cached_size != (area.width, area.height) {
            self.rebuild(area.width, area.height);
        }
        true
    }

    fn sample_masked_into(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        mask: StarfieldMask,
    ) -> &SampledStarfield {
        if !self.prepare_sample(area) {
            return &self.sampled;
        }

        self.sample_static_nebula(area, mask);
        self.sample_river_dust(area, elapsed_secs, mask);
        self.sample_bg_stars(area, elapsed_secs, mask);
        self.sample_river_gems(area, elapsed_secs, mask);

        self.collect_outputs(area);
        &self.sampled
    }

    /// Samples static, ultra-restrained deep-space stars for the Workspace (`empty_mode` or
    /// peripheral flanks outside `safe_rects`), emitting zero Braille dust and zero motion.
    pub fn sample_workspace_afterglow_into(
        &mut self,
        area: Rect,
        empty_mode: bool,
        safe_rects: &[SafeRect],
    ) -> &SampledStarfield {
        if area.width < 8 || area.height < 3 || !self.prepare_sample(area) {
            return &self.sampled;
        }

        let width_cells = usize::from(area.width);
        let bg_scale = if empty_mode { 0.44 } else { 0.36 };
        let min_att = if empty_mode { 0.35 } else { 0.80 };
        for (idx_star, star) in self.bg_stars.iter().enumerate() {
            if !empty_mode && idx_star % 2 == 1 {
                continue;
            }
            let abs_x = f32::from(area.x) + f32::from(star.col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(star.row) + 0.5;
            let att = combined_safe_rect_attenuation(safe_rects, abs_x, abs_y);
            if att < min_att {
                continue;
            }
            let luma_f = (star.base_luma * bg_scale * att).min(60.0);
            if luma_f < 24.0 {
                continue;
            }
            let cell_idx = usize::from(star.row) * width_cells + usize::from(star.col);
            let candidate = SampledStar {
                col: area.x.saturating_add(star.col),
                row: area.y.saturating_add(star.row),
                tier: star.tier,
                luma: quantize_nearest(f32_to_u8_clamped(luma_f.round()), STAR_LUMA_QUANT_STEP),
                tone: quantize_nearest(
                    f32_to_u8_clamped((star.tone * 255.0).round()),
                    TONE_QUANT_STEP,
                ),
            };
            insert_star_slot(
                &mut self.star_slots,
                cell_idx,
                candidate,
                &mut self.touched_stars,
            );
        }

        if empty_mode {
            self.sample_afterglow_constellation(area, safe_rects);
        }

        self.collect_outputs(area);
        &self.sampled
    }

    fn sample_afterglow_constellation(&mut self, area: Rect, safe_rects: &[SafeRect]) {
        let width_cells = usize::from(area.width);
        let width_f = f32::from(area.width);
        let height_f = f32::from(area.height);
        for gem in &self.river_gems {
            if gem.tier == StarTier::L0 {
                continue;
            }
            let pos_x = gem.fixed_u * width_f;
            let pos_y = gem.fixed_v * height_f;
            let att = combined_safe_rect_attenuation(
                safe_rects,
                f32::from(area.x) + pos_x,
                f32::from(area.y) + pos_y,
            );
            if att < 0.40 {
                continue;
            }
            let luma_f = (gem.base_luma * 0.46 * att).min(76.0);
            if luma_f < 30.0 {
                continue;
            }
            let col = f32_to_u16_bounded(pos_x.floor(), area.width.saturating_sub(1));
            let row = f32_to_u16_bounded(pos_y.floor(), area.height.saturating_sub(1));
            let cell_idx = usize::from(row) * width_cells + usize::from(col);
            let candidate = SampledStar {
                col: area.x.saturating_add(col),
                row: area.y.saturating_add(row),
                tier: gem.tier,
                luma: quantize_nearest(f32_to_u8_clamped(luma_f.round()), STAR_LUMA_QUANT_STEP),
                tone: quantize_nearest(
                    f32_to_u8_clamped((gem.tone * 255.0).round()),
                    TONE_QUANT_STEP,
                ),
            };
            insert_star_slot(
                &mut self.star_slots,
                cell_idx,
                candidate,
                &mut self.touched_stars,
            );
        }
    }

    /// Samples full-screen starfield at `elapsed_secs` with an age-fair wire-byte budget so
    /// frames maintain high FPS across viewports without overflowing PTY/multiplexer buffers.
    pub fn sample_smooth_into(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: SafeZone,
        depth: ColorDepth,
    ) -> &SampledStarfield {
        self.sample_smooth_masked_into(
            area,
            elapsed_secs,
            StarfieldMask {
                zone: safe_zone,
                popup: None,
            },
            depth,
        )
    }

    /// Samples full-screen starfield smoothly while masking an optional inline popup region.
    pub fn sample_smooth_masked_into(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        mask: StarfieldMask,
        depth: ColorDepth,
    ) -> &SampledStarfield {
        let _ = self.sample_masked_into(area, elapsed_secs, mask);
        if area.width == 0 || area.height == 0 {
            self.presented_area = Some(area);
            self.presented_cells.clear();
            self.dirty_age.clear();
            return &self.sampled;
        }

        let width_cells = usize::from(area.width);
        let cell_count = width_cells * usize::from(area.height);
        self.populate_target_cells(area, width_cells, cell_count);

        let reset_full = self.presented_area != Some(area)
            || self.presented_cells.len() != cell_count
            || elapsed_secs <= 0.0;
        if reset_full {
            self.presented_cells.resize(cell_count, (None, None));
            self.presented_cells.clone_from_slice(&self.target_cells);
            self.dirty_age.resize(cell_count, 0);
            self.dirty_age.fill(0);
            self.presented_area = Some(area);
        } else {
            self.commit_budgeted_diffs(width_cells, depth);
        }

        self.emit_presented_outputs();
        &self.sampled
    }

    fn rebuild(&mut self, cols: u16, rows: u16) {
        self.cached_size = (cols, rows);
        let built = build_layers(cols, rows, self.seed);
        self.bg_stars = built.bg_stars;
        self.static_nebula = built.static_nebula;
        self.river_dust = built.river_dust;
        self.river_gems = built.river_gems;

        let cells = usize::from(cols) * usize::from(rows);
        self.braille_masks.resize(cells, 0);
        self.braille_lumas.resize(cells, 0.0);
        self.braille_tones.resize(cells, 0.0);
        self.star_slots.resize(cells, None);
    }

    fn collect_outputs(&mut self, area: Rect) {
        let width_cells = usize::from(area.width);
        for &idx in &self.touched_braille {
            let mask = self.braille_masks[idx];
            let luma_f = self.braille_lumas[idx];
            let tone_f = self.braille_tones[idx];
            if mask == 0 || luma_f < MIN_BRAILLE_LUMA {
                continue;
            }
            let col_off = u16::try_from(idx % width_cells).unwrap_or(0);
            let row_off = u16::try_from(idx / width_cells).unwrap_or(0);
            self.sampled.braille.push(BrailleCell {
                col: area.x.saturating_add(col_off),
                row: area.y.saturating_add(row_off),
                mask,
                luma: quantize_nearest(f32_to_u8_clamped(luma_f.round()), BRAILLE_LUMA_QUANT_STEP),
                tone: quantize_nearest(
                    f32_to_u8_clamped((tone_f * 255.0).round()),
                    TONE_QUANT_STEP,
                ),
            });
        }

        for &idx in &self.touched_stars {
            if let Some(slot) = self.star_slots[idx] {
                self.sampled.stars.push(slot);
            }
        }
    }
}
