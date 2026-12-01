//! Color math shared by the drying ink and the paper texture: sRGB <-> OKLab
//! conversion and lightness-only shifts, plus the splitmix finalizer both the
//! texture noise and the ink flow hash with.

/// splitmix64 finalizer: a stable, version-independent bit mixer.
pub(crate) fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn srgb_to_linear(channel: u32) -> f64 {
    let value = f64::from(channel & 0xff) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// The sRGB code value of a linear channel as a real number in `0.0..=255.0`,
/// before rounding.
fn linear_to_srgb_f(value: f64) -> f64 {
    let value = value.clamp(0.0, 1.0);
    let encoded = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    encoded.clamp(0.0, 1.0) * 255.0
}

pub(crate) fn to_oklab(rgb: u32) -> [f64; 3] {
    let r = srgb_to_linear(rgb >> 16);
    let g = srgb_to_linear(rgb >> 8);
    let b = srgb_to_linear(rgb);
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    [
        0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s,
        1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s,
        0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s,
    ]
}

fn oklab_to_linear(lightness: f64, a: f64, b: f64) -> [f64; 3] {
    let l = (lightness + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m = (lightness - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s = (lightness - 0.089_484_177_5 * a - 1.291_485_548_0 * b).powi(3);
    [
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s,
    ]
}

fn in_gamut(linear: [f64; 3]) -> bool {
    linear.iter().all(|c| (-1e-4..=1.0 + 1e-4).contains(c))
}

/// Encodes an OKLab color. When the requested lightness leaves the sRGB gamut
/// at the original chroma, chroma is reduced just enough to fit; the lightness
/// is kept.
pub(crate) fn from_oklab(lightness: f64, a: f64, b: f64) -> u32 {
    // Rounded values are within 0..=255.
    let [r, g, b] = oklab_to_srgb_f(lightness, a, b).map(|code| code.round() as u32);
    (r << 16) | (g << 8) | b
}

/// Like [`from_oklab`], but returns the sRGB code values (`0.0..=255.0`) before
/// rounding, so a caller can dither the rounding.
pub(crate) fn oklab_to_srgb_f(lightness: f64, a: f64, b: f64) -> [f64; 3] {
    let mut linear = oklab_to_linear(lightness, a, b);
    if !in_gamut(linear) {
        let (mut low, mut high) = (0.0_f64, 1.0_f64);
        for _ in 0..24 {
            let mid = (low + high) / 2.0;
            if in_gamut(oklab_to_linear(lightness, a * mid, b * mid)) {
                low = mid;
            } else {
                high = mid;
            }
        }
        linear = oklab_to_linear(lightness, a * low, b * low);
    }
    linear.map(linear_to_srgb_f)
}

pub(crate) fn shift_lightness(rgb: u32, delta: f64) -> u32 {
    let [lightness, a, b] = to_oklab(rgb);
    from_oklab((lightness + delta).clamp(0.0, 1.0), a, b)
}

/// Shifts only the OKLab `(a, b)` of `rgb`, keeping its lightness. Colors
/// outside the sRGB gamut are handled by [`from_oklab`].
pub(crate) fn shift_ab(rgb: u32, da: f64, db: f64) -> u32 {
    let [lightness, a, b] = to_oklab(rgb);
    from_oklab(lightness, a + da, b + db)
}

/// Shifts lightness and both chroma axes of `rgb` in OKLab.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn shift_oklab(rgb: u32, dl: f64, da: f64, db: f64) -> u32 {
    let [lightness, a, b] = to_oklab(rgb);
    from_oklab((lightness + dl).clamp(0.0, 1.0), a + da, b + db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_ab_keeps_lightness_and_moves_chroma_axes() {
        let base = 0x808080_u32;
        let shifted = shift_ab(base, -0.01, 0.01);
        let (before, after) = (to_oklab(base), to_oklab(shifted));
        assert!((before[0] - after[0]).abs() <= 0.005);
        assert!((after[1] + 0.01).abs() <= 0.005);
        assert!((after[2] - 0.01).abs() <= 0.005);
    }
}
