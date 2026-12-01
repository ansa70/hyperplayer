//! Processing on the way to the output, in `f64` so it adds no rounding noise of its own:
//! the equalizer, effects, volume and a limiter (`Chain`), then, for the exclusive output, the
//! conversion to the device's integers (`Quantizer`).
//!
//! It comes after the tracks are joined and mixed, so the filters, which remember the
//! last few samples, go on undisturbed from one track to the next.

use std::time::Duration;

use crate::eq::{self, BANDS, Biquad, Sound};

/// How long a volume change takes: long enough not to click.
const RAMP: Duration = Duration::from_millis(20);

/// A volume that glides to each new setting.
pub struct Volume {
    current: f64,
    target: f64,
    step: f64,
    /// Frames a change takes.
    ramp: f64,
}

impl Volume {
    pub fn new(volume: f64, rate: u32) -> Self {
        Self {
            current: volume,
            target: volume,
            step: 0.0,
            ramp: (f64::from(rate) * RAMP.as_secs_f64()).max(1.0),
        }
    }

    pub fn set(&mut self, volume: f64) {
        self.target = volume;
        self.step = (volume - self.current) / self.ramp;
    }

    /// The volume for the next frame; exactly the one set, once it's there.
    pub fn next_frame(&mut self) -> f64 {
        if self.current != self.target {
            self.current += self.step;
            let there = if self.step > 0.0 {
                self.current >= self.target
            } else {
                self.current <= self.target
            };
            if there || self.step == 0.0 {
                self.current = self.target;
            }
        }
        self.current
    }
}

/// Crossfeed by the Bauer stereophonic-to-binaural method, as libbs2b does it
/// (<https://bs2b.sourceforge.net>): each ear gets its own channel with the bass turned
/// down a little, and the other one's bass, which comes a little later by going through
/// its low-pass filter, like sound on its way around the head.
#[derive(Clone)]
struct Crossfeed {
    /// The level and feedback of the other channel's low-pass filter.
    low: [f64; 2],
    /// The own channel's high shelf: for this sample, the last one, and feedback.
    high: [f64; 3],
    gain: f64,
    /// Per channel: both filters' last output, and the last sample.
    memory: [[f64; 3]; 2],
}

impl Crossfeed {
    fn new(crossfeed: eq::Crossfeed, rate: f64) -> Option<Self> {
        let (cut, level) = crossfeed.parameters()?;
        let linear = |db: f64| 10f64.powf(db / 20.0);
        let low_db = -level * 5.0 / 6.0 - 3.0;
        let low = linear(low_db);
        let high = 1.0 - linear(level / 6.0 - 3.0);
        // Where the own channel's shelf must be for mono sound to stay about even.
        let high_cut = cut * 2f64.powf((low_db - 20.0 * high.log10()) / 12.0);
        let feedback = |cut: f64| (-std::f64::consts::TAU * cut / rate).exp();
        let (x_low, x_high) = (feedback(cut), feedback(high_cut));
        Some(Self {
            low: [low * (1.0 - x_low), x_low],
            high: [1.0 - high * (1.0 - x_high), -x_high, x_high],
            // Mono bass keeps its level.
            gain: 1.0 / (1.0 - high + low),
            memory: [[0.0; 3]; 2],
        })
    }

    fn process(&mut self, frame: &mut [f64; 2]) {
        for (memory, &sample) in self.memory.iter_mut().zip(&*frame) {
            let [low, high, last] = *memory;
            *memory = [
                self.low[0] * sample + self.low[1] * low,
                self.high[0] * sample + self.high[1] * last + self.high[2] * high,
                sample,
            ];
        }
        let [left, right] = &self.memory;
        *frame = [
            (left[1] + right[0]) * self.gain,
            (right[1] + left[0]) * self.gain,
        ];
    }
}

/// Each filter's memory, for one channel.
type Memory = [[f64; 2]; BANDS];

/// A sound's equalizer and effects as filters, ready to run.
#[derive(Clone)]
struct Filters {
    /// Linear.
    preamp: f64,
    bands: [Option<Biquad>; BANDS],
    /// Per channel.
    memory: Vec<Memory>,
    /// The effects are for the first two channels: the front ones, if there are more.
    crossfeed: Option<Crossfeed>,
    balance: [f64; 2],
}

impl Filters {
    fn new(sound: &Sound, rate: u32, channels: usize) -> Self {
        let rate = f64::from(rate);
        let (preamp, bands) = if sound.eq_on {
            let preamp = 10f64.powf(sound.curve.preamp_at(rate) / 20.0);
            (preamp, sound.curve.bands.map(|band| band.biquad(rate)))
        } else {
            (1.0, [None; BANDS])
        };
        let (crossfeed, balance) = if channels >= 2 {
            let crossfeed = Crossfeed::new(sound.effects.crossfeed, rate);
            (crossfeed, sound.effects.levels())
        } else {
            (None, [1.0; 2])
        };
        Self {
            preamp,
            bands,
            memory: vec![[[0.0; 2]; BANDS]; channels],
            crossfeed,
            balance,
        }
    }

    /// Changes nothing.
    fn flat(&self) -> bool {
        self.preamp == 1.0
            && self.bands.iter().all(Option::is_none)
            && self.crossfeed.is_none()
            && self.balance == [1.0; 2]
    }

    /// Takes over from `old`: with its memory, the filters needn't settle first.
    fn follow(&mut self, old: &Self) {
        self.memory.copy_from_slice(&old.memory);
        for (i, band) in self.bands.iter().enumerate() {
            if band.is_none() || old.bands[i].is_none() {
                for memory in &mut self.memory {
                    memory[i] = [0.0; 2];
                }
            }
        }
        if let (Some(new), Some(old)) = (&mut self.crossfeed, &old.crossfeed) {
            new.memory = old.memory;
        }
    }

    fn process(&mut self, frame: &mut [f64]) {
        for (channel, sample) in frame.iter_mut().enumerate() {
            *sample = self.sample(channel, *sample);
        }
        if let Some(front) = frame.first_chunk_mut::<2>() {
            if let Some(crossfeed) = &mut self.crossfeed {
                crossfeed.process(front);
            }
            for (sample, level) in front.iter_mut().zip(self.balance) {
                *sample *= level;
            }
        }
    }

    fn sample(&mut self, channel: usize, sample: f64) -> f64 {
        let mut x = sample * self.preamp;
        for (band, memory) in self.bands.iter().zip(&mut self.memory[channel]) {
            if let Some(Biquad { b, a }) = band {
                // Transposed direct form II.
                let y = b[0] * x + memory[0];
                memory[0] = b[1] * x - a[0] * y + memory[1];
                memory[1] = b[2] * x - a[1] * y;
                x = y;
            }
        }
        x
    }

    /// Ends decays far below anything audible: they'd go on to numbers so small that
    /// processors get very slow with them.
    fn flush(&mut self) {
        let crossfeed = self.crossfeed.iter_mut().flat_map(|c| &mut c.memory);
        let bands = self.memory.iter_mut().flatten().flatten();
        for value in bands.chain(crossfeed.flatten()) {
            if value.abs() < 1e-20 {
                *value = 0.0;
            }
        }
    }
}

/// Keeps peaks from going past full scale, where they'd be cut off: turns the sound down
/// at once, all channels alike, then slowly back up. With the automatic pre-amp it seldom
/// has to. It doesn't look ahead, so it adds no delay.
struct Limiter {
    gain: f64,
    recovery: f64,
}

impl Limiter {
    const RECOVERY: Duration = Duration::from_millis(100);

    fn new(rate: u32) -> Self {
        Self {
            gain: 1.0,
            recovery: 1.0 / (f64::from(rate) * Self::RECOVERY.as_secs_f64()).max(1.0),
        }
    }

    /// Returns whether it changed `frame`.
    fn process(&mut self, frame: &mut [f64]) -> bool {
        let peak = frame.iter().fold(0.0f64, |peak, s| peak.max(s.abs()));
        if self.gain < 1.0 {
            self.gain += (1.0 - self.gain) * self.recovery;
            if self.gain > 1.0 - 1e-6 {
                self.gain = 1.0;
            }
        }
        if peak * self.gain > 1.0 {
            self.gain = 1.0 / peak;
        }
        if self.gain == 1.0 {
            return false;
        }
        for sample in frame {
            *sample *= self.gain;
        }
        true
    }
}

/// A new sound for a `Chain`, worked out beforehand: that takes too long to do while
/// the audio thread waits for the chain.
pub struct Prepared {
    sound: Sound,
    filters: Filters,
}

impl Prepared {
    /// For a chain with this rate and number of channels.
    pub fn new(sound: &Sound, rate: u32, channels: usize) -> Self {
        Self {
            sound: *sound,
            filters: Filters::new(sound, rate, channels),
        }
    }
}

/// The equalizer, the effects, the volume and the limiter. Changes are smooth: what the
/// old filters give fades into what the new ones do.
pub struct Chain {
    sound: Sound,
    filters: Filters,
    /// The filters being replaced, while they fade out.
    old: Option<Filters>,
    /// Frames of the fade still to go.
    fading: u32,
    fade: u32,
    /// What to change to after that, if it was changed again meanwhile.
    queued: Option<Filters>,
    /// Filters no longer used, kept so they aren't freed on the audio thread.
    unused: Vec<Filters>,
    /// What `old` gives, during a fade.
    before: Vec<f64>,
    volume: Volume,
    limiter: Limiter,
    /// Frames until the next `Filters::flush`.
    flush: u32,
}

impl Chain {
    const FLUSH_EVERY: u32 = 1024;

    pub fn new(rate: u32, channels: usize, volume: f32, sound: &Sound) -> Self {
        Self {
            sound: *sound,
            filters: Filters::new(sound, rate, channels),
            old: None,
            fading: 0,
            fade: ((f64::from(rate) * RAMP.as_secs_f64()) as u32).max(1),
            queued: None,
            // Never more than these between two changes (see `set_sound`).
            unused: Vec::with_capacity(4),
            before: vec![0.0; channels],
            volume: Volume::new(volume.into(), rate),
            limiter: Limiter::new(rate),
            flush: Self::FLUSH_EVERY,
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume.set(volume.into());
    }

    pub fn set_sound(&mut self, new: Prepared) {
        if self.sound != new.sound {
            self.sound = new.sound;
            self.unused.clear();
            self.queued = Some(new.filters);
        }
    }

    /// Processes one frame, a sample per channel. Returns whether that changed it.
    pub fn process(&mut self, frame: &mut [f64]) -> bool {
        let mut changed = self.shape(frame);
        let volume = self.volume.next_frame();
        if volume != 1.0 {
            changed = true;
            for sample in &mut *frame {
                *sample *= volume;
            }
        }
        changed | self.limiter.process(frame)
    }

    /// The equalizer and the effects.
    fn shape(&mut self, frame: &mut [f64]) -> bool {
        if self.fading == 0
            && let Some(mut new) = self.queued.take()
        {
            new.follow(&self.filters);
            self.old = Some(std::mem::replace(&mut self.filters, new));
            self.fading = self.fade;
        }
        self.flush -= 1;
        if self.flush == 0 {
            self.flush = Self::FLUSH_EVERY;
            self.filters.flush();
        }
        let Some(old) = &mut self.old else {
            if self.filters.flat() {
                return false;
            }
            self.filters.process(frame);
            return true;
        };
        self.fading -= 1;
        let left = f64::from(self.fading) / f64::from(self.fade);
        self.before.copy_from_slice(frame);
        old.process(&mut self.before);
        self.filters.process(frame);
        for (after, before) in frame.iter_mut().zip(&self.before) {
            *after += (before - *after) * left;
        }
        if self.fading == 0
            && let Some(old) = self.old.take()
            && self.unused.len() < self.unused.capacity()
        {
            self.unused.push(old);
        }
        true
    }
}

/// Turns samples into a device's integers. While all of them are exactly such integers
/// already, they stay just that. Rounding others would distort quiet music, so (with
/// `dither`) a little noise (triangular, ±1 step) is added first, which turns the
/// distortion into a steady, very quiet hiss.
pub struct Quantizer {
    bits: u16,
    scale: f64,
    dither: bool,
    /// Frames to go on dithering for. It isn't switched for each sample, as the noise
    /// would then follow the music.
    remaining: u32,
    hold: u32,
    random: u64,
}

impl Quantizer {
    /// How long dithering goes on after the last sample that needed it.
    pub const HOLD: Duration = Duration::from_millis(500);

    pub fn new(bits: u16, rate: u32, dither: bool) -> Self {
        Self {
            bits,
            scale: f64::from(1u32 << (bits - 1)),
            dither,
            remaining: 0,
            hold: (f64::from(rate) * Self::HOLD.as_secs_f64()) as u32,
            random: 0x9e37_79b9_7f4a_7c15,
        }
    }

    pub fn bits(&self) -> u16 {
        self.bits
    }

    /// The value of an integer from `frame`, as a sample again.
    pub fn sample(&self, value: i32) -> f64 {
        f64::from(value) / self.scale
    }

    pub fn frame<const N: usize>(&mut self, frame: [f64; N]) -> [i32; N] {
        let scaled = frame.map(|s| s * self.scale);
        if scaled.iter().any(|s| s.fract() != 0.0) {
            self.remaining = self.hold;
        } else {
            self.remaining = self.remaining.saturating_sub(1);
        }
        let dithering = self.dither && self.remaining > 0;
        scaled.map(|s| {
            let noise = if dithering {
                self.uniform() - self.uniform()
            } else {
                0.0
            };
            // Clamped, not wrapped around: lossy decoders and mixing overshoot full scale.
            (s + noise).round().clamp(-self.scale, self.scale - 1.0) as i32
        })
    }

    /// A random number from 0 to 1 (xorshift64*).
    fn uniform(&mut self) -> f64 {
        self.random ^= self.random >> 12;
        self.random ^= self.random << 25;
        self.random ^= self.random >> 27;
        let bits = self.random.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11;
        bits as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_glides_then_is_exact() {
        let mut v = Volume::new(1.0, 1000); // 20 frames
        assert_eq!(v.next_frame(), 1.0);
        v.set(0.3);
        let steps: Vec<f64> = (0..25).map(|_| v.next_frame()).collect();
        assert!(
            steps
                .windows(2)
                .all(|w| w[1] <= w[0] && w[0] - w[1] < 0.036)
        );
        assert!(steps[10] > 0.3);
        assert_eq!(steps[24], 0.3);
        // Changed again on the way: no jump either.
        v.set(1.0);
        let on_the_way = (0..5).map(|_| v.next_frame()).last().unwrap();
        v.set(0.0);
        assert!((v.next_frame() - on_the_way).abs() < 0.036);
        v.set(1.0);
        assert_eq!((0..25).map(|_| v.next_frame()).last(), Some(1.0));
    }

    /// Runs a stereo sine of `level` through `chain`, the right channel at half of it, and
    /// returns what came out.
    fn sine(chain: &mut Chain, freq: f64, level: f64, frames: usize, from: usize) -> Vec<[f64; 2]> {
        (from..from + frames)
            .map(|i| {
                let s = (std::f64::consts::TAU * freq * i as f64 / 48_000.0).sin() * level;
                let mut frame = [s, s / 2.0];
                chain.process(&mut frame);
                frame
            })
            .collect()
    }

    fn set(chain: &mut Chain, equalizer: &Sound) {
        chain.set_sound(Prepared::new(equalizer, 48_000, 2));
    }

    fn rms(frames: &[[f64; 2]], channel: usize) -> f64 {
        let sum: f64 = frames.iter().map(|f| f[channel] * f[channel]).sum();
        (sum / frames.len() as f64).sqrt()
    }

    /// One band, on, with no pre-amp.
    fn peak(freq: f64, gain: f64) -> Sound {
        let mut equalizer = Sound {
            eq_on: true,
            ..Sound::default()
        };
        equalizer.curve.preamp = Some(0.0);
        equalizer.curve.bands[4].freq = freq;
        equalizer.curve.bands[4].gain = gain;
        equalizer
    }

    #[test]
    fn a_flat_chain_changes_nothing() {
        let on = Sound {
            eq_on: true,
            ..Sound::default()
        };
        let off = Sound {
            eq_on: false,
            ..peak(1000.0, 6.0)
        };
        for equalizer in [Sound::default(), on, off] {
            let mut chain = Chain::new(48_000, 2, 1.0, &equalizer);
            for value in [0.123_456_789, -1.0, 1.0, 0.0] {
                let mut frame = [value, -value];
                assert!(!chain.process(&mut frame));
                assert_eq!(frame, [value, -value]);
            }
        }
    }

    #[test]
    fn the_filters_do_what_the_response_says() {
        // All twelve bands at once, of different kinds, on both channels.
        let mut equalizer = peak(0.0, 0.0);
        let curve = &mut equalizer.curve;
        for (i, band) in curve.bands.iter_mut().enumerate() {
            *band = crate::eq::Band {
                gain: if i % 2 == 0 { 3.0 } else { -4.0 },
                ..crate::eq::Curve::default().bands[i]
            };
        }
        curve.preamp = Some(-9.0);
        for freq in [30.0, 250.0, 1000.0, 6000.0, 15_000.0] {
            let mut chain = Chain::new(48_000, 2, 1.0, &equalizer);
            sine(&mut chain, freq, 0.1, 48_000, 0); // settle
            let out = sine(&mut chain, freq, 0.1, 48_000, 48_000);
            let response = equalizer.curve.response(48_000.0, [freq].into_iter())[0] - 9.0;
            for (channel, level) in [(0, 0.1), (1, 0.05)] {
                let input = level / std::f64::consts::SQRT_2;
                let gain = 20.0 * (rms(&out, channel) / input).log10();
                assert!(
                    (gain - response).abs() < 0.01,
                    "{freq} Hz: {gain}, {response}"
                );
            }
        }
    }

    /// With the settings to start with, as when dragging a band up or down.
    #[test]
    fn changing_a_band_leaves_the_others_alone() {
        for gain in [12.0, -12.0] {
            let mut sound = Sound {
                eq_on: true,
                ..Sound::default()
            };
            for (freq, change) in [(80.0, 0.0), (800.0, gain), (8000.0, 0.0)] {
                let mut chain = Chain::new(48_000, 2, 1.0, &Sound::default());
                for step in 1..=12 {
                    sound.curve.bands[6].gain = gain * f64::from(step) / 12.0; // 800 Hz
                    set(&mut chain, &sound);
                    sine(&mut chain, freq, 0.1, 100, 0);
                }
                sine(&mut chain, freq, 0.1, 48_000, 0);
                let out = sine(&mut chain, freq, 0.1, 48_000, 48_000);
                let heard = 20.0 * (rms(&out, 0) / (0.1 / std::f64::consts::SQRT_2)).log10();
                assert!(
                    (heard - change).abs() < 0.1,
                    "{gain} dB, {freq} Hz: {heard}"
                );
            }
        }
    }

    #[test]
    fn equalizer_changes_dont_click() {
        let mut chain = Chain::new(48_000, 2, 1.0, &peak(1000.0, 0.0));
        let freq = 100.0;
        let mut out = sine(&mut chain, freq, 0.2, 4800, 0);
        // As while dragging a band: changed again and again, mid-fade.
        for i in 0..50 {
            set(&mut chain, &peak(100.0 + f64::from(i), f64::from(i % 13)));
            out.extend(sine(&mut chain, freq, 0.2, 100, out.len()));
        }
        set(&mut chain, &Sound::default());
        out.extend(sine(&mut chain, freq, 0.2, 4800, out.len()));
        // A click would bend the curve far more sharply than the sine itself does, even
        // boosted by 12 dB.
        let bend = std::f64::consts::TAU * freq / 48_000.0;
        let limit = 0.2 * 4.0 * bend * bend * 3.0;
        for (i, w) in out.windows(3).enumerate() {
            let sharp = (w[0][0] - 2.0 * w[1][0] + w[2][0]).abs();
            assert!(sharp < limit, "at {i}: {sharp} > {limit}");
        }
        // Off again, it leaves the samples exactly alone.
        let mut frame = [0.3, 0.1];
        assert!(!chain.process(&mut frame));
        assert_eq!(frame, [0.3, 0.1]);
    }

    #[test]
    fn the_last_of_several_quick_changes_wins() {
        let mut chain = Chain::new(48_000, 2, 1.0, &Sound::default());
        for gain in [12.0, -12.0, 6.0] {
            set(&mut chain, &peak(1000.0, gain));
            sine(&mut chain, 1000.0, 0.1, 10, 0);
        }
        sine(&mut chain, 1000.0, 0.1, 48_000, 0);
        let out = sine(&mut chain, 1000.0, 0.1, 48_000, 48_000);
        let gain = 20.0 * (rms(&out, 0) / (0.1 / std::f64::consts::SQRT_2)).log10();
        assert!((gain - 6.0).abs() < 0.01, "{gain}");
    }

    fn with_effects(crossfeed: eq::Crossfeed, balance: f64) -> Sound {
        Sound {
            effects: eq::Effects { crossfeed, balance },
            ..Sound::default()
        }
    }

    /// Each ear's level, in dB, for a sine at `freq` in the given channels.
    fn ears(crossfeed: eq::Crossfeed, freq: f64, rate: u32, input: [f64; 2]) -> [f64; 2] {
        let mut chain = Chain::new(rate, 2, 1.0, &with_effects(crossfeed, 0.0));
        let mut power = [0.0; 2];
        for i in 0..rate {
            let s = (std::f64::consts::TAU * freq * f64::from(i) / f64::from(rate)).sin() * 0.5;
            let mut frame = input.map(|level| level * s);
            chain.process(&mut frame);
            if i >= rate / 2 {
                for (power, sample) in power.iter_mut().zip(frame) {
                    *power += sample * sample;
                }
            }
        }
        let full = f64::from(rate / 2) * 0.125;
        power.map(|p| 10.0 * (p / full).max(1e-20).log10())
    }

    #[test]
    fn crossfeed_lets_the_other_ear_hear_the_bass() {
        for (_, crossfeed) in eq::Crossfeed::ALL {
            let Some((_, level)) = crossfeed.parameters() else {
                continue;
            };
            for rate in [44_100, 192_000] {
                // As much quieter than the near ear as it should be, on either side…
                let [near, far] = ears(crossfeed, 20.0, rate, [1.0, 0.0]);
                assert!(
                    (near - far - level).abs() < 0.1,
                    "{crossfeed:?}: {near}, {far}"
                );
                let mirrored = ears(crossfeed, 20.0, rate, [0.0, 1.0]);
                assert!((mirrored[0] - far).abs() < 1e-9 && (mirrored[1] - near).abs() < 1e-9);
                // …but hardly any treble, which the head blocks.
                let [near, far] = ears(crossfeed, 10_000.0, rate, [1.0, 0.0]);
                assert!(near - far > 20.0, "{crossfeed:?}: {near}, {far}");
                // Sound from the middle stays there, at about the same level everywhere.
                for (freq, tolerance) in [(20.0, 0.05), (700.0, 2.5), (10_000.0, 2.5)] {
                    let [left, right] = ears(crossfeed, freq, rate, [1.0, 1.0]);
                    assert!((left - right).abs() < 1e-9);
                    assert!(
                        left.abs() < tolerance && left < 0.05,
                        "{crossfeed:?}: {left}"
                    );
                }
            }
        }
    }

    #[test]
    fn balance_turns_one_side_down() {
        let mut chain = Chain::new(48_000, 2, 1.0, &with_effects(eq::Crossfeed::Off, 0.25));
        let mut frame = [0.5, 0.5];
        assert!(chain.process(&mut frame));
        assert_eq!(frame, [0.375, 0.5]);
        // Only the front channels of more; nothing to balance with one.
        let mut chain = Chain::new(48_000, 6, 1.0, &with_effects(eq::Crossfeed::Off, -1.0));
        let mut frame = [0.5; 6];
        chain.process(&mut frame);
        assert_eq!(frame, [0.5, 0.0, 0.5, 0.5, 0.5, 0.5]);
        let sound = with_effects(eq::Crossfeed::Strong, 1.0);
        let mut chain = Chain::new(48_000, 1, 1.0, &sound);
        assert!(!chain.process(&mut [0.5]));
    }

    #[test]
    fn effects_dont_click_and_leave_nothing_behind() {
        let mut chain = Chain::new(48_000, 2, 1.0, &Sound::default());
        let (freq, level) = (100.0, 0.5);
        let mut out = sine(&mut chain, freq, level, 4800, 0);
        for (i, (_, crossfeed)) in eq::Crossfeed::ALL.iter().cycle().take(12).enumerate() {
            let balance = if i % 2 == 0 { -1.0 } else { 1.0 };
            set(&mut chain, &with_effects(*crossfeed, balance));
            out.extend(sine(&mut chain, freq, level, 700 + i * 60, out.len()));
        }
        set(&mut chain, &Sound::default());
        out.extend(sine(&mut chain, freq, level, 4800, out.len()));
        // Between one sample and the next: no more than the sine itself moves, plus the
        // fade's share of the whole way between the two sounds.
        let limit = level * std::f64::consts::TAU * freq / 48_000.0 + 2.0 * level / 960.0;
        for (i, w) in out.windows(2).enumerate() {
            for (after, before) in w[1].iter().zip(w[0]) {
                let step = (after - before).abs();
                assert!(step < limit * 1.5, "at {i}: {step} > {limit}");
            }
        }
        let mut frame = [0.3, 0.1];
        assert!(!chain.process(&mut frame));
        assert_eq!(frame, [0.3, 0.1]);
    }

    #[test]
    fn filters_fall_silent() {
        let mut sound = peak(30.0, 12.0);
        sound.effects.crossfeed = eq::Crossfeed::Strong;
        let mut chain = Chain::new(48_000, 2, 1.0, &sound);
        sine(&mut chain, 30.0, 0.1, 4800, 0);
        for _ in 0..48_000 * 5 {
            chain.process(&mut [0.0; 2]);
        }
        assert!(
            chain
                .filters
                .memory
                .iter()
                .flatten()
                .flatten()
                .all(|&m| m == 0.0)
        );
    }

    #[test]
    fn the_limiter_holds_peaks_at_full_scale_then_lets_go() {
        let mut limiter = Limiter::new(1000); // 100 frames
        // Full scale itself is fine.
        assert!(!limiter.process(&mut [1.0, -1.0]));
        let mut frame = [2.0, -0.5];
        assert!(limiter.process(&mut frame));
        assert_eq!(frame, [1.0, -0.25]); // both channels, so the stereo image stays
        for _ in 0..100 {
            let mut frame = [1.7, 0.1];
            limiter.process(&mut frame);
            assert!(frame[0] <= 1.0);
        }
        let quiet = (0..3000).map(|_| limiter.process(&mut [0.1, 0.1]));
        assert_eq!(quiet.last(), Some(false));
        let mut frame = [0.7, 0.1];
        limiter.process(&mut frame);
        assert_eq!(frame, [0.7, 0.1]);
    }

    #[test]
    fn exact_samples_are_never_dithered() {
        let mut q = Quantizer::new(24, 1000, true);
        for value in [-(1 << 23), -12_345, -1, 0, 1, 77, (1 << 23) - 1] {
            assert_eq!(q.frame([q.sample(value); 2]), [value; 2]);
        }
    }

    #[test]
    fn dithering_goes_on_for_a_while_then_stops() {
        let mut q = Quantizer::new(16, 1000, true); // 500 frames
        q.frame([q.sample(1) / 3.0]);
        let noisy = (0..499).filter(|_| q.frame([0.0]) != [0]).count();
        assert!(noisy > 50, "{noisy}");
        assert!((0..500).all(|_| q.frame([0.0]) == [0]));
        // Never without `dither`.
        let mut q = Quantizer::new(16, 1000, false);
        let third = q.sample(1) / 3.0;
        assert!((0..500).all(|_| q.frame([third]) == [0]));
    }

    /// Sines far below the last bit would round to silence; dithered, they're still there,
    /// and the error neither shifts the level nor depends on it.
    #[test]
    fn dither_keeps_what_rounding_would_lose() {
        const N: usize = 200_000;
        let mut q = Quantizer::new(16, 48_000, true);
        for level in [0.1, 0.25, 0.45] {
            let (mut sum, mut square) = (0.0, 0.0);
            for _ in 0..N {
                let error = f64::from(q.frame([level * q.sample(1)])[0]) - level;
                sum += error;
                square += error * error;
            }
            let (mean, power) = (sum / N as f64, square / N as f64);
            assert!(mean.abs() < 0.01, "level {level}: mean {mean}");
            // Triangular dither and rounding: 1/6 + 1/12 of a step squared.
            assert!((power - 0.25).abs() < 0.01, "level {level}: {power}");
        }
    }

    #[test]
    fn overshoot_is_clamped() {
        let mut q = Quantizer::new(16, 1000, true);
        assert_eq!(q.frame([1.5, -1.5]), [32_767, -32_768]);
        assert_eq!(q.frame([1.0, -1.0])[0], 32_767);
    }
}
