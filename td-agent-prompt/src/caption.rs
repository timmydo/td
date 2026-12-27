//! When dictated speech is worth a caption, and how its words are joined.
//! The host owns the microphone and the samples.

/// 200 ms of 16 kHz mono signed 16-bit samples, the microphone's unit.
pub const BLOCK_BYTES: usize = 6400;

pub fn peak(pcm: &[u8]) -> u16 {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
        .max()
        .unwrap_or(0)
}

pub fn quiet_clip(pcm: &[u8]) -> bool {
    peak(pcm) < 64
}

/// One recording's speech, cut where the speaker pauses or a clip is long
/// enough to caption.
#[derive(Default)]
pub struct Segments {
    sent: u8,
    audible: bool,
    quiet: usize,
}

impl Segments {
    /// Captions one recording may ask for.
    // The shortest segment takes four blocks. Allow the last partial one.
    pub const LIMIT: u8 = crate::VOICE_BLOCKS.div_ceil(4) as u8;

    pub fn exhausted(&self) -> bool {
        self.sent >= Self::LIMIT
    }

    /// Whether the segment has any speech.
    pub fn audible(&self) -> bool {
        self.audible
    }

    /// Take the next block into the segment. False for silence before the
    /// first word, which is not kept.
    pub fn hear(&mut self, block: &[u8]) -> bool {
        let speech = peak(block) > 128;
        if !self.audible && !speech {
            return false;
        }
        self.audible = true;
        self.quiet = if speech { 0 } else { self.quiet + 1 };
        true
    }

    /// Whether a segment of `bytes` is due: the first sooner than the rest,
    /// and any at a pause.
    pub fn ready(&self, bytes: usize) -> bool {
        let due = if self.sent == 0 { 5 } else { 9 };
        bytes >= due * BLOCK_BYTES || (self.quiet >= 2 && bytes >= 4 * BLOCK_BYTES)
    }

    pub fn sent(&mut self) {
        self.sent = self.sent.saturating_add(1);
        self.audible = false;
        self.quiet = 0;
    }
}

/// Show `text` after the first `confirmed` bytes of `words`, and answer how
/// many are confirmed now: `done` confirms what it adds.
pub fn add_caption(words: &mut [u8], confirmed: usize, text: &[u8], done: bool) -> usize {
    let Some(out) = words.get_mut(confirmed..) else {
        return confirmed;
    };
    let text = text
        .split(|&b| b == 0)
        .next()
        .unwrap_or_default()
        .trim_ascii();
    out.fill(0);
    let gap = usize::from(confirmed != 0 && !text.is_empty());
    if out.len() <= gap {
        return confirmed;
    }
    let Some((prefix, tail)) = out.split_at_mut_checked(gap) else {
        return confirmed;
    };
    prefix.fill(b' ');
    crate::display(tail, text);
    if done {
        confirmed + gap + tail.iter().take_while(|&&b| b != 0).count()
    } else {
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wave_measures_signed_samples_and_quiet_clips() {
        assert_eq!(peak(&i16::MIN.to_le_bytes()), 32768);
        assert!(quiet_clip(&[0; 3200]));
        assert!(!quiet_clip(&[0, 2, 0, 0]));
    }

    #[test]
    fn a_segment_starts_at_speech_and_ends_at_a_pause_or_its_length() {
        let (loud, still) = ([1; BLOCK_BYTES], [0; BLOCK_BYTES]);
        let mut segments = Segments::default();
        assert!(!segments.hear(&still) && !segments.audible());
        assert!(segments.hear(&loud) && segments.audible());
        assert!(!segments.ready(4 * BLOCK_BYTES));
        assert!(segments.ready(5 * BLOCK_BYTES));
        assert!(segments.hear(&still) && segments.hear(&still));
        assert!(!segments.ready(3 * BLOCK_BYTES));
        assert!(segments.ready(4 * BLOCK_BYTES));

        segments.sent();
        assert!(!segments.audible());
        assert!(segments.hear(&loud));
        assert!(!segments.ready(8 * BLOCK_BYTES));
        assert!(segments.ready(9 * BLOCK_BYTES));
        for _ in 1..Segments::LIMIT {
            assert!(!segments.exhausted());
            segments.sent();
        }
        assert!(segments.exhausted());
    }

    #[test]
    fn captions_join_with_one_space_and_only_the_last_is_replaced() {
        let mut words = [0; 512];
        let mut confirmed = add_caption(&mut words, 0, b" Open ", true);
        confirmed = add_caption(&mut words, confirmed, b" ", true);
        assert_eq!(confirmed, 4);
        assert_eq!(add_caption(&mut words, confirmed, b"ma", false), 4);
        assert!(words.starts_with(b"Open ma\0"));
        assert_eq!(add_caption(&mut words, confirmed, b"news", true), 9);
        assert!(words.starts_with(b"Open news\0"));

        // Full: nothing more is shown or confirmed.
        assert_eq!(add_caption(&mut words, 0, &[b'x'; 600], true), 512);
        assert_eq!(add_caption(&mut words, 512, b"y", true), 512);
        assert_eq!(words, [b'x'; 512]);
    }
}
