//! Ink flow (Issue #804, phase B3): a faint lightness flow over dry text, like
//! ink that runs out and is dipped again.
//!
//! The value of a grapheme depends only on its neighbor before it and on the
//! distance from the last dip point of its own source line, never on where the
//! line sits in the document. So it is the same after a restart, a tab switch, a
//! display-mode switch or a disclosure, and an edit only changes the stretch up
//! to the next dip point. Nothing here is stored.

use crate::color::{mix, shift_lightness};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

/// Largest fade, reached just before the next dip.
const FADE_AMPLITUDE: f64 = 0.025;
/// Largest per-grapheme wobble, either way.
const JITTER_AMPLITUDE: f64 = 0.008;
/// Largest lightness shift the flow ever asks for.
pub(crate) const MAX_DELTA_L: f64 = FADE_AMPLITUDE + JITTER_AMPLITUDE;
/// The shift is quantized to this step, in thousandths of OKLab lightness.
const STEP_MILLI: u32 = 2;
/// Shortest stretch between two hash-chosen dips.
const DIP_MIN_DISTANCE: usize = 10;
/// A dip always happens when the distance would reach this.
const DIP_MAX_DISTANCE: usize = 30;
/// A hash-chosen dip happens once in this many eligible graphemes.
const DIP_MODULUS: u64 = 11;
const SEED_DIP: u64 = 0x5EED_D1B0_1A2B_3C4D;
const SEED_JITTER: u64 = 0x6A17_7E12_9F8E_7D6C;

/// What the flow applies to. Links, syntax tones and headings are left out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FlowToken {
    Foreground,
    Quote,
}

/// Largest shift, in thousandths of lightness, that keeps WCAG contrast 4.5 on
/// the worst background: `[token][theme]` with token `[foreground, quote]` and
/// theme `[light, dark]`. 0 means the token gets no flow. Fixed by
/// `flow_fade_caps_keep_every_token_readable`.
pub(crate) const FLOW_FADE_CAPS: [[u8; 2]; 2] = [[33, 33], [22, 33]];

pub(crate) fn flow_cap(token: FlowToken, dark: bool) -> u8 {
    let row = match token {
        FlowToken::Foreground => 0,
        FlowToken::Quote => 1,
    };
    FLOW_FADE_CAPS[row][usize::from(dark)]
}

/// One grapheme of a source line with its flow value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FlowGrapheme {
    /// Byte range in the text given to [`flow_graphemes`].
    pub(crate) range: Range<usize>,
    /// Graphemes since the last dip point; 0 at a dip point.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) distance: usize,
    /// Lightness shift toward the background, in thousandths (even, `0..=32`).
    pub(crate) milli: u8,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn pair_hash(previous: &str, current: &str, seed: u64) -> u64 {
    mix(mix(fnv1a(previous.as_bytes()) ^ seed).wrapping_add(fnv1a(current.as_bytes())))
}

/// `[0, 1)` from the top 53 bits.
fn unit(bits: u64) -> f64 {
    (bits >> 11) as f64 / (1_u64 << 53) as f64
}

fn is_sentence_end(grapheme: &str) -> bool {
    matches!(grapheme, "。" | "！" | "？")
}

fn is_line_break(grapheme: &str) -> bool {
    grapheme.contains(['\n', '\r'])
}

fn delta_milli(distance: usize, jitter_unit: f64) -> u8 {
    let ratio = distance.min(DIP_MAX_DISTANCE - 1) as f64 / (DIP_MAX_DISTANCE - 1) as f64;
    let fade = FADE_AMPLITUDE * ratio.powf(1.3);
    let jitter = JITTER_AMPLITUDE * (2.0 * jitter_unit - 1.0);
    let delta = (fade + jitter).clamp(0.0, MAX_DELTA_L);
    let steps = (delta * 1000.0 / f64::from(STEP_MILLI) + 1e-9).floor() as u32;
    (steps * STEP_MILLI) as u8
}

/// The flow of every grapheme of one source line. A dip point (distance 0) is
/// the line start, the grapheme after `。！？` or a line break, a grapheme chosen
/// by a hash once the distance has reached 10, and always at distance 30.
pub(crate) fn flow_graphemes(text: &str) -> Vec<FlowGrapheme> {
    let mut graphemes = Vec::new();
    let mut previous: Option<&str> = None;
    let mut distance = 0_usize;
    for (start, grapheme) in text.grapheme_indices(true) {
        let before = previous.unwrap_or("");
        distance = match previous {
            None => 0,
            Some(prev) => {
                let next = distance + 1;
                let dip = is_sentence_end(prev)
                    || is_line_break(prev)
                    || next >= DIP_MAX_DISTANCE
                    || (next >= DIP_MIN_DISTANCE
                        && pair_hash(prev, grapheme, SEED_DIP).is_multiple_of(DIP_MODULUS));
                if dip { 0 } else { next }
            }
        };
        let jitter = unit(pair_hash(before, grapheme, SEED_JITTER));
        graphemes.push(FlowGrapheme {
            range: start..start + grapheme.len(),
            distance,
            milli: delta_milli(distance, jitter),
        });
        previous = Some(grapheme);
    }
    graphemes
}

/// Most source lines kept; the cache is dropped whole beyond this.
const FLOW_CACHE_LINES: usize = 512;

/// One cached source line: its text (to verify the hash key) and its graphemes.
type FlowCacheEntry = (Box<str>, Rc<[FlowGrapheme]>);

/// [`flow_graphemes`] shared per source line, so a line wrapped into many rows
/// is computed once. Keyed by a hash of the line's content and checked against
/// the stored text, so a changed line never gets an older line's result. It
/// lives and is cleared together with the view's block layout cache.
#[derive(Clone, Default)]
pub(crate) struct FlowCache {
    lines: Rc<RefCell<HashMap<u64, FlowCacheEntry>>>,
}

impl FlowCache {
    pub(crate) fn graphemes(&self, text: &str) -> Rc<[FlowGrapheme]> {
        let key = fnv1a(text.as_bytes());
        let mut lines = self.lines.borrow_mut();
        if let Some((stored, graphemes)) = lines.get(&key)
            && &**stored == text
        {
            return Rc::clone(graphemes);
        }
        let graphemes: Rc<[FlowGrapheme]> = flow_graphemes(text).into();
        if lines.len() >= FLOW_CACHE_LINES {
            lines.clear();
        }
        lines.insert(key, (text.into(), Rc::clone(&graphemes)));
        graphemes
    }

    pub(crate) fn clear(&self) {
        self.lines.borrow_mut().clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lines.borrow().len()
    }
}

impl std::fmt::Debug for FlowCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FlowCache")
    }
}

impl PartialEq for FlowCache {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.lines, &other.lines)
    }
}

/// `base` moved `milli` thousandths of lightness toward the background: lighter
/// in a light theme, darker in a dark one.
pub(crate) fn flow_color(base: u32, milli: u8, dark: bool) -> u32 {
    let amount = f64::from(milli) / 1000.0;
    shift_lightness(base, if dark { -amount } else { amount })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }

    const PLAIN: [char; 12] = ['あ', 'い', 'う', '墨', '紙', '文', '字', 'a', 'b', 'c', '、', ' '];
    const ENDS: [char; 3] = ['。', '！', '？'];

    fn random_text(rng: &mut XorShift, length: usize, with_ends: bool) -> String {
        (0..length)
            .map(|_| {
                if with_ends && rng.below(25) == 0 {
                    ENDS[rng.below(ENDS.len())]
                } else {
                    PLAIN[rng.below(PLAIN.len())]
                }
            })
            .collect()
    }

    fn shape(text: &str) -> Vec<(usize, u8)> {
        flow_graphemes(text)
            .into_iter()
            .map(|grapheme| (grapheme.distance, grapheme.milli))
            .collect()
    }

    #[test]
    fn the_flow_is_deterministic() {
        let mut rng = XorShift(0x1234_5678_9ABC_DEF1);
        let text = random_text(&mut rng, 600, true);
        assert_eq!(flow_graphemes(&text), flow_graphemes(&text));
    }

    #[test]
    fn dips_are_spaced_ten_to_thirty_apart_and_values_stay_in_range() {
        let mut rng = XorShift(0x0BAD_5EED_1234_4321);
        let text = random_text(&mut rng, 5_000, false);
        let graphemes = flow_graphemes(&text);
        let dips: Vec<usize> = graphemes
            .iter()
            .enumerate()
            .filter(|(_, grapheme)| grapheme.distance == 0)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(dips.first(), Some(&0));
        assert!(dips.len() > 100, "{} dips", dips.len());
        for pair in dips.windows(2) {
            let gap = pair[1] - pair[0];
            assert!((10..=30).contains(&gap), "gap {gap} at {}", pair[0]);
        }
        for grapheme in &graphemes {
            assert!(grapheme.distance < 30);
            assert_eq!(grapheme.milli % 2, 0);
            assert!(f64::from(grapheme.milli) / 1000.0 <= MAX_DELTA_L + 1e-9);
        }
        // The fade does show: the late part of a stretch is lighter on average.
        let average = |range: Range<usize>| {
            let picked: Vec<f64> = graphemes
                .iter()
                .filter(|grapheme| range.contains(&grapheme.distance))
                .map(|grapheme| f64::from(grapheme.milli))
                .collect();
            picked.iter().sum::<f64>() / picked.len() as f64
        };
        assert!(average(20..30) > average(0..5) + 5.0);
    }

    #[test]
    fn sentence_ends_line_starts_and_breaks_are_dip_points() {
        let mut rng = XorShift(0x5151_5151_A5A5_A5A5);
        let text = random_text(&mut rng, 3_000, true);
        let graphemes = flow_graphemes(&text);
        assert_eq!(graphemes[0].distance, 0);
        let chars: Vec<char> = text.chars().collect();
        let mut ends = 0;
        for (index, window) in chars.windows(2).enumerate() {
            if ENDS.contains(&window[0]) {
                ends += 1;
                assert_eq!(graphemes[index + 1].distance, 0, "after {:?}", window[0]);
            }
        }
        assert!(ends > 50);
        let broken = flow_graphemes("あいう\nえお");
        assert_eq!(broken[4].distance, 0);
        // A comma does not end a stretch.
        let comma = flow_graphemes("あ、い");
        assert_eq!(comma[2].distance, 2);
    }

    #[test]
    fn an_edit_stays_inside_its_sentence() {
        let mut rng = XorShift(0xFACE_FEED_0BAD_CAFE);
        for _ in 0..200 {
            let first_length = 1 + rng.below(60);
            let first = random_text(&mut rng, first_length, false);
            let rest = random_text(&mut rng, 80, true);
            let original = format!("{first}。{rest}");
            let at = rng.below(first.chars().count() + 1);
            let edited_first: String = {
                let mut chars: Vec<char> = first.chars().collect();
                chars.insert(at, PLAIN[rng.below(PLAIN.len())]);
                chars.into_iter().collect()
            };
            let edited = format!("{edited_first}。{rest}");
            let (before, after) = (shape(&original), shape(&edited));
            // Everything before the edit is untouched.
            assert_eq!(before[..at], after[..at]);
            // From the first dip point after the sentence on, nothing changed.
            let tail_before = first.chars().count() + 1;
            let tail_after = edited_first.chars().count() + 1;
            assert_eq!(before[tail_before..], after[tail_after..]);
        }
    }

    #[test]
    fn a_line_does_not_depend_on_other_lines() {
        let line = "墨継ぎの濃淡は、その行の文字だけで決まる。";
        let alone = flow_graphemes(line);
        let other = "別の行のあいうえお\n";
        let after_other = flow_graphemes(&format!("{other}{line}"));
        let skipped = other.chars().count();
        // The line start has the break as its neighbor, so only the distance
        // (not the wobble) is compared.
        for (a, b) in alone.iter().zip(after_other.iter().skip(skipped)) {
            assert_eq!(a.range.start + other.len(), b.range.start);
            assert_eq!(a.distance, b.distance);
        }
    }

    #[test]
    fn the_cache_matches_a_direct_computation_and_computes_a_line_once() {
        let cache = FlowCache::default();
        let line = "墨継ぎの濃淡は、その行の文字だけで決まる。あいうえおかきくけこ";
        let direct = flow_graphemes(line);
        for _ in 0..5 {
            assert_eq!(&*cache.graphemes(line), direct.as_slice());
        }
        assert_eq!(cache.len(), 1);
        let first = cache.graphemes(line);
        assert!(Rc::ptr_eq(&first, &cache.graphemes(line)));
    }

    #[test]
    fn an_edited_line_never_gets_the_old_result() {
        let cache = FlowCache::default();
        let before = "あいうえお、かきくけこ。さしすせそ";
        let after = "あいうえお、かきくけこ！さしすせそた";
        let old = cache.graphemes(before);
        let new = cache.graphemes(after);
        assert_eq!(&*old, flow_graphemes(before).as_slice());
        assert_eq!(&*new, flow_graphemes(after).as_slice());
        assert_eq!(cache.len(), 2);
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn flow_moves_toward_the_background() {
        let light = flow_color(0x262626, 20, false);
        let dark = flow_color(0xe8e5df, 20, true);
        assert!(crate::color::to_oklab(light)[0] > crate::color::to_oklab(0x262626)[0]);
        assert!(crate::color::to_oklab(dark)[0] < crate::color::to_oklab(0xe8e5df)[0]);
        assert_eq!(flow_color(0x262626, 0, false), 0x262626);
    }
}
