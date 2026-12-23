//! Deterministic flowing star river (`afterword` shader aesthetic) and stratified sky.

mod builder;
mod field;
mod noise;

use ratatui::layout::Rect;

use crate::ui::theme::ColorDepth;

use self::field::FieldBuffers;

/// Default seed for production welcome screen starfield generation.
pub const DEFAULT_STARFIELD_SEED: u64 = 0x5645_4C41_5354_4152;

/// Strict star scale hierarchy (`<= 1/3` cursor height, refined micro-points).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StarTier {
    /// `·` micro dust (`~1/8` cursor height).
    L0,
    /// `∙` static Vela constellation star (`~1/5` cursor height).
    L1,
    /// Bright Vela constellation star using the rounded `∙` glyph and a halo.
    L2,
}

/// Normalized `(x, y, tier)` points outlining the central Vela constellation.
pub const VELA_CONSTELLATION: [(f32, f32, StarTier); 10] = [
    (0.277, 0.621, StarTier::L2),
    (0.301, 0.562, StarTier::L1),
    (0.350, 0.309, StarTier::L1),
    (0.521, 0.205, StarTier::L2),
    (0.616, 0.304, StarTier::L1),
    (0.830, 0.473, StarTier::L2),
    (0.710, 0.646, StarTier::L1),
    (0.693, 0.710, StarTier::L1),
    (0.576, 0.720, StarTier::L2),
    (0.468, 0.728, StarTier::L1),
];

/// Viewport density quantization tier (`welcome_screen.md §2.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewportDensityTier {
    /// `cols < 40` or `rows < 12`.
    ExtremeNarrow,
    /// `cols < 90` or `rows < 28`.
    Compact,
    /// `90 <= cols < 160` and `28 <= rows < 45`.
    Standard,
    /// `cols >= 160` and `rows >= 45`.
    Wide,
}

impl ViewportDensityTier {
    /// Classifies `(cols, rows)` into one of four responsive tiers.
    #[must_use]
    pub const fn classify(cols: u16, rows: u16) -> Self {
        if cols < 40 || rows < 12 {
            Self::ExtremeNarrow
        } else if cols < 90 || rows < 28 {
            Self::Compact
        } else if cols >= 160 && rows >= 45 {
            Self::Wide
        } else {
            Self::Standard
        }
    }
}

/// Aggregated Braille `2×4` sub-pixel flowing stardust cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrailleCell {
    /// Zero-based column inside viewport.
    pub col: u16,
    /// Zero-based row inside viewport.
    pub row: u16,
    /// Standard Unicode Braille dot bitmask (`0x01..=0xFF`, `U+2800 + mask`).
    pub mask: u8,
    /// Attenuated grayscale luminance (`0..=255`).
    pub luma: u8,
    /// Restrained slate-blue to ice-silver-white tone factor (`0..=255`).
    pub tone: u8,
}

/// Sampled discrete star output (`·`, `∙`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledStar {
    /// Zero-based column inside viewport.
    pub col: u16,
    /// Zero-based row inside viewport.
    pub row: u16,
    /// Visual star tier.
    pub tier: StarTier,
    /// Attenuated grayscale luminance (`0..=255`).
    pub luma: u8,
    /// Restrained slate-blue to ice-silver-white tone factor (`0..=255`).
    pub tone: u8,
}

/// Combined sampled output containing both the Braille river dust layer and foreground stars.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SampledStarfield {
    /// Sub-pixel `2×4` Braille flowing stardust cells.
    pub braille: Vec<BrailleCell>,
    /// Stratified background stars and prominent flowing river stars.
    pub stars: Vec<SampledStar>,
}

/// Safe-zone ellipse protecting the center composer text from background stars.
#[derive(Debug, Clone, Copy)]
pub struct SafeZone {
    /// Center column.
    pub center_x: f32,
    /// Center row.
    pub center_y: f32,
    /// Horizontal semi-axis in columns.
    pub radius_x: f32,
    /// Vertical semi-axis in rows.
    pub radius_y: f32,
}

impl SafeZone {
    /// Computes smooth Hermite attenuation factor in `0.0..=1.0` (`0.0` inner lane, `1.0` outside).
    #[must_use]
    pub fn attenuation(&self, col: f32, row: f32) -> f32 {
        let rx = self.radius_x.max(1.0);
        let ry = self.radius_y.max(1.0);
        let dx = (col - self.center_x) / rx;
        let dy = (row - self.center_y) / ry;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist <= 0.55 {
            0.0
        } else if dist >= 1.45 {
            1.0
        } else {
            let t = (dist - 0.55) / 0.90;
            t * t * (3.0 - 2.0 * t)
        }
    }
}

/// Rectangular feathered safe zone keeping starfield dots clear of inline popups.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SafeRect {
    /// Left column inclusive (screen coordinates).
    pub left: f32,
    /// Top row inclusive.
    pub top: f32,
    /// Right column exclusive.
    pub right: f32,
    /// Bottom row exclusive.
    pub bottom: f32,
    /// Horizontal feather radius outside the padded core.
    pub feather_x: f32,
    /// Vertical feather radius outside the padded core.
    pub feather_y: f32,
}

impl SafeRect {
    /// Builds a feathered exclusion box around an inline completion popup `rect`.
    #[must_use]
    pub fn around_popup(rect: Rect) -> Self {
        Self {
            left: f32::from(rect.x),
            top: f32::from(rect.y),
            right: f32::from(rect.right()),
            bottom: f32::from(rect.bottom()),
            feather_x: 3.5,
            feather_y: 1.8,
        }
    }

    /// Computes smooth Hermite attenuation factor in `0.0..=1.0` (`0.0` inside core, `1.0` outside).
    #[must_use]
    pub fn attenuation(&self, col: f32, row: f32) -> f32 {
        let pad_x = 1.0_f32;
        let pad_y = 0.45_f32;
        let core_left = self.left - pad_x;
        let core_right = self.right + pad_x;
        let core_top = self.top - pad_y;
        let core_bottom = self.bottom + pad_y;

        let dx = if col < core_left {
            core_left - col
        } else if col > core_right {
            col - core_right
        } else {
            0.0
        };
        let dy = if row < core_top {
            core_top - row
        } else if row > core_bottom {
            row - core_bottom
        } else {
            0.0
        };
        if dx == 0.0 && dy == 0.0 {
            return 0.0;
        }
        let nx = dx / self.feather_x.max(0.5);
        let ny = dy / self.feather_y.max(0.5);
        let dist = (nx * nx + ny * ny).sqrt();
        if dist >= 1.0 {
            1.0
        } else {
            dist * dist * (3.0 - 2.0 * dist)
        }
    }
}

/// Combined circular composer safe zone and optional rectangular popup safe zone.
#[derive(Debug, Clone, Copy)]
pub struct StarfieldMask {
    /// Elliptical safe zone around the welcome composer.
    pub zone: SafeZone,
    /// Optional feathered rectangular safe zone around an active inline popup.
    pub popup: Option<SafeRect>,
}

impl StarfieldMask {
    /// Computes combined attenuation factor (`min` of circular and popup safe zones).
    #[must_use]
    pub fn attenuation(&self, col: f32, row: f32) -> f32 {
        let base = self.zone.attenuation(col, row);
        match self.popup {
            Some(rect) => base.min(rect.attenuation(col, row)),
            None => base,
        }
    }
}

/// Deterministic starfield particle field cached per viewport dimension.
#[derive(Debug, Clone)]
pub struct StarfieldField {
    buffers: FieldBuffers,
}

impl Default for StarfieldField {
    fn default() -> Self {
        Self::with_seed(DEFAULT_STARFIELD_SEED)
    }
}

impl StarfieldField {
    /// Creates a starfield generator with an explicit deterministic seed.
    #[must_use]
    pub const fn with_seed(seed: u64) -> Self {
        Self {
            buffers: FieldBuffers::new(seed),
        }
    }

    /// Rebuilds layers if `(width, height)` changed and samples the starfield at `elapsed_secs`.
    pub fn sample(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: SafeZone,
    ) -> &SampledStarfield {
        self.buffers.sample_into(area, elapsed_secs, safe_zone)
    }

    /// Samples the full-screen starfield smoothly with an age-fair wire-byte budget so frames
    /// stay below PTY/multiplexer split limits without sacrificing full-viewport refresh rate.
    pub fn sample_smooth(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        safe_zone: SafeZone,
        depth: ColorDepth,
    ) -> &SampledStarfield {
        self.buffers
            .sample_smooth_into(area, elapsed_secs, safe_zone, depth)
    }

    /// Samples the full-screen starfield smoothly with a [`StarfieldMask`].
    pub fn sample_smooth_masked(
        &mut self,
        area: Rect,
        elapsed_secs: f32,
        mask: StarfieldMask,
        depth: ColorDepth,
    ) -> &SampledStarfield {
        self.buffers
            .sample_smooth_masked_into(area, elapsed_secs, mask, depth)
    }

    /// Samples static, restrained deep-space stars for the Workspace (`empty_mode` or
    /// peripheral flanks outside `safe_rects`).
    pub fn sample_workspace_afterglow(
        &mut self,
        area: Rect,
        empty_mode: bool,
        safe_rects: &[SafeRect],
    ) -> &SampledStarfield {
        self.buffers
            .sample_workspace_afterglow_into(area, empty_mode, safe_rects)
    }
}

#[cfg(test)]
mod tests {
    use super::noise::{evaluate_river_point, river_center_v};
    use super::*;

    fn unmasked_safe_zone() -> SafeZone {
        SafeZone {
            center_x: -100.0,
            center_y: -100.0,
            radius_x: 1.0,
            radius_y: 1.0,
        }
    }

    #[test]
    fn river_concentrates_braille_dust_along_ascending_bl_tr_curve() {
        let area = Rect::new(0, 0, 120, 36);
        let mut field = StarfieldField::default();
        let sampled = field.sample(area, 0.0, unmasked_safe_zone());
        assert_ne!(sampled.braille.len(), 0);

        let mut on_band = 0_usize;
        let mut off_corner = 0_usize;
        let mut bl_tr_quadrants = 0_usize;
        let mut tl_br_quadrants = 0_usize;
        for cell in &sampled.braille {
            let u = f32::from(cell.col) / f32::from(area.width);
            let v = f32::from(cell.row) / f32::from(area.height);
            let dist = (v - river_center_v(u)).abs();
            if dist <= 0.14 {
                on_band += 1;
            } else if dist >= 0.42 {
                off_corner += 1;
            }
            if (u < 0.35 && v > 0.55) || (u > 0.65 && v < 0.45) {
                bl_tr_quadrants += 1;
            } else if (u < 0.35 && v < 0.35) || (u > 0.65 && v > 0.65) {
                tl_br_quadrants += 1;
            }
        }
        assert!(
            on_band > off_corner * 3,
            "expected curved river band ({on_band}) to exceed far corners ({off_corner})"
        );
        assert!(
            bl_tr_quadrants > tl_br_quadrants * 2,
            "expected ascending BL-to-TR river ({bl_tr_quadrants}) to exceed opposite corners ({tl_br_quadrants})"
        );
    }

    #[test]
    fn river_particles_flow_along_band_and_rift_attenuates_spine() {
        let (u0, _, _) = evaluate_river_point(0.25, 0.08, 0.5, 0.02, 0.0);
        let (u1, _, _) = evaluate_river_point(0.25, 0.08, 0.5, 0.02, 4.0);
        assert!(u1 > u0, "river particle should advance smoothly downstream");

        let (_, _, atten_rift) = evaluate_river_point(0.5, 0.0, 0.0, 0.02, 0.0);
        let (_, _, atten_bank) = evaluate_river_point(0.5, 0.06, 0.0, 0.02, 0.0);
        assert!(
            atten_bank > atten_rift * 3.0,
            "interstellar dust lane ({atten_rift}) should split bright banks ({atten_bank})"
        );
    }

    #[test]
    fn viewport_resize_clears_previous_frame_indices_before_rebuilding() {
        let mut field = StarfieldField::default();
        for area in [
            Rect::new(0, 0, 120, 36),
            Rect::new(0, 0, 32, 12),
            Rect::new(0, 0, 160, 48),
            Rect::new(0, 0, 1, 1),
        ] {
            let sampled = field.sample(area, 1.0, unmasked_safe_zone());
            assert!(
                sampled
                    .braille
                    .iter()
                    .all(|cell| cell.col < area.width && cell.row < area.height)
            );
            assert!(
                sampled
                    .stars
                    .iter()
                    .all(|star| star.col < area.width && star.row < area.height)
            );
        }
    }

    #[test]
    fn stratified_background_stars_spread_across_quadrants() {
        let area = Rect::new(0, 0, 120, 36);
        let mut field = StarfieldField::default();
        let sampled = field.sample(area, 0.0, unmasked_safe_zone());

        let mut quadrants = [0_usize; 4];
        for star in &sampled.stars {
            let qx = usize::from(star.col >= 60);
            let qy = usize::from(star.row >= 18);
            quadrants[qy * 2 + qx] += 1;
        }
        assert!(quadrants.iter().all(|&count| count >= 4));
    }

    #[test]
    fn river_gem_tiers_use_distinct_brightness_levels() {
        let built = super::builder::build_layers(120, 36, DEFAULT_STARFIELD_SEED);
        let mut luma_sum = [0.0_f32; 3];
        let mut counts = [0_usize; 3];
        for gem in built.river_gems {
            let tier_idx = match gem.tier {
                StarTier::L0 => 0,
                StarTier::L1 => 1,
                StarTier::L2 => 2,
            };
            luma_sum[tier_idx] += gem.base_luma;
            counts[tier_idx] += 1;
        }
        assert!(counts.iter().all(|&count| count > 0));

        let mean_luma = [
            luma_sum[0] / f32::from(u16::try_from(counts[0]).unwrap_or(u16::MAX)),
            luma_sum[1] / f32::from(u16::try_from(counts[1]).unwrap_or(u16::MAX)),
            luma_sum[2] / f32::from(u16::try_from(counts[2]).unwrap_or(u16::MAX)),
        ];
        assert!(mean_luma[0] < mean_luma[1] && mean_luma[1] < mean_luma[2]);
    }

    #[test]
    fn larger_river_stars_keep_fixed_positions() {
        let area = Rect::new(0, 0, 120, 36);
        let mut field = StarfieldField::default();
        let safe = unmasked_safe_zone();

        let initial = field
            .sample(area, 0.0, safe)
            .stars
            .iter()
            .filter(|star| matches!(star.tier, StarTier::L1 | StarTier::L2))
            .map(|star| (star.col, star.row))
            .collect::<Vec<_>>();
        let later = field
            .sample(area, 8.0, safe)
            .stars
            .iter()
            .filter(|star| matches!(star.tier, StarTier::L1 | StarTier::L2))
            .map(|star| (star.col, star.row))
            .collect::<Vec<_>>();

        assert_ne!(initial.len(), 0);
        assert_eq!(later, initial);
    }

    #[test]
    fn background_stars_remain_small_and_river_stars_have_luma_tiers() {
        let built = super::builder::build_layers(120, 36, DEFAULT_STARFIELD_SEED);
        assert!(built.bg_stars.iter().all(|star| star.tier == StarTier::L0));
        assert!(built.river_gems.iter().any(|gem| gem.tier == StarTier::L1));
        assert!(built.river_gems.iter().any(|gem| gem.tier == StarTier::L2));
    }

    #[test]
    fn fixed_large_gems_use_stable_positions() {
        let built = super::builder::build_layers(120, 36, DEFAULT_STARFIELD_SEED);
        let fixed = built
            .river_gems
            .iter()
            .filter(|gem| matches!(gem.tier, StarTier::L1 | StarTier::L2))
            .collect::<Vec<_>>();
        assert_eq!(fixed.len(), 10);
        assert_eq!(
            fixed.iter().filter(|gem| gem.tier == StarTier::L2).count(),
            4
        );
        assert!(fixed.iter().all(|gem| (0.27..=0.83).contains(&gem.fixed_u)));
        assert!(fixed.iter().all(|gem| (0.20..=0.73).contains(&gem.fixed_v)));

        let repeated = super::builder::build_layers(120, 36, DEFAULT_STARFIELD_SEED);
        let repeated_positions = repeated
            .river_gems
            .iter()
            .filter(|gem| matches!(gem.tier, StarTier::L1 | StarTier::L2))
            .map(|gem| (gem.fixed_u, gem.fixed_v))
            .collect::<Vec<_>>();
        let fixed_positions = fixed
            .iter()
            .map(|gem| (gem.fixed_u, gem.fixed_v))
            .collect::<Vec<_>>();
        assert_eq!(repeated_positions, fixed_positions);

        let compact = super::builder::build_layers(40, 12, DEFAULT_STARFIELD_SEED);
        assert_eq!(
            compact
                .river_gems
                .iter()
                .filter(|gem| matches!(gem.tier, StarTier::L1 | StarTier::L2))
                .count(),
            10
        );
    }

    #[test]
    fn safe_zone_hermite_attenuation_protects_center_smoothly() {
        let safe = SafeZone {
            center_x: 50.0,
            center_y: 16.0,
            radius_x: 16.0,
            radius_y: 4.0,
        };
        assert!((safe.attenuation(50.0, 16.0) - 0.0).abs() < f32::EPSILON);
        let mid = safe.attenuation(66.0, 16.0);
        assert!(mid > 0.1 && mid < 0.9);
        assert!((safe.attenuation(80.0, 16.0) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn sample_smooth_advances_full_viewport_across_rows_without_scanline_throttling() {
        use std::collections::HashSet;

        let area = Rect::new(0, 0, 120, 36);
        let mut field = StarfieldField::default();
        let safe = unmasked_safe_zone();

        let _ = field.sample_smooth(area, 0.0, safe, ColorDepth::TrueColor);
        let mut prev_stars: Vec<(u16, u16, u8)> = field
            .sample_smooth(area, 0.016, safe, ColorDepth::TrueColor)
            .braille
            .iter()
            .map(|c| (c.col, c.row, c.luma))
            .collect();

        let mut mod_bands_seen = HashSet::new();
        for step in 2..=8_u16 {
            let cur: Vec<(u16, u16, u8)> = field
                .sample_smooth(area, f32::from(step) * 0.016, safe, ColorDepth::TrueColor)
                .braille
                .iter()
                .map(|c| (c.col, c.row, c.luma))
                .collect();
            let prev_set: HashSet<(u16, u16, u8)> = prev_stars.iter().copied().collect();
            let cur_set: HashSet<(u16, u16, u8)> = cur.iter().copied().collect();
            let step_rows: HashSet<u16> = prev_set
                .symmetric_difference(&cur_set)
                .map(|&(_, row, _)| row)
                .collect();
            if step_rows.len() >= 4 {
                mod_bands_seen.extend(step_rows.iter().map(|r| r % 5));
            }
            prev_stars = cur;
        }
        assert!(
            mod_bands_seen.len() >= 3,
            "smooth full-screen updates should advance multiple row bands per tick, got {mod_bands_seen:?}"
        );
    }

    #[test]
    fn sample_smooth_caps_giant_viewport_bursts_and_catches_up_without_starvation() {
        use std::collections::HashSet;

        let area = Rect::new(0, 0, 220, 60);
        let mut field = StarfieldField::default();
        let safe = unmasked_safe_zone();

        let _ = field.sample_smooth(area, 0.0, safe, ColorDepth::TrueColor);
        let mut prev: HashSet<(u16, u16, u8)> = field
            .sample_smooth(area, 0.016, safe, ColorDepth::TrueColor)
            .braille
            .iter()
            .map(|c| (c.col, c.row, c.mask))
            .collect();

        let mut total_changes = 0_usize;
        for step in 2..=12_u16 {
            let cur: HashSet<(u16, u16, u8)> = field
                .sample_smooth(area, f32::from(step) * 0.016, safe, ColorDepth::TrueColor)
                .braille
                .iter()
                .map(|c| (c.col, c.row, c.mask))
                .collect();
            let step_diff = prev.symmetric_difference(&cur).count();
            assert!(
                step_diff <= 420,
                "single tick diff ({step_diff}) should stay within wire budget"
            );
            total_changes += step_diff;
            prev = cur;
        }
        assert!(
            total_changes > 50,
            "giant viewport must continue animating smoothly"
        );
    }

    #[test]
    fn static_nebula_keeps_high_density_with_low_per_frame_delta() {
        use std::collections::HashSet;

        let area = Rect::new(0, 0, 170, 45);
        let mut field = StarfieldField::default();
        let safe = unmasked_safe_zone();

        let frame0: Vec<(u16, u16, u8, u8)> = field
            .sample_smooth(area, 0.0, safe, ColorDepth::TrueColor)
            .braille
            .iter()
            .map(|c| (c.col, c.row, c.mask, c.luma))
            .collect();
        assert!(
            frame0.len() >= 1400,
            "static nebula + flowing stream should sustain dense Braille sky, got {}",
            frame0.len()
        );

        let frame1: Vec<(u16, u16, u8, u8)> = field
            .sample_smooth(area, 0.016, safe, ColorDepth::TrueColor)
            .braille
            .iter()
            .map(|c| (c.col, c.row, c.mask, c.luma))
            .collect();
        let s0: HashSet<_> = frame0.into_iter().collect();
        let s1: HashSet<_> = frame1.into_iter().collect();
        let diff_entries = s0.symmetric_difference(&s1).count();
        assert!(
            diff_entries > 20 && diff_entries < 320,
            "expected compact per-frame delta despite dense sky, got {diff_entries}"
        );
    }
}
