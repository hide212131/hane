//! Paper / wall texture of the editor body (Issue #788, phase P1).
//!
//! A procedural, seamlessly tiling lightness field is generated once per
//! (theme, kind, strength, scale factor) and drawn behind the text as a grid of
//! one cached image. Nothing here touches the document, the layout or the
//! caret, and nothing asks for animation frames: scrolling only moves where the
//! tiles are placed.
//!
//! The field is a change of OKLab lightness applied to the editor background,
//! quantized to 1/1024 so that a few dozen colors cover the whole tile. Its
//! amplitude stays inside a fixed budget (`LIGHT_BUDGET` / `DARK_BUDGET`) so
//! that every foreground token keeps its WCAG contrast.

use crate::color::{oklab_to_srgb_f, shift_lightness, to_oklab};
use gpui::{
    App, Bounds, Corners, Element, ElementId, GlobalElementId, IntoElement, LayoutId, Pixels,
    Position, RenderImage, Style, Window, point, px, relative,
};
use hane_session::PaperTextureStrength;
use std::collections::HashMap;
use std::sync::Arc;

/// Logical edge length of one tile.
pub(crate) const TILE_LOGICAL_PX: u32 = 384;
/// The lightness field is stored in steps of 1/1024.
const QUANT_STEPS: f32 = 1024.0;
/// Cycles of the two low-frequency layers per tile (feature size ~128 / 64 px).
const LOW_CYCLES: [u32; 2] = [3, 6];
const SEED_LIGHT: u64 = 0x4a1d_77c3_9be1_02f5;
const SEED_DARK: u64 = 0x91c4_2e68_d0a7_5b13;
/// Largest push an element may need beyond the exact device-pixel position.
const EDGE_EPSILON: f32 = 0.002;

/// Allowed change of lightness against the plain background (3.1.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Budget {
    pub(crate) min: f32,
    pub(crate) max: f32,
    pub(crate) rms: f32,
    /// RMS of the part with a spatial period of 2px or less.
    pub(crate) hf: f32,
    /// RMS of the part with a spatial period of roughly 16-64 logical px (see
    /// `band_rms`). Light themes do not check it.
    pub(crate) band: f32,
}

pub(crate) const LIGHT_BUDGET: Budget = Budget {
    min: -0.022,
    max: 0.016,
    rms: 0.008,
    hf: 0.005,
    band: f32::INFINITY,
};

pub(crate) const DARK_BUDGET: Budget = Budget {
    min: -0.028,
    max: 0.004,
    // 帯域の目標に合わせた場の全体 RMS は強で 0.0133 ある。当初の平均 −0.003 という
    // 見積もりが実測 −0.0075 とずれていたため、上限を 0.010 から 0.014 に改めた。
    rms: 0.014,
    hf: 0.0045,
    band: 0.0085,
};

/// Target amplitude of each layer at the standard strength.
struct Recipe {
    /// RMS of the combined low-frequency mottling.
    mottling_rms: f32,
    /// High-frequency RMS of the fibers; zero means no fibers.
    fiber_hf: f32,
    /// High-frequency RMS of the fine grain.
    grain_hf: f32,
}

const LIGHT_RECIPE: Recipe = Recipe {
    mottling_rms: 0.0028,
    fiber_hf: 0.0022,
    grain_hf: 0.0018,
};

/// Dark themes are shaded as a relief instead (Issue #803): the target band RMS
/// of the field, the lowest shadow and the highest highlight at one strength.
struct ShadingTarget {
    band_rms: f32,
    shadow: f32,
    highlight: f32,
}

/// Indexed by weak / standard / strong. The shadow limits are the knee of the
/// shadow side; they are kept above half the target so the band RMS is reachable
/// while the highlights stay at +0.002.
const DARK_SHADING: [ShadingTarget; 3] = [
    ShadingTarget {
        band_rms: 0.0045,
        shadow: 0.014,
        highlight: 0.002,
    },
    ShadingTarget {
        band_rms: 0.0065,
        // A wider knee also lowers the share of the mean offset in the total
        // RMS, so the standard stays clearly below the strong in amplitude.
        shadow: 0.022,
        highlight: 0.002,
    },
    ShadingTarget {
        band_rms: 0.0080,
        // A wider knee keeps the strong relief out of the tanh plateau, where
        // the shadows stick to the limit and the band energy drops.
        shadow: 0.026,
        highlight: 0.002,
    },
];

fn dark_shading(strength: PaperTextureStrength) -> &'static ShadingTarget {
    match strength {
        PaperTextureStrength::Weak => &DARK_SHADING[0],
        PaperTextureStrength::Standard => &DARK_SHADING[1],
        PaperTextureStrength::Strong => &DARK_SHADING[2],
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TextureKind {
    /// Fine paper in light themes, plaster wall in dark themes.
    Paper,
}

/// What one generated image depends on. The image is regenerated only when the
/// key changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TextureKey {
    pub(crate) dark: bool,
    pub(crate) kind: TextureKind,
    pub(crate) strength: PaperTextureStrength,
    /// The scale factor in hundredths.
    pub(crate) scale_100: u32,
}

impl TextureKey {
    pub(crate) fn new(dark: bool, strength: PaperTextureStrength, scale_factor: f32) -> Self {
        let scale_100 = (scale_factor * 100.0).round().clamp(50.0, 800.0) as u32;
        Self {
            dark,
            kind: TextureKind::Paper,
            strength,
            scale_100,
        }
    }

    /// Edge length of the tile in device pixels.
    pub(crate) fn tile_px(&self) -> usize {
        (f64::from(TILE_LOGICAL_PX) * f64::from(self.scale_100) / 100.0).round() as usize
    }

    fn scale(&self) -> f32 {
        self.scale_100 as f32 / 100.0
    }

    pub(crate) fn budget(&self) -> Budget {
        if self.dark { DARK_BUDGET } else { LIGHT_BUDGET }
    }

    fn seed(&self) -> u64 {
        match self.kind {
            TextureKind::Paper if self.dark => SEED_DARK,
            TextureKind::Paper => SEED_LIGHT,
        }
    }
}

// --- Deterministic noise -------------------------------------------------

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;

/// `[0, 1)` from the top 24 bits.
fn unit(bits: u64) -> f32 {
    (bits >> 40) as f32 / 16_777_216.0
}

/// `[-1, 1)`.
fn signed_unit(bits: u64) -> f32 {
    unit(bits) * 2.0 - 1.0
}

struct Rng(u64);

impl Rng {
    fn next_bits(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(GOLDEN);
        mix(self.0)
    }

    fn unit(&mut self) -> f32 {
        unit(self.next_bits())
    }
}

/// Value noise whose lattice wraps after `cycles` cells, so the field repeats
/// exactly every `n` pixels in both directions.
fn periodic_value_noise(n: usize, cycles: u32, seed: u64) -> Vec<f32> {
    let c = cycles as usize;
    let lattice: Vec<f32> = (0..c * c)
        .map(|i| signed_unit(mix(seed.wrapping_add((i as u64 + 1).wrapping_mul(GOLDEN)))))
        .collect();
    let cell = cycles as f32 / n as f32;
    let axis: Vec<(usize, usize, f32)> = (0..n)
        .map(|p| {
            let u = p as f32 * cell;
            let base = u.floor();
            let t = u - base;
            let t = t * t * (3.0 - 2.0 * t);
            let i0 = base as usize % c;
            (i0, (i0 + 1) % c, t)
        })
        .collect();
    let mut out = Vec::with_capacity(n * n);
    for &(y0, y1, ty) in &axis {
        for &(x0, x1, tx) in &axis {
            let a = lattice[y0 * c + x0];
            let b = lattice[y0 * c + x1];
            let d = lattice[y1 * c + x0];
            let e = lattice[y1 * c + x1];
            let top = a + (b - a) * tx;
            let bottom = d + (e - d) * tx;
            out.push(top + (bottom - top) * ty);
        }
    }
    out
}

/// White noise in `[-1, 1)`.
fn white_noise(n: usize, seed: u64) -> Vec<f32> {
    (0..n * n)
        .map(|i| signed_unit(mix(seed.wrapping_add((i as u64 + 1).wrapping_mul(GOLDEN)))))
        .collect()
}

/// Fine grain with a period of one to two pixels.
fn grain(n: usize, seed: u64) -> Vec<f32> {
    let white = white_noise(n, seed);
    let mut out = Vec::with_capacity(n * n);
    for y in 0..n {
        let below = (y + 1) % n;
        for x in 0..n {
            let right = (x + 1) % n;
            out.push((2.0 * white[y * n + x] + white[y * n + right] + white[below * n + x]) / 4.0);
        }
    }
    out
}

// --- Periodic filtering --------------------------------------------------

/// Circular box blur of the rows with a window of `2 * radius + 1`.
fn box_blur_rows(src: &[f32], n: usize, radius: usize) -> Vec<f32> {
    let width = (2 * radius + 1) as f64;
    let r = radius as isize;
    let wrap = |i: isize| i.rem_euclid(n as isize) as usize;
    let mut out = vec![0.0_f32; n * n];
    for y in 0..n {
        let row = &src[y * n..(y + 1) * n];
        let mut sum: f64 = (-r..=r).map(|k| f64::from(row[wrap(k)])).sum();
        for x in 0..n {
            out[y * n + x] = (sum / width) as f32;
            sum += f64::from(row[wrap(x as isize + r + 1)]) - f64::from(row[wrap(x as isize - r)]);
        }
    }
    out
}

/// Circular box blur of the columns with a window of `2 * radius + 1`.
fn box_blur_columns(src: &[f32], n: usize, radius: usize) -> Vec<f32> {
    let width = (2 * radius + 1) as f64;
    let r = radius as isize;
    let wrap = |i: isize| i.rem_euclid(n as isize) as usize;
    let mut sums = vec![0.0_f64; n];
    for k in -r..=r {
        let row = &src[wrap(k) * n..][..n];
        for (sum, &value) in sums.iter_mut().zip(row) {
            *sum += f64::from(value);
        }
    }
    let mut out = Vec::with_capacity(n * n);
    for y in 0..n {
        out.extend(sums.iter().map(|&sum| (sum / width) as f32));
        let add = &src[wrap(y as isize + r + 1) * n..][..n];
        let sub = &src[wrap(y as isize - r) * n..][..n];
        for ((sum, &a), &s) in sums.iter_mut().zip(add).zip(sub) {
            *sum += f64::from(a) - f64::from(s);
        }
    }
    out
}

/// Gaussian blur of `sigma` device px on the torus, approximated by three
/// circular box blurs per axis. The window is odd, so nothing is shifted.
fn periodic_blur(values: &[f32], n: usize, sigma: f32) -> Vec<f32> {
    let width = ((4.0 * sigma * sigma + 1.0).sqrt().round() as usize) | 1;
    let radius = width / 2;
    let mut current = values.to_vec();
    for _ in 0..3 {
        current = box_blur_columns(&box_blur_rows(&current, n, radius), n, radius);
    }
    current
}

fn mean_and_std(values: &[f32]) -> (f32, f32) {
    let count = values.len() as f64;
    let mean = values.iter().map(|&v| f64::from(v)).sum::<f64>() / count;
    let variance = values
        .iter()
        .map(|&v| (f64::from(v) - mean).powi(2))
        .sum::<f64>()
        / count;
    (mean as f32, variance.sqrt() as f32)
}

/// Zero mean and unit standard deviation (all zeros for a flat field).
fn normalized(values: &[f32]) -> Vec<f32> {
    let (mean, std) = mean_and_std(values);
    if std > 1e-12 {
        values.iter().map(|&v| (v - mean) / std).collect()
    } else {
        vec![0.0; values.len()]
    }
}

/// RMS of the band between `2.5 * scale` and `16 * scale` px (a difference of
/// Gaussians; the mean drops out). With `scale` 1 this passes periods of about
/// 16-64 px.
fn band_rms(values: &[f32], n: usize, scale: f32) -> f32 {
    let fine = periodic_blur(values, n, 2.5 * scale);
    let coarse = periodic_blur(values, n, 16.0 * scale);
    let sum: f64 = fine
        .iter()
        .zip(&coarse)
        .map(|(a, b)| f64::from(a - b).powi(2))
        .sum();
    (sum / values.len() as f64).sqrt() as f32
}

// --- Dark relief ---------------------------------------------------------

/// A height field whose slopes live at periods of about 24-64 px.
fn height_field(n: usize, scale: f32, seed: u64) -> Vec<f32> {
    let broad = normalized(&periodic_blur(&white_noise(n, seed ^ 0x5555), n, 8.0 * scale));
    let fine = normalized(&periodic_blur(&white_noise(n, seed ^ 0x6666), n, 5.0 * scale));
    broad
        .iter()
        .zip(&fine)
        .map(|(a, b)| 0.6 * a + 0.4 * b)
        .collect()
}

/// Shading of `height` lit from the upper left, plus darkened hollows. Zero
/// mean and unit standard deviation.
fn relief_shading(height: &[f32], n: usize, scale: f32) -> Vec<f32> {
    let mut slope = Vec::with_capacity(n * n);
    for y in 0..n {
        let (up, down) = ((y + n - 1) % n, (y + 1) % n);
        for x in 0..n {
            let (left, right) = ((x + n - 1) % n, (x + 1) % n);
            let along = height[y * n + right] - height[y * n + left] + height[down * n + x]
                - height[up * n + x];
            slope.push(along / (2.0 * std::f32::consts::SQRT_2));
        }
    }
    let slope = normalized(&slope);
    let local = periodic_blur(height, n, 16.0 * scale);
    let detail: Vec<f32> = height.iter().zip(&local).map(|(h, l)| h - l).collect();
    let spread = mean_and_std(&detail).1.max(1e-9);
    let combined: Vec<f32> = slope
        .iter()
        .zip(&detail)
        .map(|(s, d)| s + 0.35 * d.min(0.0) / spread)
        .collect();
    normalized(&combined)
}

/// Soft limits: the highlights saturate at `highlight`, the shadows at
/// `shadow`.
fn shape_relief(shade: &[f32], gain: f32, target: &ShadingTarget) -> Vec<f32> {
    shade
        .iter()
        .map(|&s| {
            if s >= 0.0 {
                target.highlight * (gain * s / target.highlight).tanh()
            } else {
                -target.shadow * (gain * -s / target.shadow).tanh()
            }
        })
        .collect()
}

/// The gain that brings the band RMS of the shaped relief to the target. The
/// band is measured on the field that is actually stored (quantized and
/// clamped to the budget), not on the ideal float field. When the target cannot
/// be reached the largest gain is used.
fn fit_gain(
    shade: &[f32],
    n: usize,
    scale: f32,
    target: &ShadingTarget,
    budget: &Budget,
) -> f32 {
    let (mut low, mut high) = (0.0_f32, 64.0_f32);
    for _ in 0..20 {
        let mid = (low + high) / 2.0;
        let stored = dequantize(&quantize(&shape_relief(shade, mid, target), 1.0, budget));
        let measured = band_rms(&stored, n, scale);
        if measured < target.band_rms {
            low = mid;
        } else {
            high = mid;
        }
    }
    high
}

// --- Dark chroma mottle --------------------------------------------------

/// The chroma field is stored in steps of 1/4096 per OKLab axis.
const CHROMA_STEPS: f64 = 4096.0;
/// Peak chroma difference of the mottle, per weak / standard / strong.
const CHROMA_PEAK: [f64; 3] = [0.004, 0.007, 0.010];
/// Hue of the mottle (earth tones) and how far it wanders, in degrees.
const CHROMA_HUE_CENTER: f64 = 70.0;
const CHROMA_HUE_SPREAD: f64 = 12.0;
/// `E[cos(12° * clamp(z / 2, -1, 1))]` for a standard normal `z`: the hue
/// wander lowers the mean pull along the center hue by about half a percent.
const COS_SPREAD: f64 = 0.995;

fn chroma_peak(strength: PaperTextureStrength) -> f64 {
    match strength {
        PaperTextureStrength::Weak => CHROMA_PEAK[0],
        PaperTextureStrength::Standard => CHROMA_PEAK[1],
        PaperTextureStrength::Strong => CHROMA_PEAK[2],
    }
}

fn smoothstep(x: f32) -> f32 {
    x * x * (3.0 - 2.0 * x)
}

/// Warm patches of extra chroma as `(da, db)` in 1/4096 OKLab units, with
/// patches of about 150-400 px. The patch strength is `0..=peak`; the hue stays
/// on the warm side. Periodic like every other field.
fn chroma_field(n: usize, scale: f32, strength: PaperTextureStrength, seed: u64) -> Vec<(i8, i8)> {
    let patches = normalized(&periodic_blur(
        &white_noise(n, seed ^ 0x3a3a),
        n,
        48.0 * scale,
    ));
    let hues = normalized(&periodic_blur(
        &white_noise(n, seed ^ 0x4b4b),
        n,
        64.0 * scale,
    ));
    let peak = chroma_peak(strength);
    patches
        .iter()
        .zip(&hues)
        .map(|(&z1, &z2)| {
            let u = f64::from(smoothstep((0.5 + z1 / 4.0).clamp(0.0, 1.0)));
            let magnitude = peak * u;
            let wander = f64::from((z2 / 2.0).clamp(-1.0, 1.0));
            let theta = (CHROMA_HUE_CENTER + CHROMA_HUE_SPREAD * wander).to_radians();
            let step = |value: f64| (value * CHROMA_STEPS).round().clamp(-127.0, 127.0) as i8;
            (step(magnitude * theta.cos()), step(magnitude * theta.sin()))
        })
        .collect()
}

/// The mean `(a, b)` shift of the chroma field of a dark tile, known without
/// generating it: `peak * 0.5 * (cos 70°, sin 70°) * COS_SPREAD`.
pub(crate) fn dark_mean_chroma(strength: PaperTextureStrength) -> [f64; 2] {
    let theta = CHROMA_HUE_CENTER.to_radians();
    let pull = chroma_peak(strength) * 0.5 * COS_SPREAD;
    [pull * theta.cos(), pull * theta.sin()]
}

/// Short, slightly bent dark fibers (150-200 per tile). They wrap around the
/// tile edges, so the tile still repeats seamlessly. Values are `<= 0`; a
/// fiber of depth 1 reaches `-1`.
fn fibers(n: usize, scale: f32, seed: u64) -> Vec<f32> {
    const STEP: f32 = 0.5;
    let mut rng = Rng(seed);
    let mut field = vec![0.0_f32; n * n];
    let count = 150 + (rng.next_bits() % 51) as usize;
    let extent = n as f32;
    let wrap = n as i64;
    for _ in 0..count {
        let mut x = rng.unit() * extent;
        let mut y = rng.unit() * extent;
        let mut angle = rng.unit() * std::f32::consts::TAU;
        let length = (20.0 + rng.unit() * 60.0) * scale;
        let width = 1.0 + rng.unit() * 0.5;
        let depth = 0.5 + rng.unit() * 0.5;
        let bend = (rng.unit() - 0.5) * 1.2;
        let steps = (length / STEP).ceil().max(1.0) as usize;
        let turn = bend / steps as f32;
        let reach = width / 2.0 + 0.5;
        for _ in 0..steps {
            let (base_x, base_y) = (x.floor() as i64, y.floor() as i64);
            for dy in -2..=2_i64 {
                for dx in -2..=2_i64 {
                    let (ix, iy) = (base_x + dx, base_y + dy);
                    let off_x = ix as f32 + 0.5 - x;
                    let off_y = iy as f32 + 0.5 - y;
                    let distance = (off_x * off_x + off_y * off_y).sqrt();
                    let coverage = (reach - distance).clamp(0.0, 1.0);
                    if coverage > 0.0 {
                        let index = iy.rem_euclid(wrap) as usize * n + ix.rem_euclid(wrap) as usize;
                        let value = -depth * coverage;
                        if value < field[index] {
                            field[index] = value;
                        }
                    }
                }
            }
            x += STEP * angle.cos();
            y += STEP * angle.sin();
            angle += turn;
        }
    }
    field
}

// --- Measurement ---------------------------------------------------------

/// Root-mean-square measures of a field on an `n` x `n` torus.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FieldStats {
    /// RMS of the values.
    pub(crate) rms: f32,
    /// RMS of each value minus the mean of its 3x3 neighborhood: the part with
    /// a spatial period of about 2px or less.
    pub(crate) hf: f32,
}

pub(crate) fn field_stats(values: &[f32], n: usize) -> FieldStats {
    let mut square_sum = 0.0_f64;
    let mut hf_square_sum = 0.0_f64;
    for y in 0..n {
        let rows = [(y + n - 1) % n, y, (y + 1) % n];
        for x in 0..n {
            let cols = [(x + n - 1) % n, x, (x + 1) % n];
            let mut around = 0.0_f32;
            for row in rows {
                for col in cols {
                    around += values[row * n + col];
                }
            }
            let value = values[y * n + x];
            let high = value - around / 9.0;
            square_sum += f64::from(value) * f64::from(value);
            hf_square_sum += f64::from(high) * f64::from(high);
        }
    }
    let count = (n * n) as f64;
    FieldStats {
        rms: (square_sum / count).sqrt() as f32,
        hf: (hf_square_sum / count).sqrt() as f32,
    }
}

pub(crate) fn dequantize(delta: &[i16]) -> Vec<f32> {
    delta
        .iter()
        .map(|&step| f32::from(step) / QUANT_STEPS)
        .collect()
}

fn quantize(values: &[f32], gain: f32, budget: &Budget) -> Vec<i16> {
    let low = (budget.min * QUANT_STEPS).ceil();
    let high = (budget.max * QUANT_STEPS).floor();
    values
        .iter()
        .map(|&value| (value * gain * QUANT_STEPS).round().clamp(low, high) as i16)
        .collect()
}

/// The unit gain that brings a layer to `target` of `measure`, or zero when
/// the layer is flat.
fn gain_for(target: f32, measured: f32) -> f32 {
    if measured > 1e-9 { target / measured } else { 0.0 }
}

// --- Generation ----------------------------------------------------------

/// The quantized lightness field (in 1/1024 steps) for `key`. Pure and
/// deterministic: the same key always gives the same field.
pub(crate) fn generate_delta(key: &TextureKey) -> Vec<i16> {
    if key.dark {
        generate_dark_delta(key)
    } else {
        generate_light_delta(key)
    }
}

/// Dark themes: a shaded relief whose band RMS is fitted to the strength.
fn generate_dark_delta(key: &TextureKey) -> Vec<i16> {
    let n = key.tile_px();
    let scale = key.scale();
    let budget = key.budget();
    let target = dark_shading(key.strength);

    let height = height_field(n, scale, key.seed());
    let shade = relief_shading(&height, n, scale);
    let gain = fit_gain(&shade, n, scale, target, &budget);
    let shaped = shape_relief(&shade, gain, target);

    // Quantizing and clamping can leave the budget; shrink the whole relief
    // until it fits.
    let mut factor = 1.0_f32;
    let mut delta = quantize(&shaped, factor, &budget);
    for _ in 0..16 {
        let field = dequantize(&delta);
        let stats = field_stats(&field, n);
        let band = band_rms(&field, n, scale);
        let ratio = (budget.rms / stats.rms.max(1e-9))
            .min(budget.hf / stats.hf.max(1e-9))
            .min(budget.band / band.max(1e-9));
        if ratio >= 1.0 {
            break;
        }
        factor *= ratio * 0.97;
        delta = quantize(&shaped, factor, &budget);
    }
    delta
}

/// Light themes: mottling, fibers and grain (unchanged by Issue #803).
fn generate_light_delta(key: &TextureKey) -> Vec<i16> {
    let n = key.tile_px();
    let seed = key.seed();
    let recipe = &LIGHT_RECIPE;
    let budget = key.budget();

    let low_a = periodic_value_noise(n, LOW_CYCLES[0], seed ^ 0x1111);
    let low_b = periodic_value_noise(n, LOW_CYCLES[1], seed ^ 0x2222);
    let mottling: Vec<f32> = low_a
        .iter()
        .zip(&low_b)
        .map(|(a, b)| 0.6 * a + 0.4 * b)
        .collect();
    let mottling_gain = gain_for(recipe.mottling_rms, field_stats(&mottling, n).rms);

    let fine = grain(n, seed ^ 0x3333);
    let grain_gain = gain_for(recipe.grain_hf, field_stats(&fine, n).hf);

    let (fiber_layer, fiber_gain) = if recipe.fiber_hf > 0.0 {
        let layer = fibers(n, key.scale(), seed ^ 0x4444);
        let gain = gain_for(recipe.fiber_hf, field_stats(&layer, n).hf);
        (layer, gain)
    } else {
        (Vec::new(), 0.0)
    };

    let combined: Vec<f32> = (0..n * n)
        .map(|i| {
            let fiber = fiber_layer.get(i).copied().unwrap_or(0.0);
            mottling_gain * mottling[i] + fiber_gain * fiber + grain_gain * fine[i]
        })
        .collect();

    // The strength scales every layer. A strength that would leave the budget
    // is capped by shrinking the whole field until it fits.
    let mut gain = key.strength.amplitude_factor();
    let mut delta = quantize(&combined, gain, &budget);
    for _ in 0..16 {
        let stats = field_stats(&dequantize(&delta), n);
        let ratio = (budget.rms / stats.rms.max(1e-9)).min(budget.hf / stats.hf.max(1e-9));
        if ratio >= 1.0 {
            break;
        }
        gain *= ratio * 0.97;
        delta = quantize(&combined, gain, &budget);
    }
    delta
}

/// An opaque square tile in BGRA byte order, as the renderer's atlas expects.
pub(crate) struct TileData {
    pub(crate) size: usize,
    pub(crate) bgra: Vec<u8>,
}

/// Generates the tile for `key` on top of `background` (`0xRRGGBB`).
pub(crate) fn generate_tile(key: &TextureKey, background: u32) -> TileData {
    let budget = key.budget();
    let delta = generate_delta(key);
    let lowest = (budget.min * QUANT_STEPS).ceil() as i16;
    let highest = (budget.max * QUANT_STEPS).floor() as i16;
    if key.dark {
        let chroma = generate_chroma(key);
        return dithered_tile(key, background, &delta, &chroma);
    }
    // Only a few dozen distinct lightness steps exist, so each color is
    // converted once.
    let table: Vec<[u8; 4]> = (lowest..=highest)
        .map(|step| {
            let rgb = shift_lightness(background, f64::from(step) / f64::from(QUANT_STEPS));
            [
                (rgb & 0xff) as u8,
                ((rgb >> 8) & 0xff) as u8,
                ((rgb >> 16) & 0xff) as u8,
                0xff,
            ]
        })
        .collect();
    let mut bgra = Vec::with_capacity(delta.len() * 4);
    for step in delta {
        bgra.extend_from_slice(&table[(step - lowest) as usize]);
    }
    TileData {
        size: key.tile_px(),
        bgra,
    }
}

/// The chroma mottle of a dark tile, as `(da, db)` in 1/4096 units.
fn generate_chroma(key: &TextureKey) -> Vec<(i8, i8)> {
    chroma_field(key.tile_px(), key.scale(), key.strength, key.seed())
}

/// Threshold field in `[-0.5, 0.5)` with a high-pass character, so rounding
/// errors do not clump. Periodic for any `n`.
fn blue_noise_thresholds(n: usize, seed: u64) -> Vec<f32> {
    let white = white_noise(n, seed);
    let blurred = periodic_blur(&white, n, 1.0);
    let high: Vec<f32> = white.iter().zip(&blurred).map(|(w, b)| w - b).collect();
    let mut order: Vec<usize> = (0..high.len()).collect();
    order.sort_unstable_by(|&a, &b| high[a].total_cmp(&high[b]).then(a.cmp(&b)));
    let count = high.len() as f32;
    let mut thresholds = vec![0.0_f32; high.len()];
    for (rank, &index) in order.iter().enumerate() {
        thresholds[index] = (rank as f32 + 0.5) / count - 0.5;
    }
    thresholds
}

/// Encodes a dark tile. Instead of rounding each sRGB channel, the rounding is
/// dithered with one threshold per pixel (shared by the three channels), so the
/// result is within one code of the rounded color and the average over a
/// neighborhood keeps the sub-code lightness of the field. `chroma` is the
/// per-pixel `(da, db)` shift in 1/4096 units (all zero for no mottle).
fn dithered_tile(
    key: &TextureKey,
    background: u32,
    delta: &[i16],
    chroma: &[(i8, i8)],
) -> TileData {
    let n = key.tile_px();
    let thresholds = blue_noise_thresholds(n, key.seed() ^ 0x7777);
    let [lightness, a, b] = to_oklab(background);
    // Few distinct (lightness, chroma) triples exist, so each real-valued color
    // is converted once.
    let mut table: HashMap<(i16, i8, i8), [f64; 3]> = HashMap::new();
    let mut bgra = Vec::with_capacity(delta.len() * 4);
    for ((&step, &(da, db)), &threshold) in delta.iter().zip(chroma).zip(&thresholds) {
        let code = *table.entry((step, da, db)).or_insert_with(|| {
            let dl = f64::from(step) / f64::from(QUANT_STEPS);
            oklab_to_srgb_f(
                (lightness + dl).clamp(0.0, 1.0),
                a + f64::from(da) / CHROMA_STEPS,
                b + f64::from(db) / CHROMA_STEPS,
            )
        });
        let encode = |value: f64| (value + 0.5 + f64::from(threshold)).floor().clamp(0.0, 255.0) as u8;
        bgra.extend_from_slice(&[encode(code[2]), encode(code[1]), encode(code[0]), 0xff]);
    }
    TileData { size: n, bgra }
}

impl TileData {
    pub(crate) fn into_render_image(self) -> Arc<RenderImage> {
        let side = self.size as u32;
        let buffer = image::RgbaImage::from_raw(side, side, self.bgra)
            .expect("a square tile has exactly four bytes per pixel");
        Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
    }
}

// --- Placement -----------------------------------------------------------

/// Device-pixel origins of the tiles that cover a `width` x `height` area at
/// (`left`, `top`). Rows are anchored to the document: the grid is shifted by
/// `scroll` (device pixels) modulo the tile size, so the paper moves with the
/// text. Columns are anchored to the left edge.
pub(crate) fn tile_origins(
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    tile: i32,
    scroll: i32,
) -> Vec<(i32, i32)> {
    if tile <= 0 || width <= 0 || height <= 0 {
        return Vec::new();
    }
    let mut origins = Vec::new();
    let mut y = top - scroll.rem_euclid(tile);
    while y < top + height {
        let mut x = left;
        while x < left + width {
            origins.push((x, y));
            x += tile;
        }
        y += tile;
    }
    origins
}

/// The texture layer: absolute, covering its parent, drawn as the parent's
/// first child so everything else paints over it.
pub(crate) struct PaperTexture {
    image: Arc<RenderImage>,
    scroll_y: f32,
}

impl PaperTexture {
    pub(crate) fn new(image: Arc<RenderImage>, scroll_y: f32) -> Self {
        Self { image, scroll_y }
    }
}

impl IntoElement for PaperTexture {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for PaperTexture {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        style.inset.top = px(0.0).into();
        style.inset.left = px(0.0).into();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) {
        let scale = window.scale_factor();
        let tile = self.image.size(0).width.0;
        let to_device = |value: Pixels| (f32::from(value) * scale).round() as i32;
        let origins = tile_origins(
            to_device(bounds.origin.x),
            to_device(bounds.origin.y),
            to_device(bounds.size.width),
            to_device(bounds.size.height),
            tile,
            (self.scroll_y * scale).round() as i32,
        );
        // The renderer floors an origin and ceils a size in device pixels, so
        // each tile is nudged to land exactly on its texel grid.
        let edge = px((tile as f32 - EDGE_EPSILON) / scale);
        for (x, y) in origins {
            let origin = point(
                px((x as f32 + EDGE_EPSILON) / scale),
                px((y as f32 + EDGE_EPSILON) / scale),
            );
            let tile_bounds = Bounds::new(origin, gpui::size(edge, edge));
            let _ = window.paint_image(
                tile_bounds,
                tile_bounds,
                Corners::default(),
                self.image.clone(),
                0,
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::syntax_tone_color;
    use crate::theme::{DARK_THEME, DEFAULT_THEME, Theme};
    use hane_presentation::SyntaxTone;

    const STRENGTHS: [PaperTextureStrength; 3] = [
        PaperTextureStrength::Weak,
        PaperTextureStrength::Standard,
        PaperTextureStrength::Strong,
    ];

    fn themes() -> [(bool, Theme); 2] {
        [(false, DEFAULT_THEME), (true, DARK_THEME)]
    }

    fn key(dark: bool, strength: PaperTextureStrength) -> TextureKey {
        TextureKey::new(dark, strength, 1.0)
    }

    fn luminance(rgb: u32) -> f64 {
        let channel = |shift: u32| {
            let value = f64::from((rgb >> shift) & 0xff) / 255.0;
            if value <= 0.03928 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }

    #[test]
    fn tile_edges_are_continuous_across_the_seam() {
        for (dark, _) in themes() {
            let key = key(dark, PaperTextureStrength::Standard);
            let n = key.tile_px();
            let delta = generate_delta(&key);
            let at = |x: usize, y: usize| i32::from(delta[y * n + x]);
            let mut interior = Vec::with_capacity(2 * n * n);
            for y in 0..n - 1 {
                for x in 0..n - 1 {
                    interior.push((at(x + 1, y) - at(x, y)).unsigned_abs());
                    interior.push((at(x, y + 1) - at(x, y)).unsigned_abs());
                }
            }
            interior.sort_unstable();
            let p99 = interior[interior.len() * 99 / 100] as f32;
            let seam_across_x = (0..n)
                .map(|y| (at(0, y) - at(n - 1, y)).unsigned_abs() as f32)
                .sum::<f32>()
                / n as f32;
            let seam_across_y = (0..n)
                .map(|x| (at(x, 0) - at(x, n - 1)).unsigned_abs() as f32)
                .sum::<f32>()
                / n as f32;
            assert!(seam_across_x <= p99, "dark={dark}: {seam_across_x} > {p99}");
            assert!(seam_across_y <= p99, "dark={dark}: {seam_across_y} > {p99}");
        }
    }

    #[test]
    fn low_frequency_layers_wrap_exactly() {
        for cycles in LOW_CYCLES {
            let n = 96;
            let field = periodic_value_noise(n, cycles, 7);
            let step = |a: f32, b: f32| (a - b).abs();
            let mut interior_max = 0.0_f32;
            for y in 0..n {
                for x in 0..n - 1 {
                    interior_max = interior_max.max(step(field[y * n + x], field[y * n + x + 1]));
                }
            }
            for y in 0..n {
                assert!(step(field[y * n + n - 1], field[y * n]) <= interior_max);
            }
            for x in 0..n {
                assert!(step(field[(n - 1) * n + x], field[x]) <= interior_max);
            }
        }
    }

    #[test]
    fn every_foreground_keeps_contrast_on_the_worst_pixel() {
        for (dark, theme) in themes() {
            let mut tokens = vec![theme.foreground];
            for tone in [
                SyntaxTone::Quote,
                SyntaxTone::Heading,
                SyntaxTone::HeadingMinor,
                SyntaxTone::Link,
                SyntaxTone::Code,
                SyntaxTone::Punctuation,
                SyntaxTone::Structure,
            ] {
                tokens.push(syntax_tone_color(&theme, tone));
            }
            for strength in STRENGTHS {
                let tile = generate_tile(&key(dark, strength), theme.editor_background);
                // The worst background is the darkest pixel in a light theme
                // and the brightest in a dark one.
                let mut worst = if dark { f64::MIN } else { f64::MAX };
                let mut worst_rgb = theme.editor_background;
                for pixel in tile.bgra.as_chunks::<4>().0 {
                    let rgb = (u32::from(pixel[2]) << 16)
                        | (u32::from(pixel[1]) << 8)
                        | u32::from(pixel[0]);
                    let y = luminance(rgb);
                    if (dark && y > worst) || (!dark && y < worst) {
                        worst = y;
                        worst_rgb = rgb;
                    }
                }
                for token in &tokens {
                    let ratio = contrast(*token, worst_rgb);
                    assert!(
                        ratio >= 4.5,
                        "dark={dark} {strength:?} token {token:06x} on {worst_rgb:06x}: {ratio:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn amplitude_stays_inside_the_budget() {
        for (dark, _) in themes() {
            let mut rms_by_strength = Vec::new();
            for strength in STRENGTHS {
                let key = key(dark, strength);
                let budget = key.budget();
                let n = key.tile_px();
                let field = dequantize(&generate_delta(&key));
                let low = field.iter().copied().fold(f32::MAX, f32::min);
                let high = field.iter().copied().fold(f32::MIN, f32::max);
                let stats = field_stats(&field, n);
                let label = format!("dark={dark} {strength:?}");
                assert!(low >= budget.min, "{label}: min {low}");
                assert!(high <= budget.max, "{label}: max {high}");
                assert!(stats.rms <= budget.rms, "{label}: rms {}", stats.rms);
                assert!(stats.hf <= budget.hf, "{label}: hf {}", stats.hf);
                let band = band_rms(&field, n, key.scale());
                assert!(band <= budget.band, "{label}: band {band}");
                assert!(stats.rms > 0.0004, "{label}: the texture vanished");
                rms_by_strength.push(stats.rms);
            }
            assert!(
                rms_by_strength.windows(2).all(|pair| pair[0] < pair[1]),
                "dark={dark}: strength does not order the amplitude: {rms_by_strength:?}"
            );
        }
    }

    #[test]
    fn budget_values_match_the_specification() {
        assert_eq!(LIGHT_BUDGET.min, -0.022);
        assert_eq!(LIGHT_BUDGET.max, 0.016);
        assert_eq!(LIGHT_BUDGET.rms, 0.008);
        assert_eq!(LIGHT_BUDGET.hf, 0.005);
        assert_eq!(LIGHT_BUDGET.band, f32::INFINITY);
        assert_eq!(DARK_BUDGET.min, -0.028);
        assert_eq!(DARK_BUDGET.max, 0.004);
        assert_eq!(DARK_BUDGET.rms, 0.014);
        assert_eq!(DARK_BUDGET.hf, 0.0045);
        assert_eq!(DARK_BUDGET.band, 0.0085);
    }

    fn dark_field(strength: PaperTextureStrength) -> Vec<f32> {
        dequantize(&generate_delta(&key(true, strength)))
    }

    fn dark_band(strength: PaperTextureStrength) -> f32 {
        let key = key(true, strength);
        band_rms(&dark_field(strength), key.tile_px(), key.scale())
    }

    #[test]
    fn dark_band_rms_matches_the_targets() {
        let [weak, standard, strong] = STRENGTHS.map(dark_band);
        assert!((0.006..=0.008).contains(&standard), "standard {standard}");
        assert!(weak < standard, "weak {weak} standard {standard}");
        assert!(standard < strong, "standard {standard} strong {strong}");
        assert!(strong <= DARK_BUDGET.band, "strong {strong}");
    }

    #[test]
    fn dark_relief_is_mostly_in_the_visible_band() {
        for strength in STRENGTHS {
            let field = dark_field(strength);
            let (_, std) = mean_and_std(&field);
            let ratio = dark_band(strength) / std;
            assert!(ratio >= 0.6, "{strength:?}: band share {ratio}");
        }
    }

    #[test]
    fn dark_highlights_stay_low() {
        for strength in STRENGTHS {
            let field = dark_field(strength);
            let low = field.iter().copied().fold(f32::MAX, f32::min);
            let high = field.iter().copied().fold(f32::MIN, f32::max);
            let target = dark_shading(strength);
            assert!(
                high <= target.highlight + 1.0 / QUANT_STEPS,
                "{strength:?}: max {high}"
            );
            // Rounding to QUANT_STEPS can overshoot the shadow limit by one step.
            assert!(
                low >= -target.shadow - 1.0 / QUANT_STEPS,
                "{strength:?}: min {low}"
            );
        }
    }

    /// The tile pixel as `0xRRGGBB`.
    fn pixels(tile: &TileData) -> Vec<u32> {
        tile.bgra
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| (u32::from(p[2]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[0]))
            .collect()
    }

    #[test]
    fn dither_stays_within_one_code() {
        let background = DARK_THEME.editor_background;
        for strength in STRENGTHS {
            let key = key(true, strength);
            let delta = generate_delta(&key);
            let tile = generate_tile(&key, background);
            let chroma = generate_chroma(&key);
            for ((&step, &(da, db)), rgb) in delta.iter().zip(&chroma).zip(pixels(&tile)) {
                let rounded = crate::color::shift_oklab(
                    background,
                    f64::from(step) / 1024.0,
                    f64::from(da) / CHROMA_STEPS,
                    f64::from(db) / CHROMA_STEPS,
                );
                for shift in [16, 8, 0] {
                    let a = i32::from(((rgb >> shift) & 0xff) as u8);
                    let b = i32::from(((rounded >> shift) & 0xff) as u8);
                    assert!((a - b).abs() <= 1, "{strength:?}: {rgb:06x} vs {rounded:06x}");
                }
            }
        }
    }

    #[test]
    fn chroma_mottle_follows_the_recipe() {
        for strength in STRENGTHS {
            let key = key(true, strength);
            let field = generate_chroma(&key);
            let peak = chroma_peak(strength);
            let tolerance = 2.0 / CHROMA_STEPS;
            let (mut sum_a, mut sum_b) = (0.0_f64, 0.0_f64);
            let mut max_chroma = 0.0_f64;
            for &(da, db) in &field {
                let (da, db) = (f64::from(da) / CHROMA_STEPS, f64::from(db) / CHROMA_STEPS);
                sum_a += da;
                sum_b += db;
                max_chroma = max_chroma.max(da.hypot(db));
            }
            assert!(
                max_chroma <= peak + tolerance,
                "{strength:?}: max chroma {max_chroma}"
            );
            let count = field.len() as f64;
            let hue = (sum_b / count).atan2(sum_a / count).to_degrees();
            assert!((58.0..=82.0).contains(&hue), "{strength:?}: hue {hue}");
            let [mean_a, mean_b] = dark_mean_chroma(strength);
            assert!(
                (sum_a / count - mean_a).abs() <= 0.0008,
                "{strength:?}: a {} vs {mean_a}",
                sum_a / count
            );
            assert!(
                (sum_b / count - mean_b).abs() <= 0.0008,
                "{strength:?}: b {} vs {mean_b}",
                sum_b / count
            );
        }
    }

    #[test]
    fn chroma_mottle_keeps_the_luminance() {
        let background = DARK_THEME.editor_background;
        for strength in STRENGTHS {
            let key = key(true, strength);
            let delta = generate_delta(&key);
            let chroma = generate_chroma(&key);

            // Real-valued colors, before the 8-bit rounding.
            let [lightness, a, b] = to_oklab(background);
            let real_luminance = |step: i16, da: f64, db: f64| {
                let dl = f64::from(step) / f64::from(QUANT_STEPS);
                let code = oklab_to_srgb_f((lightness + dl).clamp(0.0, 1.0), a + da, b + db);
                let channel = |value: f64| {
                    let value = value / 255.0;
                    if value <= 0.03928 {
                        value / 12.92
                    } else {
                        ((value + 0.055) / 1.055).powf(2.4)
                    }
                };
                0.2126 * channel(code[0]) + 0.7152 * channel(code[1]) + 0.0722 * channel(code[2])
            };
            let mut seen = std::collections::HashSet::new();
            for (&step, &(da, db)) in delta.iter().zip(&chroma) {
                if !seen.insert((step, da, db)) {
                    continue;
                }
                let without = real_luminance(step, 0.0, 0.0);
                let with = real_luminance(step, f64::from(da) / CHROMA_STEPS, f64::from(db) / CHROMA_STEPS);
                let ratio = with / without;
                assert!(
                    (0.97..=1.03).contains(&ratio),
                    "{strength:?}: step {step} chroma ({da}, {db}): {ratio}"
                );
            }

            // The 8-bit rounding noise averages out over the whole tile.
            let flat = vec![(0_i8, 0_i8); delta.len()];
            let plain = pixels(&dithered_tile(&key, background, &delta, &flat));
            let mottled = pixels(&generate_tile(&key, background));
            let mean = |tile: &[u32]| tile.iter().map(|&rgb| luminance(rgb)).sum::<f64>() / tile.len() as f64;
            let ratio = mean(&mottled) / mean(&plain);
            assert!(
                (0.97..=1.03).contains(&ratio),
                "{strength:?}: mean luminance ratio {ratio}"
            );
        }
    }

    #[test]
    fn dithered_tile_keeps_the_band_energy() {
        let background = DARK_THEME.editor_background;
        let base = to_oklab(background)[0];
        for strength in STRENGTHS {
            let key = key(true, strength);
            let n = key.tile_px();
            let tile = generate_tile(&key, background);
            let seen: Vec<f32> = pixels(&tile)
                .iter()
                .map(|&rgb| (to_oklab(rgb)[0] - base) as f32)
                .collect();
            let before = band_rms(&dark_field(strength), n, key.scale());
            let after = band_rms(&seen, n, key.scale());
            let ratio = after / before;
            assert!((0.85..=1.25).contains(&ratio), "{strength:?}: ratio {ratio}");
        }
    }

    /// Band RMS of the lightness read back from the final BGRA tile at the
    /// scale factor 2 (768 px tile).
    fn final_tile_band(strength: PaperTextureStrength) -> f32 {
        let background = DARK_THEME.editor_background;
        let base = to_oklab(background)[0];
        let key = TextureKey::new(true, strength, 2.0);
        let tile = generate_tile(&key, background);
        let seen: Vec<f32> = pixels(&tile)
            .iter()
            .map(|&rgb| (to_oklab(rgb)[0] - base) as f32)
            .collect();
        band_rms(&seen, key.tile_px(), key.scale())
    }

    #[test]
    fn final_dark_tile_band_rms_increases_with_strength_and_standard_is_visible() {
        let [weak, standard, strong] = STRENGTHS.map(final_tile_band);
        assert!(weak < standard, "weak {weak} standard {standard}");
        assert!(standard < strong, "standard {standard} strong {strong}");
        assert!(
            (0.005..=0.009).contains(&standard),
            "standard {standard}"
        );
    }

    #[test]
    fn final_tile_is_continuous_across_the_seam() {
        let background = DARK_THEME.editor_background;
        let key = key(true, PaperTextureStrength::Standard);
        let n = key.tile_px();
        let tile = generate_tile(&key, background);
        let sum = |x: usize, y: usize| {
            let p = &tile.bgra[(y * n + x) * 4..][..3];
            i32::from(p[0]) + i32::from(p[1]) + i32::from(p[2])
        };
        let mut interior = Vec::with_capacity(2 * n * n);
        for y in 0..n - 1 {
            for x in 0..n - 1 {
                interior.push((sum(x + 1, y) - sum(x, y)).unsigned_abs());
                interior.push((sum(x, y + 1) - sum(x, y)).unsigned_abs());
            }
        }
        interior.sort_unstable();
        let p99 = interior[interior.len() * 99 / 100] as f32;
        let across_x = (0..n)
            .map(|y| (sum(0, y) - sum(n - 1, y)).unsigned_abs() as f32)
            .sum::<f32>()
            / n as f32;
        let across_y = (0..n)
            .map(|x| (sum(x, 0) - sum(x, n - 1)).unsigned_abs() as f32)
            .sum::<f32>()
            / n as f32;
        assert!(across_x <= p99, "{across_x} > {p99}");
        assert!(across_y <= p99, "{across_y} > {p99}");
    }

    #[test]
    fn the_same_key_generates_the_same_image() {
        for (dark, theme) in themes() {
            let key = key(dark, PaperTextureStrength::Standard);
            let first = generate_tile(&key, theme.editor_background);
            let second = generate_tile(&key, theme.editor_background);
            assert_eq!(first.size, key.tile_px());
            assert_eq!(first.bgra.len(), first.size * first.size * 4);
            assert_eq!(fnv1a(&first.bgra), fnv1a(&second.bgra));
            assert!(first.bgra.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0xff));
        }
        let standard = PaperTextureStrength::Standard;
        let light_bg = DEFAULT_THEME.editor_background;
        let light = generate_tile(&key(false, standard), light_bg);
        let dark = generate_tile(&key(true, standard), DARK_THEME.editor_background);
        let strong = generate_tile(&key(false, PaperTextureStrength::Strong), light_bg);
        assert_ne!(fnv1a(&light.bgra), fnv1a(&dark.bgra));
        assert_ne!(fnv1a(&light.bgra), fnv1a(&strong.bgra));
    }

    #[test]
    fn the_scale_factor_is_rounded_to_hundredths_for_the_key() {
        let standard = PaperTextureStrength::Standard;
        assert_eq!(
            TextureKey::new(false, standard, 1.999),
            TextureKey::new(false, standard, 2.0)
        );
        assert_ne!(
            TextureKey::new(false, standard, 1.5),
            TextureKey::new(false, standard, 2.0)
        );
        assert_ne!(
            TextureKey::new(false, standard, 2.0),
            TextureKey::new(true, standard, 2.0)
        );
        assert_eq!(TextureKey::new(false, standard, 1.0).tile_px(), 384);
        assert_eq!(TextureKey::new(false, standard, 1.5).tile_px(), 576);
        assert_eq!(TextureKey::new(false, standard, 2.0).tile_px(), 768);
    }

    #[test]
    fn tiles_cover_the_area_and_follow_the_scroll() {
        let covers = |origins: &[(i32, i32)], left, top, width, height, tile| {
            (top..top + height).step_by(7).all(|y| {
                (left..left + width).step_by(7).all(|x| {
                    origins
                        .iter()
                        .any(|&(ox, oy)| x >= ox && x < ox + tile && y >= oy && y < oy + tile)
                })
            })
        };
        for scroll in [0, 1, 383, 384, 385, 1000, -50] {
            let origins = tile_origins(10, 20, 1000, 700, 384, scroll);
            assert!(covers(&origins, 10, 20, 1000, 700, 384), "scroll {scroll}");
            // The first row starts at or above the top, at most one tile away.
            let first_row = origins.iter().map(|&(_, y)| y).min().unwrap();
            assert!(first_row <= 20 && first_row > 20 - 384, "scroll {scroll}");
            // Rows stay on the document's grid.
            assert!(
                origins
                    .iter()
                    .all(|&(_, y)| (y - 20 + scroll).rem_euclid(384) == 0),
                "scroll {scroll}"
            );
        }
        assert!(tile_origins(0, 0, 0, 100, 384, 0).is_empty());
        assert!(tile_origins(0, 0, 100, 100, 0, 0).is_empty());
    }
}
