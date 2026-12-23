//! Flowing star river, stratified background stars, and additive-like Braille splatting.

use std::f32::consts::TAU;

use ratatui::layout::Rect;

use crate::ui::theme::ColorDepth;

use super::builder::build_layers;
use super::noise::{BRAILLE_DOT_BITS, evaluate_river_point, f32_to_u8_clamped, f32_to_u16_bounded};
use super::{
    BrailleCell, SafeRect, SafeZone, SampledStar, SampledStarfield, StarTier, StarfieldMask,
};

const MIN_BRAILLE_LUMA: f32 = 28.0;
const MIN_STAR_LUMA: f32 = 34.0;
const PERCEPTUAL_GAMMA: f32 = 0.65;
const BRAILLE_LUMA_QUANT_STEP: u8 = 36;
const STAR_LUMA_QUANT_STEP: u8 = 28;
const TONE_QUANT_STEP: u8 = 128;
const STATIC_NEBULA_CELL_MAX_DOTS: u32 = 2;
const FLOWING_CELL_MAX_DOTS: u32 = 4;
const MAX_STARFIELD_WIRE_BYTES: usize = 3_150;
const WIRE_OVERHEAD_BYTES: usize = 160;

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

    fn populate_target_cells(&mut self, area: Rect, width_cells: usize, cell_count: usize) {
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

    fn commit_budgeted_diffs(&mut self, width_cells: usize, depth: ColorDepth) {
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

    fn emit_presented_outputs(&mut self) {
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

    fn sample_static_nebula(&mut self, area: Rect, safe_zone: StarfieldMask) {
        let area_x = f32::from(area.x);
        let area_y = f32::from(area.y);
        let mut bufs = BrailleBuffers {
            masks: &mut self.braille_masks,
            lumas: &mut self.braille_lumas,
            tones: &mut self.braille_tones,
            touched: &mut self.touched_braille,
        };
        for dot in &self.static_nebula {
            let safe_att = safe_zone.attenuation(
                area_x + f32::from(dot.col) + 0.5,
                area_y + f32::from(dot.row) + 0.5,
            );
            if safe_att <= 0.08 {
                continue;
            }
            let luma = dot.base_luma * safe_att;
            if luma < MIN_BRAILLE_LUMA {
                continue;
            }
            deposit_braille_dot(
                &mut bufs,
                DotSplat {
                    idx: dot.cell_idx,
                    bit: dot.dot_bit,
                    max_dots: STATIC_NEBULA_CELL_MAX_DOTS,
                    luma,
                    tone: dot.tone,
                    additive: false,
                },
            );
        }
    }

    fn sample_river_dust(&mut self, area: Rect, elapsed_secs: f32, safe_zone: StarfieldMask) {
        let cols = area.width;
        let rows = area.height;
        let width_f = f32::from(cols);
        let height_f = f32::from(rows);

        for dust in &self.river_dust {
            let (u, v, river_atten) =
                evaluate_river_point(dust.u0, dust.v_off, dust.depth, dust.speed, elapsed_secs);
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || river_atten <= 0.01 {
                continue;
            }

            let pos_x = u * width_f;
            let pos_y = v * height_f;
            let safe_att =
                safe_zone.attenuation(f32::from(area.x) + pos_x, f32::from(area.y) + pos_y);
            if safe_att <= 0.08 {
                continue;
            }

            let luma = dust.base_luma * river_atten * safe_att;
            if luma < MIN_BRAILLE_LUMA {
                continue;
            }

            place_braille_mote(
                (pos_x, pos_y),
                (cols, rows),
                luma,
                dust.tone,
                &mut BrailleBuffers {
                    masks: &mut self.braille_masks,
                    lumas: &mut self.braille_lumas,
                    tones: &mut self.braille_tones,
                    touched: &mut self.touched_braille,
                },
            );
        }
    }

    fn sample_bg_stars(&mut self, area: Rect, elapsed_secs: f32, safe_zone: StarfieldMask) {
        let width_cells = usize::from(area.width);
        for star in &self.bg_stars {
            let abs_x = f32::from(area.x) + f32::from(star.col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(star.row) + 0.5;
            let safe_att = safe_zone.attenuation(abs_x, abs_y);
            if safe_att < 0.40 {
                continue;
            }

            let shimmer = 0.91 + 0.09 * (star.phase + elapsed_secs * star.twinkle_hz * TAU).sin();
            let luma_f = star.base_luma * shimmer * safe_att;
            if luma_f < MIN_STAR_LUMA {
                continue;
            }

            let idx = usize::from(star.row) * width_cells + usize::from(star.col);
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
                idx,
                candidate,
                &mut self.touched_stars,
            );
        }
    }

    fn sample_river_gems(&mut self, area: Rect, elapsed_secs: f32, safe_zone: StarfieldMask) {
        let width_f = f32::from(area.width);
        let height_f = f32::from(area.height);
        let width_cells = usize::from(area.width);

        for gem in &self.river_gems {
            let (u, v, river_atten) = if gem.tier == StarTier::L0 {
                evaluate_river_point(gem.u0, gem.v_off, gem.depth, gem.speed, elapsed_secs)
            } else {
                (gem.fixed_u, gem.fixed_v, 1.0)
            };
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || river_atten <= 0.05 {
                continue;
            }

            let pos_x = u * width_f;
            let pos_y = v * height_f;
            let safe_att =
                safe_zone.attenuation(f32::from(area.x) + pos_x, f32::from(area.y) + pos_y);
            if safe_att < 0.45 {
                continue;
            }

            let shimmer = 0.94 + 0.06 * (elapsed_secs * 0.42 + gem.phase).sin();
            let luma_f = gem.base_luma * shimmer * river_atten * safe_att;
            if luma_f < MIN_STAR_LUMA {
                continue;
            }

            let col = f32_to_u16_bounded(pos_x.floor(), area.width.saturating_sub(1));
            let row = f32_to_u16_bounded(pos_y.floor(), area.height.saturating_sub(1));
            let idx = usize::from(row) * width_cells + usize::from(col);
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
                idx,
                candidate,
                &mut self.touched_stars,
            );
            if gem.tier == StarTier::L2 {
                splat_star_halo(
                    (pos_x, pos_y),
                    area,
                    safe_zone,
                    gem.tone,
                    &mut BrailleBuffers {
                        masks: &mut self.braille_masks,
                        lumas: &mut self.braille_lumas,
                        tones: &mut self.braille_tones,
                        touched: &mut self.touched_braille,
                    },
                );
            }
        }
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

fn combined_safe_rect_attenuation(safe_rects: &[SafeRect], col: f32, row: f32) -> f32 {
    safe_rects
        .iter()
        .fold(1.0_f32, |acc, rect| acc.min(rect.attenuation(col, row)))
}

fn splat_star_halo(
    pos: (f32, f32),
    area: Rect,
    safe_zone: StarfieldMask,
    tone: f32,
    bufs: &mut BrailleBuffers<'_>,
) {
    let (x, y) = pos;
    let rings = [(0.55, 0.38, 72.0), (1.1, 0.75, 44.0)];
    for (offset_x, offset_y, luma) in rings {
        for (dx, dy) in [
            (-offset_x, 0.0),
            (offset_x, 0.0),
            (0.0, -offset_y),
            (0.0, offset_y),
        ] {
            let halo_x = x + dx;
            let halo_y = y + dy;
            if halo_x < 0.0
                || halo_x >= f32::from(area.width)
                || halo_y < 0.0
                || halo_y >= f32::from(area.height)
            {
                continue;
            }
            let safe_att =
                safe_zone.attenuation(f32::from(area.x) + halo_x, f32::from(area.y) + halo_y);
            if safe_att <= 0.08 {
                continue;
            }
            splat_braille_mote(
                (halo_x, halo_y),
                (area.width, area.height),
                luma * safe_att,
                tone,
                bufs,
            );
        }
    }
}

struct BrailleBuffers<'a> {
    masks: &'a mut [u8],
    lumas: &'a mut [f32],
    tones: &'a mut [f32],
    touched: &'a mut Vec<usize>,
}

#[derive(Clone, Copy)]
struct DotSplat {
    idx: usize,
    bit: u8,
    max_dots: u32,
    luma: f32,
    tone: f32,
    additive: bool,
}

fn deposit_braille_dot(bufs: &mut BrailleBuffers<'_>, dot: DotSplat) {
    let Some(mask_slot) = bufs.masks.get_mut(dot.idx) else {
        return;
    };
    if *mask_slot == 0 {
        bufs.touched.push(dot.idx);
    }
    if (*mask_slot & dot.bit) == 0 && mask_slot.count_ones() >= dot.max_dots {
        return;
    }
    *mask_slot |= dot.bit;
    if let Some(luma_slot) = bufs.lumas.get_mut(dot.idx) {
        let next_luma = if dot.additive {
            let hi = (*luma_slot).max(dot.luma);
            let lo = (*luma_slot).min(dot.luma);
            hi + 0.20 * lo
        } else {
            (*luma_slot).max(dot.luma)
        };
        *luma_slot = next_luma.min(185.0);
    }
    if let Some(tone_slot) = bufs.tones.get_mut(dot.idx) {
        *tone_slot = (*tone_slot).max(dot.tone);
    }
}

fn place_braille_mote(
    pos: (f32, f32),
    dims: (u16, u16),
    luma: f32,
    tone: f32,
    bufs: &mut BrailleBuffers<'_>,
) {
    let (x, y) = pos;
    let (cols, rows) = dims;
    let ix = f32_to_u16_bounded((x * 2.0).floor(), cols.saturating_mul(2).saturating_sub(1));
    let iy = f32_to_u16_bounded((y * 4.0).floor(), rows.saturating_mul(4).saturating_sub(1));
    let col = ix / 2;
    let row = iy / 4;
    let sx = usize::from(ix % 2);
    let sy = usize::from(iy % 4);
    let idx = usize::from(row) * usize::from(cols) + usize::from(col);

    deposit_braille_dot(
        bufs,
        DotSplat {
            idx,
            bit: BRAILLE_DOT_BITS[sx][sy],
            max_dots: FLOWING_CELL_MAX_DOTS,
            luma,
            tone,
            additive: false,
        },
    );
}

fn splat_braille_mote(
    pos: (f32, f32),
    dims: (u16, u16),
    luma: f32,
    tone: f32,
    bufs: &mut BrailleBuffers<'_>,
) {
    let (x, y) = pos;
    let (cols, rows) = dims;
    let gx = x * 2.0;
    let gy = y * 4.0;
    let ix = f32_to_u16_bounded(gx.floor(), cols.saturating_mul(2).saturating_sub(1));
    let iy = f32_to_u16_bounded(gy.floor(), rows.saturating_mul(4).saturating_sub(1));
    let fx = gx - f32::from(ix);
    let fy = gy - f32::from(iy);

    let x_taps = braille_axis_taps(ix, fx, cols.saturating_mul(2), 2);
    let y_taps = braille_axis_taps(iy, fy, rows.saturating_mul(4), 4);

    for &(sub_x, wx) in &x_taps {
        if wx <= 0.0 {
            continue;
        }
        let col = sub_x / 2;
        let sx = usize::from(sub_x % 2);
        for &(sub_y, wy) in &y_taps {
            let weight = wx * wy;
            if weight < 0.16 {
                continue;
            }
            let weighted = luma * weight;
            if weighted < MIN_BRAILLE_LUMA {
                continue;
            }
            let row = sub_y / 4;
            let sy = usize::from(sub_y % 4);
            let idx = usize::from(row) * usize::from(cols) + usize::from(col);
            deposit_braille_dot(
                bufs,
                DotSplat {
                    idx,
                    bit: BRAILLE_DOT_BITS[sx][sy],
                    max_dots: FLOWING_CELL_MAX_DOTS,
                    luma: weighted,
                    tone,
                    additive: true,
                },
            );
        }
    }
}

fn braille_axis_taps(sub_idx: u16, frac: f32, total_sub: u16, cell_sub: u16) -> [(u16, f32); 2] {
    let crosses_cell = (sub_idx % cell_sub) == cell_sub - 1 && sub_idx + 1 < total_sub;
    if crosses_cell {
        [
            (sub_idx, perceptual_weight(1.0 - frac)),
            (sub_idx + 1, perceptual_weight(frac)),
        ]
    } else {
        [(sub_idx, 1.0), (sub_idx, 0.0)]
    }
}

fn perceptual_weight(t: f32) -> f32 {
    t.clamp(0.0, 1.0).powf(PERCEPTUAL_GAMMA)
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

fn quantize_nearest(value: u8, step: u8) -> u8 {
    let v = u16::from(value);
    let s = u16::from(step);
    let rounded = ((v + s / 2) / s) * s;
    u8::try_from(rounded.min(255)).unwrap_or(255)
}

fn insert_star_slot(
    slots: &mut [Option<SampledStar>],
    idx: usize,
    candidate: SampledStar,
    touched: &mut Vec<usize>,
) {
    if let Some(slot) = slots.get_mut(idx) {
        if slot.is_none() {
            touched.push(idx);
        }
        let replace = slot.is_none_or(|prev| candidate.luma > prev.luma);
        if replace {
            *slot = Some(candidate);
        }
    }
}
