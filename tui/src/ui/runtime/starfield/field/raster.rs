//! Braille sub-cell splatting, star halo deposition, and safe-rect attenuation helpers.

use ratatui::layout::Rect;

use super::super::noise::{BRAILLE_DOT_BITS, f32_to_u16_bounded};
use super::super::{SafeRect, SampledStar, StarfieldMask};
use super::MIN_BRAILLE_LUMA;

const PERCEPTUAL_GAMMA: f32 = 0.65;
const FLOWING_CELL_MAX_DOTS: u32 = 4;

pub(super) fn combined_safe_rect_attenuation(safe_rects: &[SafeRect], col: f32, row: f32) -> f32 {
    safe_rects
        .iter()
        .fold(1.0_f32, |acc, rect| acc.min(rect.attenuation(col, row)))
}

pub(super) fn splat_star_halo(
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

pub(super) struct BrailleBuffers<'a> {
    pub masks: &'a mut [u8],
    pub lumas: &'a mut [f32],
    pub tones: &'a mut [f32],
    pub touched: &'a mut Vec<usize>,
}

#[derive(Clone, Copy)]
pub(super) struct DotSplat {
    pub idx: usize,
    pub bit: u8,
    pub max_dots: u32,
    pub luma: f32,
    pub tone: f32,
    pub additive: bool,
}

pub(super) fn deposit_braille_dot(bufs: &mut BrailleBuffers<'_>, dot: DotSplat) {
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

pub(super) fn place_braille_mote(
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

pub(super) fn insert_star_slot(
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
