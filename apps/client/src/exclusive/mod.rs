//! Exclusive output: one device, opened for the player alone and at the track's own
//! sample rate, so the system's mixer, resampler and volume never touch the samples.
//! The player itself may (volume, ReplayGain, crossfades) or not (bit-perfect).
//!
//! Each system has its own way: ALSA's `hw:` devices on Linux (PipeWire or PulseAudio is
//! asked to let go of the card first), WASAPI's exclusive mode on Windows, and Core Audio's
//! hog mode with an integer format on macOS.
//!
//! Samples are decoded to `f32`, which holds integers of up to 24 bits exactly; those not
//! processed become the same integers again. 32-bit files don't fit, so they're never
//! called bit-perfect.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{dsp::Quantizer, tr};

#[cfg(target_os = "linux")]
#[path = "alsa.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "coreaudio.rs"]
mod backend;
#[cfg(windows)]
#[path = "wasapi.rs"]
mod backend;
#[cfg(target_os = "linux")]
mod reserve;

/// The most bits a sample can have and still get through the player's `f32` unchanged.
pub const MAX_BITS: u16 = 24;

/// Streams are stereo (a mono track plays on both channels); any further channels the
/// device has stay silent.
pub const CHANNELS: usize = 2;

/// How long opening a device may take (some DACs take a while to change rate).
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// An output device that can be opened exclusively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Stays the same between runs, for the settings.
    pub id: String,
    pub name: String,
}

/// Why a device can't be opened exclusively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    NotFound,
    Busy,
    /// Exclusive use is turned off for it, or not allowed to this user.
    NotAllowed,
    /// It doesn't play at this rate (in Hz).
    Rate(u32),
    /// A track with this many channels.
    Channels(u16),
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotFound => f.write_str(tr!("the device isn't connected")),
            Error::Busy => f.write_str(tr!("another app is using the device")),
            Error::NotAllowed => f.write_str(tr!("the system doesn't allow exclusive use of it")),
            Error::Rate(rate) => f.write_str(&tr!(
                "the device doesn't play at {} kHz",
                f64::from(*rate) / 1000.0
            )),
            Error::Channels(n) => f.write_str(&tr!("the track has {} channels", n)),
            Error::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for Error {}

/// What to play through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Its id (see `Device`).
    pub device: String,
    /// Never change the samples: no volume, ReplayGain, crossfades or dither.
    pub bit_perfect: bool,
}

/// Fills a buffer with the next stereo frames. Called from the output's own thread.
pub type Render = Box<dyn FnMut(&mut [f64]) + Send>;

/// The devices connected now. May take a moment: not for the UI thread.
pub fn devices() -> Vec<Device> {
    backend::devices()
}

/// What the system (so the normal output) plays through now, if that's known. When it's
/// one of `devices`, it has the same id. May take a moment: not for the UI thread.
pub fn default_output() -> Option<Device> {
    backend::default_output()
}

/// The same, if it's among `devices`.
pub fn default_device(devices: &[Device]) -> Option<Device> {
    let id = default_output()?.id;
    devices.iter().find(|d| d.id == id).cloned()
}

/// How to open a device.
#[derive(Clone)]
struct Config {
    device: String,
    /// In Hz; this one or none.
    rate: u32,
    /// Dither samples that don't fit the device's bits.
    dither: bool,
}

impl Config {
    /// For a device that takes `bits` bits. No more than `MAX_BITS` are used, whatever it
    /// says: drivers often say 32 for a 24-bit converter, which would cut the dither off.
    fn quantizer(&self, bits: u16) -> Quantizer {
        Quantizer::new(bits.min(MAX_BITS), self.rate, self.dither)
    }
}

/// What a device was opened with.
#[derive(Clone, Copy, Debug)]
struct Opened {
    /// Bits of each sample that reach the device, no more than `MAX_BITS`.
    bits: u16,
    /// Audio the device holds ahead of what's heard.
    latency: Duration,
}

/// An open device. Dropping it stops the output at once and gives the device back.
pub struct Stream {
    opened: Opened,
    stop: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stream {
    /// Bits of each sample that reach the device, no more than `MAX_BITS`.
    pub fn bits(&self) -> u16 {
        self.opened.bits
    }

    pub fn latency(&self) -> Duration {
        self.opened.latency
    }

    /// The device stopped by itself (it was unplugged, say).
    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Opens `target` at exactly `rate`, and plays what `render` gives.
pub fn open(target: &Target, rate: u32, render: Render) -> Result<Stream, Error> {
    let config = Config {
        device: target.device.clone(),
        rate,
        dither: !target.bit_perfect,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let lost = Arc::new(AtomicBool::new(false));
    let (ready, opened) = sync_channel(1);
    // The device lives on this thread from opening to closing (COM and Core Audio
    // objects can't move between threads).
    let thread = thread::Builder::new()
        .name("exclusive-output".into())
        .spawn({
            let (stop, lost) = (stop.clone(), lost.clone());
            move || {
                let ready = Ready(ready);
                if let Err(e) = backend::run(&config, render, &ready, &stop) {
                    // Nobody waits for this any more once it has opened.
                    if ready.0.try_send(Err(e.clone())).is_err() {
                        eprintln!("exclusive output: {e}");
                    }
                    lost.store(true, Ordering::Relaxed);
                }
            }
        })
        .map_err(|e| Error::Other(e.to_string()))?;
    match opened.recv_timeout(OPEN_TIMEOUT) {
        Ok(Ok(opened)) => Ok(Stream {
            opened,
            stop,
            lost,
            thread: Some(thread),
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            // Not joined: it's stuck in the driver. It closes the device if it ever gets out.
            stop.store(true, Ordering::Relaxed);
            Err(Error::Other(tr!("the device doesn't respond").into()))
        }
    }
}

/// How a backend tells `open` that its device plays.
struct Ready(SyncSender<Result<Opened, Error>>);

impl Ready {
    fn opened(&self, opened: Opened) {
        let _ = self.0.try_send(Ok(opened));
    }
}

/// How a device takes its samples, all little-endian integers.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    S16,
    /// 24 bits in three bytes.
    S24Packed,
    /// 24 bits in the low bytes of four (ALSA's S24_LE).
    #[cfg_attr(windows, allow(dead_code))]
    S24Low,
    /// 32 bits; a device with fewer takes the highest.
    S32,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl Layout {
    fn bits(self) -> u16 {
        match self {
            Layout::S16 => 16,
            Layout::S24Packed | Layout::S24Low => 24,
            Layout::S32 => 32,
        }
    }

    fn bytes(self) -> usize {
        match self {
            Layout::S16 => 2,
            Layout::S24Packed => 3,
            Layout::S24Low | Layout::S32 => 4,
        }
    }

    /// Writes stereo `samples` as frames of `channels` channels, replacing what's in `out`.
    /// `quantizer` mustn't have more bits than this; they go into the highest ones.
    fn pack(self, samples: &[f64], channels: usize, quantizer: &mut Quantizer, out: &mut Vec<u8>) {
        out.clear();
        let bytes = self.bytes();
        let shift = self.bits() - quantizer.bits();
        for &frame in samples.as_chunks::<CHANNELS>().0 {
            for value in quantizer.frame(frame) {
                out.extend_from_slice(&(value << shift).to_le_bytes()[..bytes]);
            }
            out.resize(out.len() + (channels - CHANNELS) * bytes, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use rodio::Decoder;

    use super::*;

    /// A stereo PCM WAV file.
    fn wav(bits: u16, data: &[u8]) -> Vec<u8> {
        let frame = 2 * bits / 8;
        let rate = 44_100u32;
        let mut out = b"RIFF".to_vec();
        out.extend((36 + data.len() as u32).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * u32::from(frame)).to_le_bytes());
        out.extend(frame.to_le_bytes());
        out.extend(bits.to_le_bytes());
        out.extend(b"data");
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        out
    }

    /// Decodes `data` as the player does, and packs it again (dithering what needs it:
    /// nothing should).
    fn round_trip(bits: u16, data: &[u8], layout: Layout) -> Vec<u8> {
        let samples: Vec<f64> = Decoder::new(Cursor::new(wav(bits, data)))
            .expect("decoding")
            .map(f64::from)
            .collect();
        let mut quantizer = Quantizer::new(layout.bits().min(MAX_BITS), 44_100, true);
        let mut out = Vec::new();
        layout.pack(&samples, 2, &mut quantizer, &mut out);
        out
    }

    #[test]
    fn every_16_bit_sample_survives() {
        let data: Vec<u8> = (i16::MIN..=i16::MAX).flat_map(i16::to_le_bytes).collect();
        assert!(round_trip(16, &data, Layout::S16) == data);
        // In wider formats, the same value in the highest bits.
        let wide: Vec<u8> = (i16::MIN..=i16::MAX)
            .flat_map(|s| (i32::from(s) << 16).to_le_bytes())
            .collect();
        assert!(round_trip(16, &data, Layout::S32) == wide);
    }

    #[test]
    fn every_24_bit_sample_survives() {
        const MIN: i32 = -(1 << 23);
        // In parts, as all of them would be a 50 MB file.
        for start in (MIN..-MIN).step_by(1 << 20) {
            let values = start..start + (1 << 20);
            let data: Vec<u8> = values
                .clone()
                .flat_map(|s| s.to_le_bytes().into_iter().take(3))
                .collect();
            assert!(round_trip(24, &data, Layout::S24Packed) == data);
            let wide: Vec<u8> = values.flat_map(|s| (s << 8).to_le_bytes()).collect();
            assert!(round_trip(24, &data, Layout::S32) == wide);
        }
    }

    #[test]
    fn further_channels_stay_silent() {
        let mut out = vec![9; 3];
        let mut quantizer = Quantizer::new(16, 44_100, true);
        Layout::S16.pack(&[0.5, -0.5], 4, &mut quantizer, &mut out);
        assert_eq!(out, [0, 0x40, 0, 0xc0, 0, 0, 0, 0]);
        let mut quantizer = Quantizer::new(24, 44_100, true);
        Layout::S24Low.pack(&[-1.0, 0.0], 2, &mut quantizer, &mut out);
        assert_eq!(out, [0, 0, 0x80, 0xff, 0, 0, 0, 0]);
    }
}
