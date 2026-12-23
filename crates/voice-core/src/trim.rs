//! Judging and tidying how a finished clip ends: measuring how loud its ending is, and trimming
//! the quiet sound, such as a breath, that follows the last word.

/// A frame is loud when its mean square is at least this fraction of the loudest frame's: -24 dB.
const LOUD_POWER_RATIO: f32 = 0.003_981_071_7;
/// Frames are 10 ms long.
const FRAMES_PER_SECOND: u32 = 100;
/// Milliseconds kept after the last loud frame, all of them faded.
const FADE_MS: u64 = 60;
/// A clip whose [`ending_level_db`] is this or higher stopped before its sound had died away.
pub const LOUD_ENDING_DB: f32 = -20.0;
/// [`ending_level_db`] skips trailing frames below this fraction of the loudest frame's mean
/// square: -70 dB.
const SILENT_POWER_RATIO: f32 = 1e-7;

/// Cuts a finished clip 60 ms after its last loud sound, fading to silence over those 60 ms.
///
/// The clip is measured in 10 ms frames, and a frame is loud when its RMS level is within 24 dB
/// of the clip's loudest frame. A clip with 60 ms or less after its last loud frame is returned
/// unchanged, as are an empty clip, an all-silent clip and any clip with a sample rate of 0.
#[must_use]
pub fn trim_trailing_breath(mut samples: Vec<f32>, sample_rate_hz: u32) -> Vec<f32> {
    if sample_rate_hz == 0 {
        return samples;
    }
    let frame_len = frame_len(sample_rate_hz);
    let fade_len = to_len(
        u64::from(sample_rate_hz)
            .saturating_mul(FADE_MS)
            .div_euclid(1_000),
    );
    let loudest = loudest_mean_square(&samples, frame_len);
    if loudest <= 0.0 {
        return samples;
    }
    let threshold = loudest * LOUD_POWER_RATIO;
    let mut end = 0_usize;
    let mut loud_end = 0_usize;
    for frame in samples.chunks(frame_len) {
        end = end.saturating_add(frame.len());
        if mean_square(frame) >= threshold {
            loud_end = end;
        }
    }
    let cut = loud_end.saturating_add(fade_len);
    if cut >= samples.len() {
        return samples;
    }
    samples.truncate(cut);
    // The gain falls in equal steps and reaches 0.0 on the last sample.
    let step = 1.0 / to_f32(fade_len);
    for (remaining, sample) in samples.iter_mut().rev().take(fade_len).enumerate() {
        *sample *= to_f32(remaining) * step;
    }
    samples
}

/// Measures how loud a finished clip still is where it ends, in dB relative to its loudest frame.
///
/// The clip is measured in 10 ms frames by RMS level. Trailing frames more than 70 dB below the
/// loudest are skipped, and the result is the level of the louder of the last two frames that
/// remain, so 0.0 means the clip ends as loud as it ever gets. Compare the result with
/// [`LOUD_ENDING_DB`]. Measure the clip before [`trim_trailing_breath`]. An empty clip, an
/// all-silent clip and any clip with a sample rate of 0 give [`f32::NEG_INFINITY`].
#[must_use]
pub fn ending_level_db(samples: &[f32], sample_rate_hz: u32) -> f32 {
    if sample_rate_hz == 0 {
        return f32::NEG_INFINITY;
    }
    let frame_len = frame_len(sample_rate_hz);
    let loudest = loudest_mean_square(samples, frame_len);
    if loudest <= 0.0 {
        return f32::NEG_INFINITY;
    }
    let floor = loudest * SILENT_POWER_RATIO;
    let powers: Vec<f32> = samples.chunks(frame_len).map(mean_square).collect();
    let remaining = powers
        .iter()
        .rposition(|&power| power >= floor)
        .map_or(0, |last| last.saturating_add(1));
    let ending = powers
        .iter()
        .take(remaining)
        .rev()
        .take(2)
        .copied()
        .fold(0.0, f32::max);
    10.0 * (ending / loudest).log10()
}

fn frame_len(sample_rate_hz: u32) -> usize {
    to_len(u64::from(sample_rate_hz.div_euclid(FRAMES_PER_SECOND))).max(1)
}

fn loudest_mean_square(samples: &[f32], frame_len: usize) -> f32 {
    samples
        .chunks(frame_len)
        .map(mean_square)
        .fold(0.0, f32::max)
}

fn mean_square(frame: &[f32]) -> f32 {
    frame.iter().map(|sample| sample * sample).sum::<f32>() / to_f32(frame.len())
}

fn to_len(count: u64) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX)
}

/// Converts a count to `f32` without a lossy cast; counts here are far below `u16::MAX`.
fn to_f32(count: usize) -> f32 {
    f32::from(u16::try_from(count).unwrap_or(u16::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOUD: f32 = 0.5;

    /// A square-wave tone, whose every frame has an RMS level of exactly `level`.
    fn tone(level: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|n| if n % 2 == 0 { level } else { -level })
            .collect()
    }

    fn below(db: f32) -> f32 {
        LOUD * 10.0_f32.powf(-db / 20.0)
    }

    fn with_tail(loud_len: usize, tail_db: f32, tail_len: usize) -> Vec<f32> {
        let mut samples = tone(LOUD, loud_len);
        samples.extend(tone(below(tail_db), tail_len));
        samples
    }

    #[test]
    fn a_long_quiet_tail_is_cut_60_ms_after_the_tone() {
        for (rate, tone_len, kept) in [(24_000, 2_400, 3_840), (16_000, 1_600, 2_560)] {
            let trimmed = trim_trailing_breath(with_tail(tone_len, 34.0, tone_len * 3), rate);
            assert_eq!(trimmed.len(), kept, "{rate} Hz");
        }
    }

    #[test]
    fn only_the_last_60_ms_are_faded_linearly_to_zero() {
        let input = with_tail(2_400, 34.0, 4_800);
        let trimmed = trim_trailing_breath(input.clone(), 24_000);
        let start = trimmed.len() - 1_440;
        assert_eq!(trimmed[..start], input[..start], "before the fade");
        for (i, (out, raw)) in trimmed[start..].iter().zip(&input[start..]).enumerate() {
            let gain = f32::from(u16::try_from(1_439 - i).expect("small")) / 1_440.0;
            assert!((out - raw * gain).abs() < 1e-7, "sample {i} of the fade");
        }
        assert_eq!(trimmed.last().map(|s| s.abs()), Some(0.0), "final sample");
    }

    #[test]
    fn the_threshold_is_24_db_below_the_loudest_frame() {
        for db in [15.0, 23.0] {
            let input = with_tail(2_400, db, 4_800);
            assert_eq!(
                trim_trailing_breath(input.clone(), 24_000),
                input,
                "{db} dB"
            );
        }
        let trimmed = trim_trailing_breath(with_tail(2_400, 25.0, 4_800), 24_000);
        assert_eq!(trimmed.len(), 3_840, "25 dB");
    }

    #[test]
    fn the_last_loud_frame_counts_even_after_a_quiet_gap() {
        let mut input = with_tail(2_400, 34.0, 4_800);
        input.extend(tone(below(10.0), 240));
        input.extend(tone(below(34.0), 4_800));
        let trimmed = trim_trailing_breath(input, 24_000);
        assert_eq!(trimmed.len(), 7_440 + 1_440);
    }

    #[test]
    fn a_tail_of_60_ms_or_less_is_left_alone() {
        for (case, input) in [
            ("sound to the end", tone(LOUD, 2_400)),
            ("exactly 60 ms of quiet", with_tail(2_400, 34.0, 1_440)),
            ("short last frame", with_tail(2_400, 34.0, 100)),
            ("short loud last frame", tone(LOUD, 2_500)),
        ] {
            assert_eq!(trim_trailing_breath(input.clone(), 24_000), input, "{case}");
        }
        let trimmed = trim_trailing_breath(with_tail(2_400, 34.0, 1_441), 24_000);
        assert_eq!(trimmed.len(), 3_840, "one sample over 60 ms");
    }

    #[test]
    fn a_short_last_frame_is_measured_over_its_own_length() {
        let mut input = with_tail(2_400, 34.0, 4_800);
        input.extend(tone(below(20.0), 24));
        assert_eq!(trim_trailing_breath(input.clone(), 24_000), input);
    }

    #[test]
    fn empty_silent_and_rateless_clips_are_unchanged() {
        assert_eq!(trim_trailing_breath(Vec::new(), 24_000), Vec::<f32>::new());
        let silent = vec![0.0; 4_800];
        assert_eq!(trim_trailing_breath(silent.clone(), 24_000), silent);
        let input = with_tail(2_400, 34.0, 4_800);
        assert_eq!(trim_trailing_breath(input.clone(), 0), input);
    }

    fn assert_level(samples: &[f32], rate: u32, expected: f32) {
        let level = ending_level_db(samples, rate);
        assert!(
            (level - expected).abs() < 0.1,
            "{level} dB, expected {expected} dB at {rate} Hz"
        );
    }

    #[test]
    fn the_ending_level_is_relative_to_the_loudest_frame() {
        assert!((LOUD_ENDING_DB - -20.0).abs() < f32::EPSILON);
        for (rate, frame) in [(24_000, 240), (16_000, 160)] {
            assert_level(&tone(LOUD, frame * 10), rate, 0.0);
            for db in [12.0, 34.0] {
                for tail in [frame * 2, frame * 5] {
                    assert_level(&with_tail(frame * 10, db, tail), rate, -db);
                }
            }
        }
    }

    #[test]
    fn the_ending_level_is_the_louder_of_the_last_two_frames() {
        assert_level(&with_tail(2_400, 30.0, 240), 24_000, 0.0);
        assert_level(&with_tail(2_400, 30.0, 480), 24_000, -30.0);
    }

    #[test]
    fn trailing_near_silence_is_skipped_when_measuring_the_ending() {
        assert_level(&with_tail(2_400, 75.0, 1_200), 24_000, 0.0);
        assert_level(&with_tail(2_400, 65.0, 1_200), 24_000, -65.0);
    }

    #[test]
    fn a_clip_with_nothing_to_measure_has_no_ending_level() {
        for (samples, rate) in [
            (Vec::new(), 24_000),
            (vec![0.0; 4_800], 24_000),
            (tone(LOUD, 2_400), 0),
        ] {
            let level = ending_level_db(&samples, rate);
            assert!(level.is_infinite() && level < 0.0, "{level} at {rate} Hz");
        }
        assert_level(&tone(LOUD, 100), 24_000, 0.0);
    }

    #[test]
    fn a_rate_below_100_hz_does_not_panic() {
        assert_eq!(
            trim_trailing_breath(vec![0.5, 0.0, 0.0], 50),
            vec![0.5, 0.0, 0.0]
        );
    }
}
