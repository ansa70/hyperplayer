//! The sound settings: the equalizer (twelve parametric bands and a pre-amp, with presets
//! and Equalizer APO / AutoEq files) and the effects, kept per output device in
//! `equalizer.json`. `dsp` turns them into filters.

use std::{collections::BTreeMap, f64::consts::TAU, fs, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{msg, tr};

pub const BANDS: usize = 12;
pub const MIN_FREQ: f64 = 20.0;
pub const MAX_FREQ: f64 = 20_000.0;
/// Of a band or the pre-amp, in dB, up or down.
pub const MAX_GAIN: f64 = 20.0;
pub const MIN_Q: f64 = 0.1;
pub const MAX_Q: f64 = 10.0;

/// The bands' frequencies to start with, about 5/6 of an octave apart.
const FREQS: [f64; BANDS] = [
    25.0, 45.0, 80.0, 140.0, 250.0, 450.0, 800.0, 1400.0, 2500.0, 4500.0, 8000.0, 14_000.0,
];
/// As wide as they're apart.
const PEAK_Q: f64 = 1.7;
/// No bump at the edge of a shelf or cut.
const SHELF_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Peak,
    LowShelf,
    HighShelf,
    /// Cuts what's below its frequency (a high-pass filter).
    LowCut,
    /// Cuts what's above it (a low-pass filter).
    HighCut,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Peak,
        Kind::LowShelf,
        Kind::HighShelf,
        Kind::LowCut,
        Kind::HighCut,
    ];

    /// Cuts have no gain.
    pub fn has_gain(self) -> bool {
        !matches!(self, Kind::LowCut | Kind::HighCut)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub on: bool,
    pub kind: Kind,
    pub freq: f64,
    /// In dB.
    pub gain: f64,
    pub q: f64,
}

impl Band {
    /// Whether it changes the sound at all.
    pub fn active(&self) -> bool {
        self.on && (!self.kind.has_gain() || self.gain != 0.0)
    }

    /// Within the limits, whatever a file said.
    fn sanitized(self) -> Self {
        let within = |v: f64, min: f64, max: f64, or: f64| {
            if v.is_finite() { v.clamp(min, max) } else { or }
        };
        Self {
            freq: within(self.freq, MIN_FREQ, MAX_FREQ, 1000.0),
            gain: within(self.gain, -MAX_GAIN, MAX_GAIN, 0.0),
            q: within(self.q, MIN_Q, MAX_Q, SHELF_Q),
            ..self
        }
    }

    /// The filter at `rate`, if it does anything there: the well-known ones from Robert
    /// Bristow-Johnson's Audio EQ Cookbook, as Equalizer APO and AutoEq use.
    pub fn biquad(&self, rate: f64) -> Option<Biquad> {
        if !self.active() {
            return None;
        }
        let mut freq = self.freq;
        let highest = rate * 0.49;
        if freq > highest {
            match self.kind {
                // Beyond what there is to change.
                Kind::Peak | Kind::HighShelf | Kind::HighCut => return None,
                Kind::LowShelf | Kind::LowCut => freq = highest,
            }
        }
        let a = 10f64.powf(self.gain / 40.0);
        let (sin, cos) = (TAU * freq / rate).sin_cos();
        let alpha = sin / (2.0 * self.q);
        let slope = 2.0 * a.sqrt() * alpha;
        let (b, a) = match self.kind {
            Kind::Peak => (
                [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
                [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
            ),
            Kind::LowShelf => (
                [
                    a * ((a + 1.0) - (a - 1.0) * cos + slope),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                    a * ((a + 1.0) - (a - 1.0) * cos - slope),
                ],
                [
                    (a + 1.0) + (a - 1.0) * cos + slope,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                    (a + 1.0) + (a - 1.0) * cos - slope,
                ],
            ),
            Kind::HighShelf => (
                [
                    a * ((a + 1.0) + (a - 1.0) * cos + slope),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                    a * ((a + 1.0) + (a - 1.0) * cos - slope),
                ],
                [
                    (a + 1.0) - (a - 1.0) * cos + slope,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos),
                    (a + 1.0) - (a - 1.0) * cos - slope,
                ],
            ),
            Kind::LowCut => (
                [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0],
                [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
            ),
            Kind::HighCut => (
                [(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0],
                [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
            ),
        };
        Some(Biquad {
            b: b.map(|v| v / a[0]),
            a: [a[1] / a[0], a[2] / a[0]],
        })
    }
}

/// A second-order filter, with a[0] = 1 left out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Biquad {
    pub b: [f64; 3],
    pub a: [f64; 2],
}

impl Biquad {
    /// Its gain at `freq`, in dB.
    fn response(&self, freq: f64, rate: f64) -> f64 {
        let w = TAU * freq / rate;
        // |c0 + c1·e^-jw + c2·e^-2jw|²
        let power = |c: [f64; 3]| {
            let re = c[0] + c[1] * w.cos() + c[2] * (2.0 * w).cos();
            let im = c[1] * w.sin() + c[2] * (2.0 * w).sin();
            re * re + im * im
        };
        let (b, a) = (power(self.b), power([1.0, self.a[0], self.a[1]]));
        10.0 * (b.max(1e-30) / a.max(1e-30)).log10()
    }
}

/// What's shaped: the bands and the pre-amp.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Curve {
    /// In dB; `None` is automatic: just low enough that the bands can't boost any
    /// frequency past full scale. That turns all the others down by as much, so it's
    /// not the default: boosting a band would sound like muting the rest.
    pub preamp: Option<f64>,
    pub bands: [Band; BANDS],
}

impl Default for Curve {
    /// Flat, with the bands ready to use: shelves at both ends, peaks in between.
    fn default() -> Self {
        let mut bands = FREQS.map(|freq| Band {
            on: true,
            kind: Kind::Peak,
            freq,
            gain: 0.0,
            q: PEAK_Q,
        });
        for (i, kind) in [(0, Kind::LowShelf), (BANDS - 1, Kind::HighShelf)] {
            bands[i].kind = kind;
            bands[i].q = SHELF_Q;
        }
        Self {
            preamp: Some(0.0),
            bands,
        }
    }
}

impl Curve {
    fn with_gains(gains: [f64; BANDS]) -> Self {
        let mut curve = Self::default();
        for (band, gain) in curve.bands.iter_mut().zip(gains) {
            band.gain = gain;
        }
        curve
    }

    fn sanitized(self) -> Self {
        let preamp = self.preamp.filter(|p| p.is_finite());
        Self {
            preamp: preamp.map(|p| p.clamp(-MAX_GAIN, MAX_GAIN)),
            bands: self.bands.map(Band::sanitized),
        }
    }

    /// The bands' gain together at each of `freqs`, in dB, without the pre-amp.
    pub fn response(&self, rate: f64, freqs: impl Iterator<Item = f64>) -> Vec<f64> {
        let filters: Vec<Biquad> = self.bands.iter().filter_map(|b| b.biquad(rate)).collect();
        freqs
            .map(|f| filters.iter().map(|b| b.response(f, rate)).sum())
            .collect()
    }

    /// The pre-amp at `rate`, in dB.
    pub fn preamp_at(&self, rate: f64) -> f64 {
        self.preamp.unwrap_or_else(|| {
            // Close enough together not to miss the narrowest peak; that's at its centre,
            // which is checked too. Filters reach beyond what's audible, up to rate / 2.
            let (low, high) = (10.0, rate * 0.499);
            let steps = 600;
            let grid = (0..=steps).map(|i| low * f64::powf(high / low, i as f64 / steps as f64));
            let centres = self.bands.iter().map(|b| b.freq.min(high));
            let highest = self
                .response(rate, grid.chain(centres))
                .into_iter()
                .fold(0.0, f64::max);
            // Never 0.0 - 0.0 = -0.0 dB.
            if highest > 0.0 { -highest } else { 0.0 }
        })
    }

    /// Reads an Equalizer APO configuration, as AutoEq and Room EQ Wizard write them.
    /// Anything that would be left out (more filters than there are bands, channels,
    /// other kinds of filter…) is an error: what's left would be another correction.
    pub fn parse(text: &str) -> Result<Self> {
        let mut curve = Self::default();
        for band in &mut curve.bands {
            band.on = false;
        }
        let mut used = 0;
        let mut found = false;
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let unsupported = || tr!("Line {} isn't supported: {}", i + 1, line);
            // Room EQ Wizard's files begin with some text about the measurement.
            let Some((key, value)) = line.split_once(':') else {
                anyhow::ensure!(!found, unsupported());
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            if key == "preamp" {
                let (gain, rest) = number(value).with_context(unsupported)?;
                let valid = rest.trim().eq_ignore_ascii_case("db") && gain.abs() <= MAX_GAIN;
                anyhow::ensure!(valid, unsupported());
                // They add up, as in Equalizer APO.
                let total = curve.preamp.unwrap_or(0.0) + gain;
                anyhow::ensure!(total.abs() <= MAX_GAIN, unsupported());
                curve.preamp = Some(total);
                found = true;
            } else if key == "filter" || key.starts_with("filter ") {
                found = true;
                if let Some(band) = parse_filter(value).with_context(unsupported)? {
                    anyhow::ensure!(used < BANDS, tr!("It has more than {} filters.", BANDS));
                    curve.bands[used] = band;
                    used += 1;
                }
            } else {
                let known = [
                    "channel",
                    "device",
                    "stage",
                    "include",
                    "copy",
                    "delay",
                    "convolution",
                    "graphiceq",
                    "loudnesscorrection",
                    "if",
                    "elseif",
                    "else",
                    "endif",
                    "eval",
                    "vstplugin",
                ];
                anyhow::ensure!(!found && !known.contains(&key.as_str()), unsupported());
            }
        }
        anyhow::ensure!(used > 0, tr!("It has no filters."));
        Ok(curve)
    }
}

/// The number `text` starts with, and what follows it.
fn number(text: &str) -> Option<(f64, &str)> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !matches!(c, '0'..='9' | '.' | ',' | '-' | '+'))
        .unwrap_or(text.len());
    let value: f64 = text[..end].replace(',', ".").parse().ok()?;
    Some((value, &text[end..]))
}

/// What follows `Filter 1:`, e.g. `ON PK Fc 105 Hz Gain -2.5 dB Q 0.70`. `None`: it's off.
fn parse_filter(text: &str) -> Option<Option<Band>> {
    let lower = text.trim().to_ascii_lowercase();
    let (state, rest) = lower
        .split_once(char::is_whitespace)
        .unwrap_or((&lower, ""));
    match state {
        "on" => {}
        "off" => return Some(None),
        _ => return None,
    }
    let (kind, mut rest) = rest.trim_start().split_once(char::is_whitespace)?;
    // Only those whose width is given as Q, or fixed and known.
    let (kind, fixed_q) = match kind {
        "pk" | "peq" | "modal" => (Kind::Peak, None),
        "lsc" => (Kind::LowShelf, None),
        "hsc" => (Kind::HighShelf, None),
        "lpq" => (Kind::HighCut, None),
        "hpq" => (Kind::LowCut, None),
        "lp" => (Kind::HighCut, Some(SHELF_Q)),
        "hp" => (Kind::LowCut, Some(SHELF_Q)),
        _ => return None,
    };
    let (mut freq, mut gain, mut q) = (None, None, None);
    while !rest.trim().is_empty() {
        let (key, value) = rest.trim_start().split_once(char::is_whitespace)?;
        let (value, after) = number(value)?;
        let (slot, unit) = match key {
            "fc" => (&mut freq, "hz"),
            "gain" => (&mut gain, "db"),
            "q" => (&mut q, ""),
            _ => return None,
        };
        if slot.replace(value).is_some() {
            return None;
        }
        rest = after.trim_start().strip_prefix(unit)?;
    }
    let band = Band {
        on: true,
        kind,
        freq: freq?,
        gain: if kind.has_gain() { gain? } else { 0.0 },
        q: match fixed_q {
            Some(fixed) if q.is_none() => fixed,
            Some(_) => return None,
            None => q?,
        },
    };
    // Out of range: what it asks for can't be done.
    (band == band.sanitized()).then_some(Some(band))
}

/// The presets that come with the player: name (see `i18n::translate`) and curve.
pub fn presets() -> Vec<(&'static str, Curve)> {
    let curve = Curve::with_gains;
    vec![
        (msg!("Flat"), Curve::default()),
        (
            msg!("Bass boost"),
            curve([3.0, 2.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        ),
        (
            msg!("Bass cut"),
            curve([
                -3.0, -2.0, -2.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            ]),
        ),
        (
            msg!("Treble boost"),
            curve([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 2.0, 2.0]),
        ),
        (
            msg!("Treble cut"),
            curve([
                0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -2.0, -2.0, -2.0,
            ]),
        ),
        (
            msg!("Quiet listening"),
            curve([4.0, 3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 2.0]),
        ),
        (
            msg!("Clearer voices"),
            curve([
                -3.0, -2.0, -1.0, -1.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0, 0.0,
            ]),
        ),
    ]
}

/// How much of each channel the other ear hears, too, as it would with speakers: for
/// headphones. The strengths are the three usual settings of the Bauer
/// stereophonic-to-binaural method (bs2b).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Crossfeed {
    #[default]
    Off,
    /// Jan Meier's.
    Light,
    /// Chu Moy's.
    Medium,
    /// As from speakers 30° to either side, 3 m away.
    Strong,
}

impl Crossfeed {
    pub const ALL: [(&str, Crossfeed); 4] = [
        ("off", Crossfeed::Off),
        ("light", Crossfeed::Light),
        ("medium", Crossfeed::Medium),
        ("strong", Crossfeed::Strong),
    ];

    /// Below which frequency (in Hz) it works, and how much quieter (in dB) the other
    /// ear hears the bass.
    pub fn parameters(self) -> Option<(f64, f64)> {
        match self {
            Crossfeed::Off => None,
            Crossfeed::Light => Some((650.0, 9.5)),
            Crossfeed::Medium => Some((700.0, 6.0)),
            Crossfeed::Strong => Some((700.0, 4.5)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub crossfeed: Crossfeed,
    /// From -1 (only the left) to 1 (only the right).
    pub balance: f64,
}

impl Effects {
    fn sanitized(self) -> Self {
        let balance = if self.balance.is_finite() {
            self.balance.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        Self { balance, ..self }
    }

    /// Each side's level: only ever turned down, so it can't clip.
    pub fn levels(&self) -> [f64; 2] {
        [(1.0 - self.balance).min(1.0), (1.0 + self.balance).min(1.0)]
    }
}

/// One output device's sound: its equalizer and effects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sound {
    /// The equalizer; the effects have their own settings for off.
    #[serde(rename = "on")]
    pub eq_on: bool,
    #[serde(flatten)]
    pub curve: Curve,
    /// Files from before there were any have none.
    #[serde(default)]
    pub effects: Effects,
}

/// All the sound settings on this computer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    /// By device id (see `exclusive::default_output`).
    pub devices: BTreeMap<String, Sound>,
    /// The user's own presets, by name.
    pub presets: BTreeMap<String, Curve>,
}

const FILE: &str = "equalizer.json";

impl Store {
    pub fn load() -> Self {
        crate::dirs::config_dir().map_or_else(Self::default, |dir| Self::load_from(&dir.join(FILE)))
    }

    fn load_from(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(mut store) => {
                for sound in store.devices.values_mut() {
                    sound.curve = sound.curve.sanitized();
                    sound.effects = sound.effects.sanitized();
                }
                for curve in store.presets.values_mut() {
                    *curve = curve.sanitized();
                }
                store
            }
            Err(e) => {
                // Kept aside, as saving would replace it.
                eprintln!("reading {}: {e}", path.display());
                let _ = fs::rename(path, path.with_extension("json.bad"));
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        if let Some(dir) = crate::dirs::config_dir() {
            let _ = fs::create_dir_all(&dir);
            self.save_to(&dir.join(FILE));
        }
    }

    fn save_to(&self, path: &Path) {
        let written = serde_json::to_string_pretty(self)
            .map_err(anyhow::Error::from)
            .and_then(|json| Ok(fs::write(path, json)?));
        if let Err(e) = written {
            eprintln!("saving {}: {e}", path.display());
        }
    }

    /// The sound for `device`: untouched until it's changed.
    pub fn device(&self, device: &str) -> Sound {
        self.devices.get(device).copied().unwrap_or_default()
    }

    /// Whether any device's sound is changed.
    pub fn any_on(&self) -> bool {
        let changed = |s: &Sound| s.eq_on || s.effects != Effects::default();
        self.devices.values().any(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    fn band(kind: Kind, freq: f64, gain: f64, q: f64) -> Band {
        Band {
            on: true,
            kind,
            freq,
            gain,
            q,
        }
    }

    fn at(band: Band, freq: f64) -> f64 {
        band.biquad(RATE).unwrap().response(freq, RATE)
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 0.05, "{a} isn't near {b}");
    }

    #[test]
    fn each_kind_has_the_right_response() {
        let peak = band(Kind::Peak, 1000.0, 6.0, 1.4);
        near(at(peak, 1000.0), 6.0);
        near(at(peak, 20.0), 0.0);
        near(at(peak, 20_000.0), 0.0);
        let low = band(Kind::LowShelf, 200.0, -8.0, SHELF_Q);
        near(at(low, 10.0), -8.0);
        near(at(low, 200.0), -4.0); // half its gain at its frequency
        near(at(low, 10_000.0), 0.0);
        let high = band(Kind::HighShelf, 5000.0, 4.0, SHELF_Q);
        near(at(high, 50.0), 0.0);
        near(at(high, 5000.0), 2.0);
        near(at(high, 23_000.0), 4.0);
        let cut = band(Kind::LowCut, 100.0, 0.0, SHELF_Q);
        near(at(cut, 100.0), -3.01);
        near(at(cut, 10_000.0), 0.0);
        assert!(at(cut, 25.0) < -23.0); // 12 dB per octave
        let cut = band(Kind::HighCut, 1000.0, 0.0, SHELF_Q);
        near(at(cut, 1000.0), -3.01);
        assert!(at(cut, 4000.0) < -23.0);
    }

    #[test]
    fn bands_that_do_nothing_have_no_filter() {
        assert!(
            Curve::default()
                .bands
                .iter()
                .all(|b| b.biquad(RATE).is_none())
        );
        let off = Band {
            on: false,
            ..band(Kind::LowCut, 100.0, 0.0, 1.0)
        };
        assert!(off.biquad(RATE).is_none());
        // Above what a low rate can hold.
        assert!(
            band(Kind::Peak, 15_000.0, 5.0, 1.0)
                .biquad(22_050.0)
                .is_none()
        );
    }

    #[test]
    fn the_automatic_preamp_makes_room_for_the_highest_boost() {
        let mut curve = Curve {
            preamp: None,
            ..Curve::default()
        };
        assert_eq!(curve.preamp_at(RATE), 0.0);
        curve.bands[5] = band(Kind::Peak, 1234.5, 6.0, MAX_Q);
        near(curve.preamp_at(RATE), -6.0);
        // Overlapping boosts add up.
        curve.bands[6] = band(Kind::Peak, 1234.5, 4.0, MAX_Q);
        near(curve.preamp_at(RATE), -10.0);
        // Cuts need no room.
        curve.bands[5].gain = -6.0;
        curve.bands[6].gain = -1.0;
        assert_eq!(curve.preamp_at(RATE), 0.0);
        curve.preamp = Some(-2.0);
        assert_eq!(curve.preamp_at(RATE), -2.0);
        // At any rate, and for every preset, nothing goes above full scale.
        for (name, mut curve) in presets() {
            assert_eq!(curve.preamp, Some(0.0), "{name}");
            curve.preamp = None;
            for rate in [44_100.0, 48_000.0, 192_000.0] {
                let freqs = (10..20_000).map(f64::from);
                let peak = curve.response(rate, freqs).into_iter().fold(0.0, f64::max);
                assert!(peak + curve.preamp_at(rate) < 0.01, "{name} at {rate}");
            }
        }
    }

    const AUTOEQ: &str = "Preamp: -6.4 dB\r\n\
        Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n\
        Filter 2: ON PK Fc 2345.6 Hz Gain -3.2 dB Q 1.41\r\n\
        Filter 3: OFF PK Fc 100 Hz Gain 1 dB Q 1\r\n\
        Filter 4: ON HSC Fc 10000 Hz Gain -2,5 dB Q 0.70\r\n";

    #[test]
    fn reads_autoeq_files() {
        let curve = Curve::parse(AUTOEQ).unwrap();
        assert_eq!(curve.preamp, Some(-6.4));
        assert_eq!(curve.bands[0], band(Kind::LowShelf, 105.0, 5.5, 0.7));
        assert_eq!(curve.bands[1], band(Kind::Peak, 2345.6, -3.2, 1.41));
        assert_eq!(curve.bands[2], band(Kind::HighShelf, 10_000.0, -2.5, 0.7));
        assert!(curve.bands[3..].iter().all(|b| !b.on));
    }

    #[test]
    fn reads_room_eq_wizard_files() {
        let curve = Curve::parse(
            "\u{feff}Filter Settings file\n\nRoom EQ V5.31\nDated: 30-Nov-2026 10:00:00\n\
             Notes:my room\nEqualiser: Generic\n\
             Filter  1: ON  PK       Fc    63.0 Hz  Gain  -7.5 dB  Q  4.00\n\
             Filter  2: ON  HP       Fc    25.0 Hz\n\
             Filter  3: OFF None\n",
        )
        .unwrap();
        assert_eq!(curve.preamp, Some(0.0));
        assert_eq!(curve.bands[0], band(Kind::Peak, 63.0, -7.5, 4.0));
        assert_eq!(curve.bands[1], band(Kind::LowCut, 25.0, 0.0, SHELF_Q));
    }

    #[test]
    fn refuses_what_it_would_have_to_leave_out() {
        let filter = "Filter: ON PK Fc 100 Hz Gain 1 dB Q 1\n";
        assert!(Curve::parse(&filter.repeat(12)).is_ok());
        assert!(Curve::parse(&filter.repeat(13)).is_err());
        for line in [
            "Channel: L",
            "GraphicEQ: 20 1; 30 2",
            "Include: other.txt",
            "Something: else",
            "nonsense",
            "Preamp: -50 dB",
            "Preamp: loud",
            "Filter 2: ON NO Fc 100 Hz",
            "Filter 2: ON LS Fc 100 Hz Gain 3 dB",
            "Filter 2: ON LSC 12 dB Fc 100 Hz Gain 3 dB",
            "Filter 2: ON PK Fc 100 Hz Gain 3 dB BW Oct 1",
            "Filter 2: ON PK Fc 100 Hz Gain 30 dB Q 1",
            "Filter 2: ON PK Fc 100 Hz Gain 3 dB",
            "Filter 2: ON PK Fc 100 Hz Gain 3 dB Q 1 Q 2",
        ] {
            assert!(
                Curve::parse(&format!("{filter}{line}\n")).is_err(),
                "{line}"
            );
        }
        // Nor a channel's filters as if they were for all.
        assert!(Curve::parse(&format!("Channel: L\n{filter}")).is_err());
        assert!(Curve::parse("").is_err());
        assert!(Curve::parse("Preamp: -3 dB").is_err());
    }

    #[test]
    fn the_store_survives_a_round_trip_and_bad_files() {
        let dir = std::env::temp_dir().join(format!("hyperplayer-eq-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        assert_eq!(Store::load_from(&path), Store::default());

        let mut store = Store::default();
        let curve = Curve::parse(AUTOEQ).unwrap();
        store.devices.insert(
            "dac".into(),
            Sound {
                eq_on: true,
                curve,
                effects: Effects {
                    crossfeed: Crossfeed::Medium,
                    balance: -0.25,
                },
            },
        );
        store.presets.insert("Mine".into(), curve);
        store.save_to(&path);
        assert_eq!(Store::load_from(&path), store);
        assert!(store.any_on() && store.device("dac").eq_on && !store.device("other").eq_on);

        // Values out of range are brought back in.
        let text = fs::read_to_string(&path).unwrap().replace("2345.6", "9e9");
        fs::write(&path, text).unwrap();
        let loaded = Store::load_from(&path);
        assert_eq!(loaded.presets["Mine"].bands[1].freq, MAX_FREQ);

        fs::write(&path, "{ broken").unwrap();
        assert_eq!(Store::load_from(&path), Store::default());
        assert!(dir.join("equalizer.json.bad").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// As the first builds with an equalizer wrote it, without effects.
    #[test]
    fn reads_files_from_before_the_effects() {
        let band = r#"{"on":true,"kind":"peak","freq":100.0,"gain":2.5,"q":1.7}"#;
        let bands = [band; BANDS].join(",");
        let text = format!(
            r#"{{"devices":{{"dac":{{"on":true,"preamp":null,"bands":[{bands}]}}}},
            "presets":{{"Mine":{{"preamp":-3.0,"bands":[{bands}]}}}}}}"#
        );
        let store: Store = serde_json::from_str(&text).unwrap();
        let sound = store.device("dac");
        assert!(sound.eq_on && sound.curve.bands[11].gain == 2.5);
        assert_eq!(sound.effects, Effects::default());
        assert_eq!(store.presets["Mine"].preamp, Some(-3.0));
    }

    #[test]
    fn effects_alone_count_as_changes() {
        let mut store = Store::default();
        let mut sound = Sound::default();
        store.devices.insert("dac".into(), sound);
        assert!(!store.any_on());
        sound.effects.balance = 0.1;
        store.devices.insert("dac".into(), sound);
        assert!(store.any_on());
    }

    #[test]
    fn balance_only_turns_down() {
        let levels = |balance| {
            let effects = Effects {
                balance,
                ..Effects::default()
            };
            effects.sanitized().levels()
        };
        assert_eq!(levels(0.0), [1.0, 1.0]);
        assert_eq!(levels(0.25), [0.75, 1.0]);
        assert_eq!(levels(-1.0), [1.0, 0.0]);
        assert_eq!(levels(9.0), [0.0, 1.0]);
        assert_eq!(levels(f64::NAN), [1.0, 1.0]);
    }
}
