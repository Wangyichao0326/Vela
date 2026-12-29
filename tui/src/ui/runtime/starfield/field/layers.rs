//! Sampling passes for static nebula, flowing river dust, background stars, and gems.

use std::f32::consts::TAU;

use ratatui::layout::Rect;

use super::super::noise::{evaluate_river_point, f32_to_u8_clamped, f32_to_u16_bounded};
use super::super::{SampledStar, StarTier, StarfieldMask};
use super::diff::quantize_nearest;
use super::raster::{
    BrailleBuffers, DotSplat, deposit_braille_dot, insert_star_slot, place_braille_mote,
    splat_star_halo,
};
use super::{FieldBuffers, MIN_BRAILLE_LUMA, MIN_STAR_LUMA, STAR_LUMA_QUANT_STEP, TONE_QUANT_STEP};

const STATIC_NEBULA_CELL_MAX_DOTS: u32 = 2;

impl FieldBuffers {
    pub(super) fn sample_static_nebula(&mut self, area: Rect, safe_zone: StarfieldMask) {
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

    pub(super) fn sample_river_dust(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: StarfieldMask,
    ) {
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

    pub(super) fn sample_bg_stars(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: StarfieldMask,
    ) {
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

    pub(super) fn sample_river_gems(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: StarfieldMask,
    ) {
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
}
