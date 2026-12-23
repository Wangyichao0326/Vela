//! Deterministic river trajectory math, Gaussian sampling, and smoothstep helpers.

use std::f32::consts::TAU;

use fastrand::Rng;

/// Unicode Braille dot bitmasks indexed by `[sub_x (0..2)][sub_y (0..4)]`.
pub const BRAILLE_DOT_BITS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

/// Computes the vertical normalized center `v` (`0.0` top .. `1.0` bottom) along the
/// ascending bottom-left to top-right S-curved river (`afterword` shader path).
#[must_use]
pub fn river_center_v(u: f32) -> f32 {
    let nx = u * 2.0 - 1.0;
    let bend = (nx * 2.1).sin() * 0.12;
    let y_ndc = nx * 0.62 - 0.12 + bend;
    0.5 - 0.5 * y_ndc
}

/// Evaluates `(u, v)` coordinates and dark-rift attenuation along the flowing river.
#[must_use]
pub fn evaluate_river_point(
    u0: f32,
    v_off: f32,
    depth: f32,
    speed: f32,
    elapsed_secs: f32,
) -> (f32, f32, f32) {
    let drift = elapsed_secs * speed;
    let eddy = 0.004 * (elapsed_secs * 0.27 + depth * TAU).sin();
    let progress = (u0 + drift + eddy).rem_euclid(1.0);
    let u = progress * 1.18 - 0.09;
    let nx = u * 2.0 - 1.0;
    let width_mod = 1.0 + 0.30 * (nx * 3.0 + elapsed_secs * 0.035).sin();
    let flow_warp = 0.0045 * (nx * 5.2 + elapsed_secs * 0.18 + depth * TAU).sin()
        + 0.002 * (nx * 10.7 - elapsed_secs * 0.11 + v_off * 24.0).sin();
    let v = river_center_v(u) + v_off * width_mod + flow_warp;

    // Interstellar dark dust lane splitting the dense core stream into twin glowing banks.
    let lane = v_off - 0.011 * (nx * 9.0 + depth * 2.0).sin();
    let rift_fade = 0.14 + 0.86 * smoothstep(0.008, 0.042, lane.abs());
    let edge_fade = smoothstep(0.0, 0.06, progress) * (1.0 - smoothstep(0.94, 1.0, progress));

    (u, v, rift_fade * edge_fade)
}

/// Samples a standard normal variable via Box-Muller transform.
#[must_use]
pub fn sample_gaussian(rng: &mut Rng) -> f32 {
    let u1 = rng.f32().max(1e-5);
    let u2 = rng.f32();
    (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
}

/// Hermite smoothstep interpolation in `0.0..=1.0`.
#[must_use]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = (edge1 - edge0).max(1e-6);
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Converts a floating-point coordinate to a bounded `u16`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#[must_use]
pub fn f32_to_u16_bounded(value: f32, max: u16) -> u16 {
    value.clamp(0.0, f32::from(max)) as u16
}

/// Clamps a floating-point luminance/tone into `0..=255`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#[must_use]
pub fn f32_to_u8_clamped(value: f32) -> u8 {
    value.clamp(0.0, 255.0) as u8
}
