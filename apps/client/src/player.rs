//! Audio output: one rodio player per stream, feeding a mixer at the stream's own rate.
//!
//! The device is opened at the playing stream's sample rate, so a 192 kHz track
//! reaches the DAC at 192 kHz rather than resampled to the system's default rate.
//! It's open only while something plays: paused, stopped or idle, it's closed, which
//! also lets the sound server switch the DAC's rate for other apps.
//!
//! With bit-perfect output on, none of rodio's output is used: a `Lane` hands the
//! samples straight to a device opened exclusively. When that device can't be opened,
//! the normal output plays instead, and `fallback` says why.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rodio::{
    ChannelCount, DeviceSinkBuilder, MixerDeviceSink, Player, Sample, SampleRate, Source,
    cpal::BufferSize,
    mixer::{self, Mixer, MixerSource},
};

use crate::{
    exclusive::{self, CHANNELS, Stream},
    pipeline::BufferedSource,
};

/// The players' mixer, at one sample rate. It outlives the device: closing the
/// device (on pause) and opening it again picks up where the players were.
struct Mixing {
    rate: SampleRate,
    channels: ChannelCount,
    mixer: Mixer,
    output: Arc<Mutex<MixerSource>>,
}

impl Mixing {
    fn new(rate: SampleRate, channels: ChannelCount) -> Self {
        let (mixer, output) = mixer::mixer(channels, rate);
        Self {
            rate,
            channels,
            mixer,
            output: Arc::new(Mutex::new(output)),
        }
    }
}

/// Feeds a `Mixing` into the device's own mixer. Only the audio callback ever locks
/// the mixer output, so the lock is never contended.
struct Feed {
    output: Arc<Mutex<MixerSource>>,
    channels: ChannelCount,
    rate: SampleRate,
}

impl Iterator for Feed {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        // Silence while no player is connected: ending would detach the feed for good.
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        Some(output.next().unwrap_or(0.0))
    }
}

impl Source for Feed {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// What the exclusive output plays: one source after the other, untouched.
#[derive(Default)]
struct Lane {
    current: Option<BufferedSource>,
    /// Follows `current` on the sample after its last.
    next: Option<BufferedSource>,
    /// The source `next` replaced, kept so it isn't freed on the audio thread.
    done: Option<BufferedSource>,
    /// When `current` ended with nothing after it.
    ended: Option<Instant>,
    muted: bool,
}

impl Lane {
    /// Fills `out` with stereo frames.
    fn render(&mut self, out: &mut [f32]) {
        for frame in out.as_chunks_mut::<CHANNELS>().0 {
            *frame = self.frame().unwrap_or_default();
        }
        // After playing them, so the position moves on.
        if self.muted {
            out.fill(0.0);
        }
    }

    fn frame(&mut self) -> Option<[f32; CHANNELS]> {
        loop {
            let source = self.current.as_mut()?;
            if let Some(left) = source.next() {
                // It may have been sought back into after its end.
                self.ended = None;
                let mono = source.channels().get() == 1;
                let right = if mono { left } else { source.next()? };
                return Some([left, right]);
            }
            if self.next.is_none() {
                self.ended.get_or_insert_with(Instant::now);
                return None;
            }
            self.advance();
        }
    }

    /// Moves on to `next`, if there's one.
    fn advance(&mut self) {
        if let Some(next) = self.next.take() {
            self.done = self.current.replace(next);
            self.ended = None;
        }
    }
}

/// The exclusive output. Like `Mixing`, its lane outlives the device (while paused).
struct Exclusive {
    device: String,
    rate: SampleRate,
    lane: Arc<Mutex<Lane>>,
    /// The open device, while playing.
    stream: Option<Stream>,
}

impl Exclusive {
    fn open(device: &str, rate: SampleRate, muted: bool) -> Result<Self, exclusive::Error> {
        let mut exclusive = Self {
            device: device.into(),
            rate,
            lane: Arc::new(Mutex::new(Lane {
                muted,
                ..Lane::default()
            })),
            stream: None,
        };
        exclusive.reopen()?;
        Ok(exclusive)
    }

    fn reopen(&mut self) -> Result<(), exclusive::Error> {
        let lane = self.lane.clone();
        // The other side only ever swaps sources under this lock.
        let render = move |out: &mut [f32]| {
            lane.lock().unwrap_or_else(|e| e.into_inner()).render(out);
        };
        self.stream = Some(exclusive::open(
            &self.device,
            self.rate.get(),
            Box::new(render),
        )?);
        Ok(())
    }

    fn lane(&self) -> MutexGuard<'_, Lane> {
        self.lane.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `source` can play here without reopening the device.
    fn fits(&self, source: &BufferedSource) -> bool {
        self.rate == source.sample_rate() && usize::from(source.channels().get()) <= CHANNELS
    }

    /// Lets the end of a track that has just ended be heard before the device closes.
    fn drain(&self) {
        let ended = self.lane().ended;
        if let (Some(ended), Some(stream)) = (ended, &self.stream) {
            thread::sleep(stream.latency().saturating_sub(ended.elapsed()));
        }
    }

    /// Replaces what's playing and queued with `source`.
    fn set(&self, source: Option<BufferedSource>) {
        let mut lane = self.lane();
        let muted = lane.muted;
        let old = std::mem::replace(
            &mut *lane,
            Lane {
                current: source,
                muted,
                ..Lane::default()
            },
        );
        drop(lane);
        drop(old);
    }
}

#[derive(Default)]
struct State {
    /// The device to open exclusively (bit-perfect output), if that's wanted.
    wanted: Option<String>,
    /// Why the normal output plays although `wanted` is set.
    fallback: Option<exclusive::Error>,
    /// The exclusive output, while it's the one in use: then there are no players.
    exclusive: Option<Exclusive>,
    muted: bool,
    mixing: Option<Mixing>,
    /// The open device, while playing.
    device: Option<MixerDeviceSink>,
    current: Option<Player>,
    /// The following track, already in the mixer but held back until `current` ends
    /// (or until the crossfade into it starts).
    next: Option<Player>,
    /// The track before `current`, still fading out (a crossfade).
    fading: Option<Player>,
    /// A following track at another rate: it can't share the mixer, so it starts on
    /// a reopened device once `current` ends.
    pending: Option<BufferedSource>,
}

pub struct Audio {
    state: Mutex<State>,
    volume: Mutex<f32>,
}

impl Audio {
    /// Checks there's an output device; it's opened only once something plays.
    pub fn open() -> Result<Self> {
        DeviceSinkBuilder::from_default_device()?;
        Ok(Self {
            state: Mutex::default(),
            volume: Mutex::new(1.0),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn volume(&self) -> f32 {
        *self.volume.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Each stream gets a fresh player: a player's queue is resampled to the mixer
    /// rate with the rate of the first source it played, and our sources report no
    /// span boundaries for it to re-check at, so reusing one would play e.g. a 48 kHz
    /// transcode 4× too fast after a 192 kHz original.
    fn player_for(&self, mixer: &Mixer, source: BufferedSource, paused: bool) -> Player {
        let player = Player::connect_new(mixer);
        player.set_volume(self.volume());
        if paused {
            player.pause();
        }
        player.append(source);
        player
    }

    /// Replaces whatever is playing (and whatever was queued after it) with `source`,
    /// reopening the device if `source` has another rate.
    pub fn play(&self, source: BufferedSource) -> Result<()> {
        let mut s = self.state();
        if let Some(exclusive) = &s.exclusive {
            exclusive.drain();
        }
        Self::clear(&mut s);
        let Some(source) = Self::play_exclusive(&mut s, source) else {
            return Ok(());
        };
        let rate = source.sample_rate();
        if s.mixing.as_ref().is_none_or(|m| m.rate != rate) {
            s.device = None;
            s.mixing = None;
        }
        Self::ensure_device(&mut s, rate)?;
        let mixing = s.mixing.as_ref().expect("opened with the device");
        let player = self.player_for(&mixing.mixer, source, false);
        s.current = Some(player);
        Ok(())
    }

    /// Plays `source` on the exclusive output, if it's wanted and can be had;
    /// otherwise closes it, and gives `source` back.
    fn play_exclusive(s: &mut State, mut source: BufferedSource) -> Option<BufferedSource> {
        let Some(device) = s.wanted.clone() else {
            s.exclusive = None;
            s.fallback = None;
            return Some(source);
        };
        let reusable = s
            .exclusive
            .as_ref()
            .is_some_and(|e| e.device == device && e.stream.is_some() && e.fits(&source));
        if !reusable {
            // The device may be the same one, so it's closed first.
            s.exclusive = None;
            s.device = None;
            let channels = source.channels().get();
            let opened = if usize::from(channels) > CHANNELS {
                Err(exclusive::Error::Channels(channels))
            } else {
                Exclusive::open(&device, source.sample_rate(), s.muted)
            };
            match opened {
                Ok(exclusive) => s.exclusive = Some(exclusive),
                Err(e) => {
                    eprintln!("no bit-perfect output on {device}: {e}");
                    s.fallback = Some(e);
                    return Some(source);
                }
            }
        }
        s.fallback = None;
        source.set_raw(true);
        s.exclusive.as_ref()?.set(Some(source));
        None
    }

    /// Carries on with the normal output, as the exclusive one can't be reopened (`why`).
    fn fall_back(&self, s: &mut State, why: exclusive::Error) -> Result<()> {
        let Some(exclusive) = s.exclusive.take() else {
            return Ok(());
        };
        eprintln!("no bit-perfect output on {}: {why}", exclusive.device);
        s.fallback = Some(why);
        s.mixing = None;
        Self::ensure_device(s, exclusive.rate)?;
        let mixing = s.mixing.as_ref().expect("opened with the device");
        let mut lane = exclusive.lane();
        let player = |source: Option<BufferedSource>| {
            let mut source = source?;
            source.set_raw(false);
            Some(self.player_for(&mixing.mixer, source, false))
        };
        let (current, next) = (player(lane.current.take()), player(lane.next.take()));
        (s.current, s.next) = (current, next);
        Ok(())
    }

    /// Stops all players, keeping the mixer.
    fn clear(s: &mut State) {
        if let Some(exclusive) = &s.exclusive {
            exclusive.set(None);
        }
        for old in [s.current.take(), s.next.take(), s.fading.take()]
            .into_iter()
            .flatten()
        {
            old.stop();
        }
        s.pending = None;
    }

    /// Opens the device at `rate` (keeping the mixer, or making one at that rate).
    fn ensure_device(s: &mut State, rate: SampleRate) -> Result<()> {
        if s.device.is_some() {
            return Ok(());
        }
        let device = open_device(rate)?;
        let mixing = s
            .mixing
            .get_or_insert_with(|| Mixing::new(rate, device.config().channel_count()));
        device.mixer().add(Feed {
            output: mixing.output.clone(),
            channels: mixing.channels,
            rate: mixing.rate,
        });
        s.device = Some(device);
        Ok(())
    }

    /// Queues `source` to follow the current one; it must be gated with
    /// `BufferedSource::play_after` so it stays silent until then. At the same rate
    /// it shares the mixer, for a gapless change; otherwise it waits for `promote_next`.
    pub fn queue_next(&self, mut source: BufferedSource) {
        let mut s = self.state();
        if let Some(exclusive) = &s.exclusive {
            if exclusive.fits(&source) {
                source.set_raw(true);
                let old = exclusive.lane().next.replace(source);
                drop(old);
                s.pending = None;
            } else {
                let old = exclusive.lane().next.take();
                drop(old);
                s.pending = Some(source);
            }
            return;
        }
        if let Some(old) = s.next.take() {
            old.stop();
        }
        s.pending = None;
        let paused = s.current.as_ref().is_some_and(|c| c.is_paused());
        match &s.mixing {
            Some(m) if m.rate == source.sample_rate() => {
                let player = self.player_for(&m.mixer, source, paused);
                s.next = Some(player);
            }
            _ => s.pending = Some(source),
        }
    }

    /// Drops the queued source, if any.
    pub fn cancel_next(&self) {
        let mut s = self.state();
        if let Some(exclusive) = &s.exclusive {
            let old = exclusive.lane().next.take();
            drop(old);
        }
        if let Some(old) = s.next.take() {
            old.stop();
        }
        s.pending = None;
    }

    /// The queued source takes over: at the same rate it already has (and the one it
    /// replaces plays on until it ends, for a crossfade); otherwise it starts now, on the
    /// device reopened at its rate.
    pub fn promote_next(&self) -> Result<()> {
        let mut s = self.state();
        if let Some(exclusive) = &s.exclusive
            && s.pending.is_none()
        {
            let mut lane = exclusive.lane();
            // Usually the lane has moved on by itself already.
            lane.advance();
            let done = lane.done.take();
            drop(lane);
            drop(done);
            return Ok(());
        }
        if let Some(next) = s.next.take() {
            let old = s.current.replace(next);
            if let Some(gone) = std::mem::replace(&mut s.fading, old) {
                gone.stop();
            }
            return Ok(());
        }
        let Some(pending) = s.pending.take() else {
            return Ok(());
        };
        drop(s);
        self.play(pending)
    }

    /// Replaces the current source with `source`, the current one fading out (its
    /// pipeline set to) while `source` fades in. Only at the same rate; otherwise it's `play`.
    pub fn crossfade_to(&self, source: BufferedSource) -> Result<()> {
        let mut s = self.state();
        let same_rate = s.mixing.as_ref().map(|m| m.rate) == Some(source.sample_rate());
        if !same_rate || s.device.is_none() || s.current.is_none() {
            drop(s);
            return self.play(source);
        }
        for old in [s.next.take(), s.fading.take()].into_iter().flatten() {
            old.stop();
        }
        s.pending = None;
        let mixing = s.mixing.as_ref().expect("checked above");
        let player = self.player_for(&mixing.mixer, source, false);
        s.fading = s.current.replace(player);
        Ok(())
    }

    /// The sample rate the current source plays at.
    pub fn rate(&self) -> Option<u32> {
        let s = self.state();
        if let Some(exclusive) = &s.exclusive {
            return Some(exclusive.rate.get());
        }
        s.current.as_ref()?;
        s.mixing.as_ref().map(|m| m.rate.get())
    }

    /// Stops playback and closes the device.
    pub fn stop(&self) {
        let mut s = self.state();
        if let Some(exclusive) = s.exclusive.take() {
            exclusive.drain();
        }
        Self::clear(&mut s);
        s.device = None;
    }

    /// Pauses (closing the device) or resumes (reopening it).
    pub fn toggle(&self) -> Result<()> {
        let mut s = self.state();
        if let Some(exclusive) = &mut s.exclusive {
            if exclusive.stream.take().is_some() || exclusive.lane().current.is_none() {
                return Ok(());
            }
            return match exclusive.reopen() {
                Ok(()) => Ok(()),
                Err(e) => self.fall_back(&mut s, e),
            };
        }
        let Some(current) = &s.current else {
            return Ok(());
        };
        if current.is_paused() {
            let rate = s.mixing.as_ref().expect("a player has a mixer").rate;
            Self::ensure_device(&mut s, rate)?;
            for player in [&s.current, &s.next, &s.fading].into_iter().flatten() {
                player.play();
            }
        } else {
            for player in [&s.current, &s.next, &s.fading].into_iter().flatten() {
                player.pause();
            }
            s.device = None;
        }
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        let s = self.state();
        if let Some(exclusive) = &s.exclusive {
            return exclusive.stream.is_none();
        }
        s.current.as_ref().is_none_or(|c| c.is_paused())
    }

    pub fn set_volume(&self, v: f32) {
        *self.volume.lock().unwrap_or_else(|e| e.into_inner()) = v;
        let s = self.state();
        for player in [&s.current, &s.next, &s.fading].into_iter().flatten() {
            player.set_volume(v);
        }
    }
}

/// Bit-perfect output.
impl Audio {
    /// Turns it on, on `device` (see `exclusive::devices`), or off. From the next `play`.
    pub fn set_exclusive(&self, device: Option<String>) {
        let mut s = self.state();
        s.wanted = device;
        s.fallback = None;
    }

    /// The bits of each sample the device takes, while the exclusive output is in use.
    pub fn exclusive_bits(&self) -> Option<u16> {
        let s = self.state();
        s.exclusive.as_ref()?.stream.as_ref().map(|s| s.bits())
    }

    /// The exclusive output is in use (or paused, or next to be tried): no volume,
    /// ReplayGain or crossfades.
    pub fn is_exclusive(&self) -> bool {
        let s = self.state();
        s.exclusive.is_some() || (s.wanted.is_some() && s.fallback.is_none())
    }

    /// Why the normal output plays although bit-perfect output is on.
    pub fn fallback(&self) -> Option<exclusive::Error> {
        self.state().fallback.clone()
    }

    /// Whether the exclusive device has stopped by itself (it was unplugged, say) since
    /// the last call; playback is paused then.
    pub fn take_lost(&self) -> bool {
        let mut s = self.state();
        let Some(exclusive) = &mut s.exclusive else {
            return false;
        };
        let lost = exclusive.stream.as_ref().is_some_and(|s| s.lost());
        if lost {
            exclusive.stream = None;
        }
        lost
    }

    /// Mutes the exclusive output, which has no volume (the normal one's is set to 0).
    pub fn set_muted(&self, muted: bool) {
        let mut s = self.state();
        s.muted = muted;
        if let Some(exclusive) = &s.exclusive {
            exclusive.lane().muted = muted;
        }
    }
}

/// Opens the default device at `rate`; failing that, at its default rate (the
/// device's mixer then resamples).
fn open_device(rate: SampleRate) -> Result<MixerDeviceSink> {
    // About 50 ms, as rodio picks for the default rate.
    let frames = (rate.get() / 20).next_power_of_two();
    let mut device = DeviceSinkBuilder::from_default_device()
        .and_then(|b| {
            b.with_sample_rate(rate)
                .with_buffer_size(BufferSize::Fixed(frames))
                .open_stream()
        })
        .or_else(|e| {
            eprintln!("cannot open audio output at {rate} Hz ({e}), resampling instead");
            DeviceSinkBuilder::open_default_sink()
        })
        .context("opening audio output")?;
    device.log_on_drop(false);
    Ok(device)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline;

    const RATE: SampleRate = SampleRate::new(8_000).unwrap();

    /// Samples counting up from `from`, so tests can tell them apart.
    fn counting(channels: u16, from: u16, samples: u16) -> impl Source + Send {
        rodio::buffer::SamplesBuffer::new(
            ChannelCount::new(channels).unwrap(),
            RATE,
            (from..from + samples)
                .map(f32::from)
                .collect::<Vec<Sample>>(),
        )
    }

    #[test]
    fn a_lane_plays_sources_back_to_back_untouched() {
        let (mut first, first_handle) = pipeline::spawn(counting(2, 1, 4));
        let (mut second, second_handle) = pipeline::spawn(counting(2, 11, 4));
        first_handle.set_gain(0.5);
        second_handle.set_gain(0.5);
        first.set_raw(true);
        second.set_raw(true);
        second.play_after(&first_handle, Duration::ZERO);
        thread::sleep(Duration::from_millis(100));
        let mut lane = Lane {
            current: Some(first),
            next: Some(second),
            ..Lane::default()
        };
        let mut out = [9.0; 10];
        lane.render(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 11.0, 12.0, 13.0, 14.0, 0.0, 0.0]);
        assert!(first_handle.finished() && second_handle.finished());
        assert!(lane.done.is_some() && lane.ended.is_some());
    }

    #[test]
    fn a_lane_plays_mono_on_both_channels() {
        let (source, _handle) = pipeline::spawn(counting(1, 1, 2));
        thread::sleep(Duration::from_millis(100));
        let mut lane = Lane {
            current: Some(source),
            ..Lane::default()
        };
        let mut out = [9.0; 6];
        lane.render(&mut out);
        assert_eq!(out, [1.0, 1.0, 2.0, 2.0, 0.0, 0.0]);
    }

    #[test]
    fn a_muted_lane_still_moves_on() {
        let (source, handle) = pipeline::spawn(counting(2, 1, 8));
        thread::sleep(Duration::from_millis(100));
        let mut lane = Lane {
            current: Some(source),
            muted: true,
            ..Lane::default()
        };
        let mut out = [9.0; 4];
        lane.render(&mut out);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(handle.position(), Duration::from_micros(250));
    }
}
