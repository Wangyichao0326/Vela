//! Stratified sky background and flowing river particle builders (`afterword` aesthetic).

use std::f32::consts::TAU;

use fastrand::Rng;

use super::field::{BgStar, RiverDust, RiverGem, StaticNebulaDot};
use super::noise::{BRAILLE_DOT_BITS, evaluate_river_point, f32_to_u16_bounded, sample_gaussian};
use super::{StarTier, VELA_CONSTELLATION, ViewportDensityTier};

const MAX_STATIC_NEBULA_DOTS: usize = 4_200;
const MAX_FLOWING_DUST_PARTICLES: usize = 580;
const MAX_RIVER_GEMS: usize = 84;
const MIN_STATIC_NEBULA_LUMA: f32 = 28.0;
pub(super) struct BuiltLayers {
    pub bg_stars: Vec<BgStar>,
    pub static_nebula: Vec<StaticNebulaDot>,
    pub river_dust: Vec<RiverDust>,
    pub river_gems: Vec<RiverGem>,
}

pub(super) fn build_layers(cols: u16, rows: u16, seed: u64) -> BuiltLayers {
    let tier = ViewportDensityTier::classify(cols, rows);
    let mut rng = Rng::with_seed(seed ^ (u64::from(cols) << 16) ^ u64::from(rows));

    let bg_stars = build_background_stars(cols, rows, tier, &mut rng);
    let static_nebula = build_static_nebula(cols, rows, tier, &mut rng);
    let river_dust = build_river_dust(cols, rows, tier, &mut rng);
    let river_gems = build_river_gems(cols, rows, tier, &mut rng);
    BuiltLayers {
        bg_stars,
        static_nebula,
        river_dust,
        river_gems,
    }
}

fn build_background_stars(
    cols: u16,
    rows: u16,
    tier: ViewportDensityTier,
    rng: &mut Rng,
) -> Vec<BgStar> {
    let (grid_cols, grid_rows) = bg_grid_for_tier(tier);
    let mut out = Vec::with_capacity(usize::from(grid_cols) * usize::from(grid_rows));
    if cols < 4 || rows < 4 {
        return out;
    }

    for gy in 0..grid_rows {
        for gx in 0..grid_cols {
            let jitter_x = 0.2 + rng.f32() * 0.6;
            let jitter_y = 0.2 + rng.f32() * 0.6;
            let u = (f32::from(gx) + jitter_x) / f32::from(grid_cols);
            let v = (f32::from(gy) + jitter_y) / f32::from(grid_rows);

            let col = f32_to_u16_bounded((u * f32::from(cols)).floor(), cols.saturating_sub(1));
            let row = f32_to_u16_bounded((v * f32::from(rows)).floor(), rows.saturating_sub(1));
            let cluster = 0.72 + 0.28 * ((u * 8.1).sin() * (v * 6.7).cos() * 0.5 + 0.5);
            if rng.f32() > cluster {
                continue;
            }
            let star_tier = StarTier::L0;
            let base_luma = 74.0 + rng.f32() * 58.0;

            out.push(BgStar {
                col,
                row,
                tier: star_tier,
                base_luma,
                phase: rng.f32() * TAU,
                twinkle_hz: 0.025 + rng.f32() * 0.035,
                tone: 0.28 + rng.f32() * 0.52,
            });
        }
    }
    out
}

fn build_static_nebula(
    cols: u16,
    rows: u16,
    tier: ViewportDensityTier,
    rng: &mut Rng,
) -> Vec<StaticNebulaDot> {
    if cols < 2 || rows < 2 {
        return Vec::new();
    }
    let cells = usize::from(cols) * usize::from(rows);
    let count = static_nebula_count(tier, cells);
    let mut out = Vec::with_capacity(count);
    let width_f = f32::from(cols);
    let height_f = f32::from(rows);
    let max_sub_x = cols.saturating_mul(2).saturating_sub(1);
    let max_sub_y = rows.saturating_mul(4).saturating_sub(1);

    for _ in 0..count {
        let is_core = rng.f32() < 0.58;
        let spread = if is_core { 0.095 } else { 0.25 };
        let v_off = (sample_gaussian(rng) * spread).clamp(-0.49, 0.49);
        let depth = rng.f32();
        let u0 = rng.f32();
        let raw_luma = 58.0 + rng.f32() * 54.0;
        let tone = 0.14 + rng.f32() * 0.42;

        let (u, v, river_atten) = evaluate_river_point(u0, v_off, depth, 0.0, 0.0);
        if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || river_atten <= 0.01 {
            continue;
        }
        let base_luma = raw_luma * river_atten;
        if base_luma < MIN_STATIC_NEBULA_LUMA {
            continue;
        }

        let ix = f32_to_u16_bounded((u * width_f * 2.0).floor(), max_sub_x);
        let iy = f32_to_u16_bounded((v * height_f * 4.0).floor(), max_sub_y);
        let col = ix / 2;
        let row = iy / 4;
        let dot_bit = BRAILLE_DOT_BITS[usize::from(ix % 2)][usize::from(iy % 4)];
        out.push(StaticNebulaDot {
            cell_idx: usize::from(row) * usize::from(cols) + usize::from(col),
            col,
            row,
            dot_bit,
            base_luma,
            tone,
        });
    }
    out
}

fn build_river_dust(
    cols: u16,
    rows: u16,
    tier: ViewportDensityTier,
    rng: &mut Rng,
) -> Vec<RiverDust> {
    let cells = usize::from(cols) * usize::from(rows);
    let count = river_dust_count(tier, cells);
    let mut out = Vec::with_capacity(count);
    let parallax = parallax_for_tier(tier);

    for idx in 0..count {
        let is_core = rng.f32() < 0.68;
        let spread = if is_core { 0.072 } else { 0.20 };
        let v_off = (sample_gaussian(rng) * spread).clamp(-0.49, 0.49);
        let depth = rng.f32();
        let is_spark = (idx % 4) == 0;
        let base_luma = if is_spark {
            168.0 + rng.f32() * 64.0
        } else {
            106.0 + rng.f32() * 54.0
        };
        let tone = if is_spark {
            0.72 + rng.f32() * 0.28
        } else {
            0.30 + rng.f32() * 0.44
        };

        out.push(RiverDust {
            u0: rng.f32(),
            v_off,
            depth,
            speed: (0.014 + depth * 0.008) * parallax,
            base_luma,
            tone,
        });
    }
    out
}

fn build_river_gems(
    cols: u16,
    rows: u16,
    tier: ViewportDensityTier,
    rng: &mut Rng,
) -> Vec<RiverGem> {
    let cells = usize::from(cols) * usize::from(rows);
    let fixed_count = if matches!(tier, ViewportDensityTier::ExtremeNarrow) {
        0
    } else {
        VELA_CONSTELLATION.len()
    };
    let count = river_gem_count(tier, cells).max(fixed_count);
    let mut out = Vec::with_capacity(count);
    let parallax = parallax_for_tier(tier);

    for idx in 0..count {
        let sign = if (idx % 2) == 0 { 1.0 } else { -1.0 };
        let v_off = sign * (0.035 + rng.f32().powf(1.2) * 0.21);
        let depth = rng.f32();
        let (star_tier, fixed_u, fixed_v) = VELA_CONSTELLATION.get(idx).map_or(
            (StarTier::L0, 0.0, 0.0),
            |&(fixed_u, fixed_v, star_tier)| (star_tier, fixed_u, fixed_v),
        );

        let base_luma = match star_tier {
            StarTier::L0 => 142.0 + rng.f32() * 40.0,
            StarTier::L1 => 190.0 + rng.f32() * 42.0,
            StarTier::L2 => 238.0 + rng.f32() * 17.0,
        };
        let tone = match star_tier {
            StarTier::L0 => 0.55 + rng.f32() * 0.30,
            StarTier::L1 => 0.72 + rng.f32() * 0.25,
            StarTier::L2 => 0.88 + rng.f32() * 0.12,
        };

        out.push(RiverGem {
            u0: rng.f32(),
            v_off,
            fixed_u,
            fixed_v,
            depth,
            speed: (0.017 + depth * 0.008) * parallax,
            phase: depth * 40.0 + rng.f32() * TAU,
            tier: star_tier,
            base_luma,
            tone,
        });
    }
    out
}

const fn bg_grid_for_tier(tier: ViewportDensityTier) -> (u16, u16) {
    match tier {
        ViewportDensityTier::ExtremeNarrow => (5, 3),
        ViewportDensityTier::Compact => (12, 7),
        ViewportDensityTier::Standard => (19, 12),
        ViewportDensityTier::Wide => (24, 14),
    }
}

const fn static_nebula_count(tier: ViewportDensityTier, cells: usize) -> usize {
    let raw = match tier {
        ViewportDensityTier::ExtremeNarrow => {
            let n = cells * 120 / 1000;
            if n > 64 { 64 } else { n }
        }
        ViewportDensityTier::Compact => cells * 300 / 1000,
        ViewportDensityTier::Standard | ViewportDensityTier::Wide => cells * 420 / 1000,
    };
    if raw > MAX_STATIC_NEBULA_DOTS {
        MAX_STATIC_NEBULA_DOTS
    } else {
        raw
    }
}

const fn river_dust_count(tier: ViewportDensityTier, cells: usize) -> usize {
    let raw = match tier {
        ViewportDensityTier::ExtremeNarrow => {
            let n = cells * 45 / 1000;
            if n > 24 { 24 } else { n }
        }
        ViewportDensityTier::Compact
        | ViewportDensityTier::Standard
        | ViewportDensityTier::Wide => cells * 120 / 1000,
    };
    if raw > MAX_FLOWING_DUST_PARTICLES {
        MAX_FLOWING_DUST_PARTICLES
    } else {
        raw
    }
}

const fn river_gem_count(tier: ViewportDensityTier, cells: usize) -> usize {
    let raw = match tier {
        ViewportDensityTier::ExtremeNarrow => {
            let n = cells * 4 / 1000;
            if n > 4 { 4 } else { n }
        }
        ViewportDensityTier::Compact | ViewportDensityTier::Wide => cells * 9 / 1000,
        ViewportDensityTier::Standard => cells * 10 / 1000,
    };
    if raw > MAX_RIVER_GEMS {
        MAX_RIVER_GEMS
    } else {
        raw
    }
}

const fn parallax_for_tier(tier: ViewportDensityTier) -> f32 {
    if matches!(tier, ViewportDensityTier::Wide) {
        1.10
    } else {
        1.0
    }
}
