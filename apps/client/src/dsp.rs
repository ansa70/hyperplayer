//! Processing on the way to the exclusive output, in `f64` so it adds no rounding noise
//! of its own: the volume, and the conversion to the device's integers.

use std::time::Duration;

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
