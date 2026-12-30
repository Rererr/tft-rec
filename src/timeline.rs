//! 録音した音声を、録画開始からの時刻に揃えて並べるバッファ。
//! ゲームが無音の間は録音データが届かないことがあるので、足りない区間は無音で埋める。

use std::collections::VecDeque;

pub const RATE: i64 = 48_000;
pub const CHANNELS: usize = 2;
/// これ以下のずれは録音時刻の揺れとみなし、つなぎ目の雑音を避けるために詰めて並べる
const JITTER_FRAMES: i64 = RATE * 30 / 1000;

/// これ以上の空白は、PC のスリープなどで時計だけが進んだもの。無音で埋めずに捨てる
pub const MAX_GAP_SECONDS: i64 = 60;

#[derive(Default)]
pub struct Timeline {
    /// `samples` の先頭にあたる時刻（サンプル数）
    base: i64,
    samples: VecDeque<i16>,
}

impl Timeline {
    /// `position` は録画開始からのサンプル位置。`data` はステレオで交互に並ぶ。
    pub fn push(&mut self, position: i64, data: &[i16]) {
        let end = self.base + (self.samples.len() / CHANNELS) as i64;
        let gap = position - end;
        if gap > MAX_GAP_SECONDS * RATE {
            return;
        }
        let mut skip = 0;
        if gap > JITTER_FRAMES {
            let padded = self.samples.len() + gap as usize * CHANNELS;
            self.samples.resize(padded, 0);
        } else if gap < -JITTER_FRAMES {
            skip = (-gap) as usize * CHANNELS;
        }
        self.samples.extend(data.iter().skip(skip));
    }

    /// 先頭から `mix` の長さ分を、`percent` の音量で加算して取り除く。
    pub fn mix_into(&mut self, mix: &mut [i32], percent: i32) {
        let available = self.samples.len().min(mix.len());
        for (out, sample) in mix.iter_mut().zip(self.samples.drain(..available)) {
            *out += i32::from(sample) * percent / 100;
        }
        self.base += (mix.len() / CHANNELS) as i64;
    }
}

pub fn to_pcm(mix: &[i32]) -> Vec<i16> {
    mix.iter()
        .map(|s| (*s).clamp(i16::MIN.into(), i16::MAX.into()) as i16)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(t: &mut Timeline, frames: usize) -> Vec<i32> {
        let mut mix = vec![0; frames * CHANNELS];
        t.mix_into(&mut mix, 100);
        mix
    }

    #[test]
    fn gap_is_filled_with_silence() {
        let mut t = Timeline::default();
        t.push(4800, &[7; 200]);
        let mix = take(&mut t, 4900);
        assert!(mix[..9600].iter().all(|s| *s == 0));
        assert!(mix[9600..].iter().all(|s| *s == 7));
    }

    #[test]
    fn small_jitter_stays_contiguous() {
        let mut t = Timeline::default();
        t.push(0, &[1; 960]);
        t.push(490, &[2; 960]);
        let mix = take(&mut t, 960);
        assert_eq!((mix[959], mix[960]), (1, 2));
    }

    #[test]
    fn late_data_does_not_shift_later_audio() {
        let mut t = Timeline::default();
        assert!(take(&mut t, 9600).iter().all(|s| *s == 0));
        // 4800 から 14400 までのデータのうち、書き出し済みの 9600 より前は捨てる
        t.push(4800, &[5; 9600 * CHANNELS]);
        let mix = take(&mut t, 9600);
        assert!(mix[..4800 * CHANNELS].iter().all(|s| *s == 5));
        assert!(mix[4800 * CHANNELS..].iter().all(|s| *s == 0));
    }

    #[test]
    fn mixing_adds_sources_and_clips() {
        let (mut a, mut b) = (Timeline::default(), Timeline::default());
        a.push(0, &[30_000, 100]);
        b.push(0, &[30_000, -50]);
        let mut mix = vec![0; 2];
        a.mix_into(&mut mix, 100);
        b.mix_into(&mut mix, 100);
        assert_eq!(to_pcm(&mix), [i16::MAX, 50]);
    }

    #[test]
    fn a_gap_made_by_sleep_is_not_filled() {
        let mut timeline = Timeline::default();
        timeline.push(0, &[1, 1]);
        timeline.push(8 * 3600 * RATE, &[2, 2]);
        assert_eq!(timeline.samples.len(), 2);
        timeline.push(MAX_GAP_SECONDS * RATE, &[3, 3]);
        assert_eq!(
            timeline.samples.len(),
            (MAX_GAP_SECONDS * RATE + 1) as usize * CHANNELS
        );
    }
}
