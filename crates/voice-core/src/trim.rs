//! Trimming the quiet sound, such as a breath, that follows the last word of a finished clip.

/// A frame is loud when its mean square is at least this fraction of the loudest frame's: -24 dB.
const LOUD_POWER_RATIO: f32 = 0.003_981_071_7;
/// Frames are 10 ms long.
const FRAMES_PER_SECOND: u32 = 100;
/// Milliseconds kept after the last loud frame, all of them faded.
const FADE_MS: u64 = 60;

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
    let frame_len = to_len(u64::from(sample_rate_hz.div_euclid(FRAMES_PER_SECOND))).max(1);
    let fade_len = to_len(
        u64::from(sample_rate_hz)
            .saturating_mul(FADE_MS)
            .div_euclid(1_000),
    );
    let loudest = samples
        .chunks(frame_len)
        .map(mean_square)
        .fold(0.0, f32::max);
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

    #[test]
    fn a_rate_below_100_hz_does_not_panic() {
        assert_eq!(
            trim_trailing_breath(vec![0.5, 0.0, 0.0], 50),
            vec![0.5, 0.0, 0.0]
        );
    }
}
