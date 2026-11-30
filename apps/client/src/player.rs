//! Audio output: one rodio player per stream, feeding a mixer at the stream's own rate.
//!
//! The device is opened at the playing stream's sample rate, so a 192 kHz track
//! reaches the DAC at 192 kHz rather than resampled to the system's default rate.
//! It's open only while something plays: paused, stopped or idle, it's closed, which
//! also lets the sound server switch the DAC's rate for other apps.
//!
//! With an exclusive output chosen, none of rodio's output is used: a `Lane` hands the
//! samples to a device opened exclusively, unchanged (bit-perfect) or with the volume,
//! gains and crossfades. When that device can't be opened, the normal output plays
//! instead, and `fallback` says why.
//!
//! Either output's mix goes through a `dsp::Chain` (equalizer, volume, limiter), except
//! bit-perfect.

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
    dsp::{Chain, Prepared},
    eq::Equalizer,
    exclusive::{self, CHANNELS, Stream, Target},
    pipeline::{BufferedSource, PipelineHandle},
};

/// The players' mixer, at one sample rate. It outlives the device: closing the
/// device (on pause) and opening it again picks up where the players were.
struct Mixing {
    rate: SampleRate,
    channels: ChannelCount,
    mixer: Mixer,
    output: Arc<Mutex<Processed>>,
}

impl Mixing {
    fn new(rate: SampleRate, channels: ChannelCount, volume: f32, equalizer: &Equalizer) -> Self {
        let (mixer, source) = mixer::mixer(channels, rate);
        let frame = usize::from(channels.get());
        let output = Processed {
            source,
            chain: Chain::new(rate.get(), frame, volume, equalizer),
            frame: vec![0.0; frame],
            at: frame,
        };
        Self {
            rate,
            channels,
            mixer,
            output: Arc::new(Mutex::new(output)),
        }
    }

    fn with_chain(&self, f: impl FnOnce(&mut Chain)) {
        f(&mut self.output.lock().unwrap_or_else(|e| e.into_inner()).chain);
    }
}

/// The mixer's output, through the chain.
struct Processed {
    source: MixerSource,
    chain: Chain,
    /// The frame being handed out, and its next sample.
    frame: Vec<f64>,
    at: usize,
}

impl Processed {
    fn next(&mut self) -> Sample {
        if self.at == self.frame.len() {
            self.at = 0;
            // Whole frames, silent or not: the mixer counts samples to start new sources
            // at the first channel.
            for sample in &mut self.frame {
                *sample = self.source.next().unwrap_or(0.0).into();
            }
            self.chain.process(&mut self.frame);
        }
        self.at += 1;
        self.frame[self.at - 1] as Sample
    }
}

/// Feeds a `Mixing` into the device's own mixer. Other threads lock its output only to
/// change the chain's settings, for a moment.
struct Feed {
    output: Arc<Mutex<Processed>>,
    channels: ChannelCount,
    rate: SampleRate,
}

impl Iterator for Feed {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        // Silence while no player is connected: ending would detach the feed for good.
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        Some(output.next())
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

type Frame = [f64; CHANNELS];

/// The next stereo frame of `source`, if it hasn't ended.
fn pull(source: &mut BufferedSource) -> Option<Frame> {
    let left = source.pull()?;
    let mono = source.channels().get() == 1;
    let right = if mono { left } else { source.pull()? };
    Some([left, right])
}

/// What the exclusive output plays. Bit-perfect, that's one source after the other,
/// untouched; otherwise all of them mixed (each is silent until its turn), through `chain`.
struct Lane {
    bit_perfect: bool,
    current: Option<BufferedSource>,
    /// Follows `current` on the sample after its last, or overlaps its end (a crossfade).
    next: Option<BufferedSource>,
    /// The source before `current`, still fading out (a crossfade).
    fading: Option<BufferedSource>,
    /// The last source that ended, kept so it isn't freed on the audio thread.
    done: Option<BufferedSource>,
    /// When `current` ended with nothing after it.
    ended: Option<Instant>,
    chain: Chain,
    /// Bit-perfect output has no volume, but it can be muted.
    muted: bool,
    /// Frames until the output counts as untouched again (see `Audio::is_untouched`).
    altered: u32,
    rate: u32,
}

impl Lane {
    fn new(bit_perfect: bool, rate: u32, chain: Chain, muted: bool) -> Self {
        Self {
            bit_perfect,
            current: None,
            next: None,
            fading: None,
            done: None,
            ended: None,
            chain,
            muted,
            altered: 0,
            rate,
        }
    }

    /// Fills `out` with stereo frames.
    fn render(&mut self, out: &mut [f64]) {
        for frame in out.as_chunks_mut::<CHANNELS>().0 {
            *frame = if self.bit_perfect {
                self.sequential()
            } else {
                self.mixed()
            };
        }
        // After playing them, so the position moves on.
        if self.bit_perfect && self.muted {
            out.fill(0.0);
            self.altered = self.rate;
        }
    }

    fn sequential(&mut self) -> Frame {
        self.altered = self.altered.saturating_sub(1);
        while let Some(source) = &mut self.current {
            if let Some(frame) = pull(source) {
                // It may have been sought back into after its end.
                self.ended = None;
                return frame;
            }
            if self.next.is_none() {
                self.ended.get_or_insert_with(Instant::now);
                break;
            }
            self.done = std::mem::replace(&mut self.current, self.next.take());
        }
        Frame::default()
    }

    fn mixed(&mut self) -> Frame {
        let mut out = Frame::default();
        let mut altered = false;
        let mut add = |source: &mut Option<BufferedSource>| {
            let Some(source) = source else { return false };
            let Some(frame) = pull(source) else {
                return false;
            };
            altered |= source.take_altered();
            for (out, sample) in out.iter_mut().zip(frame) {
                *out += sample;
            }
            true
        };
        let fading = add(&mut self.fading);
        // In this order, so `next` starts on the very frame `current` has none left for.
        let current = add(&mut self.current);
        let next = add(&mut self.next);
        if !fading && self.fading.is_some() {
            self.done = self.fading.take();
        }
        if fading || current || next {
            self.ended = None;
        } else if self.current.is_some() {
            self.ended.get_or_insert_with(Instant::now);
        }
        altered |= self.chain.process(&mut out);
        if altered {
            self.altered = self.rate; // a second
        } else {
            self.altered = self.altered.saturating_sub(1);
        }
        out
    }

    /// `next` takes over as the current source. Returns what's no longer needed, to be
    /// dropped once the lane is unlocked.
    fn promote(&mut self) -> [Option<BufferedSource>; 2] {
        let mut gone = None;
        if let Some(next) = self.next.take() {
            self.ended = None;
            let old = self.current.replace(next);
            // Bit-perfect, the lane has usually moved on by itself already.
            gone = if self.bit_perfect {
                old
            } else {
                std::mem::replace(&mut self.fading, old)
            };
        }
        [gone, self.done.take()]
    }

    /// `source` takes over from the current source, which fades out. Returns what's no
    /// longer needed, like `promote`.
    fn crossfade_to(&mut self, source: BufferedSource) -> [Option<BufferedSource>; 2] {
        self.ended = None;
        let old = self.current.replace(source);
        [std::mem::replace(&mut self.fading, old), self.next.take()]
    }

    /// Replaces everything with `source`. Returns what was there, like `promote`.
    fn set(&mut self, source: Option<BufferedSource>) -> [Option<BufferedSource>; 4] {
        self.ended = None;
        [
            std::mem::replace(&mut self.current, source),
            self.next.take(),
            self.fading.take(),
            self.done.take(),
        ]
    }
}

/// The exclusive output. Like `Mixing`, its lane outlives the device (while paused).
struct Exclusive {
    target: Target,
    rate: SampleRate,
    lane: Arc<Mutex<Lane>>,
    /// The open device, while playing.
    stream: Option<Stream>,
}

impl Exclusive {
    fn open(target: &Target, rate: SampleRate, lane: Lane) -> Result<Self, exclusive::Error> {
        let mut exclusive = Self {
            target: target.clone(),
            rate,
            lane: Arc::new(Mutex::new(lane)),
            stream: None,
        };
        exclusive.reopen()?;
        Ok(exclusive)
    }

    fn reopen(&mut self) -> Result<(), exclusive::Error> {
        let lane = self.lane.clone();
        // The other side only ever swaps sources or changes settings under this lock.
        let render = move |out: &mut [f64]| {
            lane.lock().unwrap_or_else(|e| e.into_inner()).render(out);
        };
        self.stream = Some(exclusive::open(
            &self.target,
            self.rate.get(),
            Box::new(render),
        )?);
        Ok(())
    }

    /// Changes the lane; what `f` returns is dropped once it's unlocked, so freeing
    /// sources never holds up the audio thread.
    fn with_lane<T>(&self, f: impl FnOnce(&mut Lane) -> T) -> T {
        f(&mut self.lane.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Whether a source can play here without reopening the device.
    fn fits(&self, rate: u32, channels: u16) -> bool {
        self.rate.get() == rate && usize::from(channels) <= CHANNELS
    }

    /// Lets the end of a track that has just ended be heard before the device closes.
    fn drain(&self) {
        let ended = self.with_lane(|lane| lane.ended);
        if let (Some(ended), Some(stream)) = (ended, &self.stream) {
            thread::sleep(stream.latency().saturating_sub(ended.elapsed()));
        }
    }
}

fn fits(exclusive: &Exclusive, source: &BufferedSource) -> bool {
    exclusive.fits(source.sample_rate().get(), source.channels().get())
}

#[derive(Default)]
struct State {
    /// The device to open exclusively, if that's wanted, and how to play through it.
    wanted: Option<Target>,
    /// Why the normal output plays although `wanted` is set.
    fallback: Option<exclusive::Error>,
    /// The exclusive output, while it's the one in use: then there are no players.
    exclusive: Option<Exclusive>,
    muted: bool,
    /// For the device the normal output plays through, and for the exclusive one.
    equalizer: Equalizer,
    exclusive_equalizer: Equalizer,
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
        // At full volume: the chain, after the mixer, sets that.
        let player = Player::connect_new(mixer);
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
        let Some(source) = self.play_exclusive(&mut s, source) else {
            return Ok(());
        };
        let rate = source.sample_rate();
        if s.mixing.as_ref().is_none_or(|m| m.rate != rate) {
            s.device = None;
            s.mixing = None;
        }
        self.ensure_device(&mut s, rate)?;
        let mixing = s.mixing.as_ref().expect("opened with the device");
        let player = self.player_for(&mixing.mixer, source, false);
        s.current = Some(player);
        Ok(())
    }

    /// Plays `source` on the exclusive output, if it's wanted and can be had;
    /// otherwise closes it, and gives `source` back.
    fn play_exclusive(&self, s: &mut State, mut source: BufferedSource) -> Option<BufferedSource> {
        let Some(target) = s.wanted.clone() else {
            s.exclusive = None;
            s.fallback = None;
            return Some(source);
        };
        let reusable = s
            .exclusive
            .as_ref()
            .is_some_and(|e| e.target == target && e.stream.is_some() && fits(e, &source));
        if !reusable {
            // The device may be the same one, so it's closed first.
            s.exclusive = None;
            s.device = None;
            let channels = source.channels().get();
            let opened = if usize::from(channels) > CHANNELS {
                Err(exclusive::Error::Channels(channels))
            } else {
                let rate = source.sample_rate();
                let equalizer = &s.exclusive_equalizer;
                let chain = Chain::new(rate.get(), CHANNELS, self.volume(), equalizer);
                let lane = Lane::new(target.bit_perfect, rate.get(), chain, s.muted);
                Exclusive::open(&target, rate, lane)
            };
            match opened {
                Ok(exclusive) => s.exclusive = Some(exclusive),
                Err(e) => {
                    eprintln!("no exclusive output on {}: {e}", target.device);
                    s.fallback = Some(e);
                    return Some(source);
                }
            }
        }
        s.fallback = None;
        source.set_raw(target.bit_perfect);
        s.exclusive
            .as_ref()?
            .with_lane(|lane| lane.set(Some(source)));
        None
    }

    /// Carries on with the normal output, as the exclusive one can't be reopened (`why`).
    fn fall_back(&self, s: &mut State, why: exclusive::Error) -> Result<()> {
        let Some(exclusive) = s.exclusive.take() else {
            return Ok(());
        };
        eprintln!("no exclusive output on {}: {why}", exclusive.target.device);
        s.fallback = Some(why);
        s.mixing = None;
        self.ensure_device(s, exclusive.rate)?;
        let mixing = s.mixing.as_ref().expect("opened with the device");
        let [current, next, fading, _] = exclusive.with_lane(|lane| lane.set(None));
        let player = |source: Option<BufferedSource>| {
            let mut source = source?;
            source.set_raw(false);
            Some(self.player_for(&mixing.mixer, source, false))
        };
        let (current, next, fading) = (player(current), player(next), player(fading));
        (s.current, s.next, s.fading) = (current, next, fading);
        Ok(())
    }

    /// Stops all players, keeping the mixer.
    fn clear(s: &mut State) {
        if let Some(exclusive) = &s.exclusive {
            exclusive.with_lane(|lane| lane.set(None));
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
    fn ensure_device(&self, s: &mut State, rate: SampleRate) -> Result<()> {
        if s.device.is_some() {
            return Ok(());
        }
        let device = open_device(rate)?;
        let channels = device.config().channel_count();
        let equalizer = &s.equalizer;
        let mixing = s
            .mixing
            .get_or_insert_with(|| Mixing::new(rate, channels, self.volume(), equalizer));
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
            let (next, pending) = if fits(exclusive, &source) {
                source.set_raw(exclusive.target.bit_perfect);
                (Some(source), None)
            } else {
                (None, Some(source))
            };
            exclusive.with_lane(|lane| std::mem::replace(&mut lane.next, next));
            s.pending = pending;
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
            exclusive.with_lane(|lane| lane.next.take());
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
            exclusive.with_lane(Lane::promote);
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
    pub fn crossfade_to(&self, mut source: BufferedSource) -> Result<()> {
        let mut s = self.state();
        if let Some(exclusive) = &s.exclusive {
            let possible = s.wanted.as_ref() == Some(&exclusive.target)
                && !exclusive.target.bit_perfect
                && exclusive.stream.is_some()
                && fits(exclusive, &source);
            if !possible {
                drop(s);
                return self.play(source);
            }
            source.set_raw(false);
            exclusive.with_lane(|lane| lane.crossfade_to(source));
            s.pending = None;
            return Ok(());
        }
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

    /// Whether the current source can crossfade into one with pipeline `next`, at the
    /// same rate: bit-perfect output never fades, and exclusive output is only stereo.
    pub fn can_crossfade_to(&self, next: &PipelineHandle) -> bool {
        match &self.state().exclusive {
            Some(e) => !e.target.bit_perfect && e.fits(next.sample_rate(), next.channels()),
            None => true,
        }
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
            if exclusive.stream.take().is_some()
                || exclusive.with_lane(|lane| lane.current.is_none())
            {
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
            self.ensure_device(&mut s, rate)?;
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
        if let Some(mixing) = &s.mixing {
            mixing.with_chain(|chain| chain.set_volume(v));
        }
        if let Some(exclusive) = &s.exclusive {
            exclusive.with_lane(|lane| lane.chain.set_volume(v));
        }
    }

    /// Sets the equalizers for the device the normal output plays through (`normal`) and
    /// for the one to open exclusively; bit-perfect output uses neither.
    pub fn set_equalizers(&self, normal: &Equalizer, exclusive: &Equalizer) {
        let mut s = self.state();
        if s.equalizer != *normal {
            s.equalizer = *normal;
            if let Some(mixing) = &s.mixing {
                let channels = usize::from(mixing.channels.get());
                let new = Prepared::new(normal, mixing.rate.get(), channels);
                mixing.with_chain(|chain| chain.set_equalizer(new));
            }
        }
        if s.exclusive_equalizer != *exclusive {
            s.exclusive_equalizer = *exclusive;
            if let Some(output) = &s.exclusive {
                let new = Prepared::new(exclusive, output.rate.get(), CHANNELS);
                output.with_lane(|lane| lane.chain.set_equalizer(new));
            }
        }
    }
}

/// Exclusive output, bit-perfect or not.
impl Audio {
    /// Plays through `target` (`None`: the normal output), from the next `play`.
    pub fn set_exclusive(&self, target: Option<Target>) {
        let mut s = self.state();
        s.wanted = target;
        s.fallback = None;
    }

    /// The bits of each sample the device takes, while the exclusive output is in use.
    pub fn exclusive_bits(&self) -> Option<u16> {
        let s = self.state();
        s.exclusive.as_ref()?.stream.as_ref().map(|s| s.bits())
    }

    /// Bit-perfect output is in use (or paused, or next to be tried): no volume,
    /// ReplayGain or crossfades.
    pub fn is_bit_perfect(&self) -> bool {
        let s = self.state();
        match &s.exclusive {
            Some(exclusive) => exclusive.target.bit_perfect,
            None => s.fallback.is_none() && s.wanted.as_ref().is_some_and(|t| t.bit_perfect),
        }
    }

    /// Whether the exclusive output sends samples exactly as decoded: nothing (equalizer,
    /// volume, limiter, gain, fade or mute) has changed any for a second. That's longer than dithering
    /// goes on after it's needed, plus what the device still holds.
    pub fn is_untouched(&self) -> bool {
        let s = self.state();
        let altered = |e: &Exclusive| e.with_lane(|lane| lane.altered);
        s.exclusive.as_ref().is_some_and(|e| altered(e) == 0)
    }

    /// Why the normal output plays although an exclusive one was chosen.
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

    /// Mutes bit-perfect output, which has no volume (elsewhere, that's set to 0).
    pub fn set_muted(&self, muted: bool) {
        let mut s = self.state();
        s.muted = muted;
        if let Some(exclusive) = &s.exclusive {
            exclusive.with_lane(|lane| lane.muted = muted);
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

    /// What `counting`'s samples are divided by: an exact step, and far from full scale,
    /// where the limiter would act.
    const STEP: f64 = 1024.0;

    fn steps<const N: usize>(samples: [f64; N]) -> [f64; N] {
        samples.map(|s| s / STEP)
    }

    /// Samples counting up from `from` (over `STEP`), so tests can tell them apart.
    fn counting(channels: u16, from: u16, samples: u16) -> impl Source + Send {
        rodio::buffer::SamplesBuffer::new(
            ChannelCount::new(channels).unwrap(),
            RATE,
            (from..from + samples)
                .map(|s| f32::from(s) / STEP as f32)
                .collect::<Vec<Sample>>(),
        )
    }

    fn settle() {
        thread::sleep(Duration::from_millis(100));
    }

    fn lane(bit_perfect: bool, volume: f32) -> Lane {
        let chain = Chain::new(RATE.get(), CHANNELS, volume, &Equalizer::default());
        Lane::new(bit_perfect, RATE.get(), chain, false)
    }

    /// An equalizer that only turns everything down by about 6 dB.
    fn half() -> Equalizer {
        let mut equalizer = Equalizer {
            on: true,
            ..Equalizer::default()
        };
        equalizer.curve.preamp = Some(20.0 * 0.5f64.log10());
        equalizer
    }

    /// Two stereo sources of two frames each, the second following the first.
    fn pair() -> [(BufferedSource, PipelineHandle); 2] {
        let first = pipeline::spawn(counting(2, 1, 4));
        let mut second = pipeline::spawn(counting(2, 11, 4));
        second.0.play_after(&first.1, Duration::ZERO);
        settle();
        [first, second]
    }

    #[test]
    fn a_bit_perfect_lane_plays_back_to_back_untouched() {
        let [(mut first, first_handle), (mut second, second_handle)] = pair();
        first_handle.set_gain(0.5);
        second_handle.set_gain(0.5);
        first.set_raw(true);
        second.set_raw(true);
        // No volume or equalizer either.
        let chain = Chain::new(RATE.get(), CHANNELS, 0.3, &half());
        let mut lane = Lane::new(true, RATE.get(), chain, false);
        lane.current = Some(first);
        lane.next = Some(second);
        let mut out = [9.0; 10];
        lane.render(&mut out);
        let expected = [1.0, 2.0, 3.0, 4.0, 11.0, 12.0, 13.0, 14.0, 0.0, 0.0];
        assert_eq!(out, steps(expected));
        assert!(first_handle.finished() && second_handle.finished());
        assert!(lane.done.is_some() && lane.ended.is_some());
        assert_eq!(lane.altered, 0);
    }

    #[test]
    fn a_mixing_lane_is_gapless_and_exact_when_nothing_is_changed() {
        let [(first, _first_handle), (second, second_handle)] = pair();
        let mut lane = lane(false, 1.0);
        lane.current = Some(first);
        lane.next = Some(second);
        let mut out = [9.0; 6];
        lane.render(&mut out);
        assert_eq!(out, steps([1.0, 2.0, 3.0, 4.0, 11.0, 12.0]));
        // Promoted a little late, as the app does: it plays on, and the first is let go.
        assert!(second_handle.started());
        drop(lane.promote());
        let mut out = [9.0; 4];
        lane.render(&mut out);
        assert_eq!(out, steps([13.0, 14.0, 0.0, 0.0]));
        assert!(lane.fading.is_none() && lane.done.is_some() && lane.ended.is_some());
        assert_eq!(lane.altered, 0);
    }

    #[test]
    fn a_mixing_lane_applies_gain_and_volume() {
        let (source, handle) = pipeline::spawn(counting(2, 1, 4));
        handle.set_gain(0.5);
        settle();
        let mut lane = lane(false, 0.5);
        lane.current = Some(source);
        let mut out = [9.0; 4];
        lane.render(&mut out);
        assert_eq!(out, steps([0.25, 0.5, 0.75, 1.0]));
        assert_eq!(lane.altered, RATE.get());
    }

    #[test]
    fn a_mixing_lane_counts_as_untouched_a_second_after_the_last_change() {
        let mut lane = lane(false, 0.5);
        lane.render(&mut [0.0; 2]);
        lane.chain.set_volume(1.0);
        let second = 2 * RATE.get() as usize;
        lane.render(&mut vec![0.0; second]);
        assert!(lane.altered > 0);
        lane.render(&mut vec![0.0; second]);
        assert_eq!(lane.altered, 0);
    }

    #[test]
    fn a_mixing_lane_crossfades() {
        let frames = 1000u16;
        let halves = || {
            let samples = vec![0.5 as Sample; usize::from(frames) * 2];
            rodio::buffer::SamplesBuffer::new(ChannelCount::new(2).unwrap(), RATE, samples)
        };
        let fade = Duration::from_millis(50); // 400 frames
        let (first, first_handle) = pipeline::spawn(halves());
        let (mut second, second_handle) = pipeline::spawn(halves());
        settle();
        first_handle.set_fade_out(fade);
        second.play_after(&first_handle, fade);
        second_handle.set_fade_in(fade);
        let mut lane = lane(false, 1.0);
        lane.current = Some(first);
        lane.next = Some(second);
        let mut out = vec![0.0; 2 * 600];
        lane.render(&mut out);
        assert!(out.iter().all(|&s| s == 0.5));
        assert!(!second_handle.started());
        // Halfway through, both are at sin(45°), as in the normal output.
        let mut out = vec![0.0; 2 * 400];
        lane.render(&mut out);
        assert!(second_handle.started());
        assert!(
            (out[400] - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.01,
            "{}",
            out[400]
        );
        drop(lane.promote());
        let mut out = vec![0.0; 2 * 100];
        lane.render(&mut out);
        assert!(out[2..].iter().all(|&s| s == 0.5));
        assert!(lane.fading.is_none());
    }

    #[test]
    fn skipping_crossfades_out_of_what_plays() {
        let (first, first_handle) = pipeline::spawn(counting(2, 1, 4000));
        let (second, _second_handle) = pipeline::spawn(counting(2, 1, 4000));
        settle();
        let mut lane = lane(false, 1.0);
        lane.current = Some(first);
        lane.render(&mut [0.0; 20]);
        first_handle.fade_out_now(Duration::from_millis(10)); // 80 frames
        drop(lane.crossfade_to(second));
        assert!(lane.fading.is_some());
        lane.render(&mut [0.0; 200]);
        assert!(first_handle.finished() && lane.fading.is_none());
        assert!(lane.current.is_some() && lane.ended.is_none());
    }

    #[test]
    fn a_lane_plays_mono_on_both_channels() {
        for bit_perfect in [true, false] {
            let (source, _handle) = pipeline::spawn(counting(1, 1, 2));
            settle();
            let mut lane = lane(bit_perfect, 1.0);
            lane.current = Some(source);
            let mut out = [9.0; 6];
            lane.render(&mut out);
            assert_eq!(out, steps([1.0, 1.0, 2.0, 2.0, 0.0, 0.0]));
        }
    }

    #[test]
    fn a_muted_bit_perfect_lane_still_moves_on() {
        let (source, handle) = pipeline::spawn(counting(2, 1, 8));
        settle();
        let mut lane = lane(true, 1.0);
        lane.muted = true;
        lane.current = Some(source);
        let mut out = [9.0; 4];
        lane.render(&mut out);
        assert_eq!(out, [0.0; 4]);
        assert_eq!(handle.position(), Duration::from_micros(250));
        assert!(lane.altered > 0);
    }

    #[test]
    fn a_mixing_lane_is_equalized() {
        let (source, _handle) = pipeline::spawn(counting(2, 1, 4));
        settle();
        let chain = Chain::new(RATE.get(), CHANNELS, 1.0, &half());
        let mut lane = Lane::new(false, RATE.get(), chain, false);
        lane.current = Some(source);
        let mut out = [9.0; 4];
        lane.render(&mut out);
        for (sample, expected) in out.iter().zip(steps([0.5, 1.0, 1.5, 2.0])) {
            assert!((sample - expected).abs() < 1e-12, "{out:?}");
        }
        assert!(lane.altered > 0);
    }

    /// The normal output's mix: whatever's read before a source starts (an odd number of
    /// samples, here), its left channel stays on the left.
    #[test]
    fn the_normal_output_is_equalized_with_its_channels_in_place() {
        for channels in [2, 6] {
            let count = ChannelCount::new(channels).unwrap();
            for (equalizer, volume, level) in [
                (Equalizer::default(), 1.0, 1.0),
                (half(), 1.0, 0.5),
                (half(), 0.5, 0.25),
            ] {
                let mixing = Mixing::new(RATE, count, volume, &equalizer);
                let next = || mixing.output.lock().unwrap().next();
                for _ in 0..channels + 1 {
                    assert_eq!(next(), 0.0);
                }
                let (source, _handle) = pipeline::spawn(counting(channels, 1, channels * 2));
                settle();
                mixing.mixer.add(source);
                let rest: Vec<Sample> = (0..channels * 4).map(|_| next()).collect();
                let start = rest.iter().position(|&s| s != 0.0).expect("it plays");
                // `channels + 1` samples came before these.
                assert_eq!((start + 1) % usize::from(channels), 0);
                for (i, sample) in rest[start..][..usize::from(channels) * 2]
                    .iter()
                    .enumerate()
                {
                    let expected = (i + 1) as f64 / STEP * level;
                    assert!((f64::from(*sample) - expected).abs() < 1e-7, "{rest:?}");
                }
            }
        }
    }
}
