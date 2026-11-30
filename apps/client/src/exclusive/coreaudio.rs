//! macOS: Core Audio's hog mode, with the device set to its best integer format at the
//! track's rate. Alone on the device and at full level, Core Audio only turns our `f32`
//! samples back into the integers they were made from.

use std::{
    process,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use coreaudio::audio_unit::{
    AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat,
    audio_format::LinearPcmFlags,
    macos_helpers::{
        AliveListener, get_audio_device_ids_for_scope, get_audio_device_supports_scope,
        get_default_device_id, get_device_id_from_name, get_device_name, get_hogging_pid,
        get_supported_physical_stream_formats, set_device_physical_stream_format,
        set_device_sample_rate, toggle_hog_mode,
    },
    render_callback::{self, data},
};

use crate::dsp::Quantizer;

use super::{CHANNELS, Config, Device, Error, Opened, Ready, Render};

// From AudioUnitProperties.h and CoreAudioBaseTypes.h.
const CURRENT_DEVICE: u32 = 2000;
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const IS_SIGNED_INTEGER: u32 = 1 << 2;
const IS_NON_MIXABLE: u32 = 1 << 6;

/// Audio Core Audio holds: its usual buffers are 512 frames, so this has room to spare.
const LATENCY: Duration = Duration::from_millis(50);

impl From<coreaudio::Error> for Error {
    fn from(e: coreaudio::Error) -> Self {
        Error::Other(e.to_string())
    }
}

/// Devices go by name: their numbers change, and it's what the helpers look up.
pub fn devices() -> Vec<Device> {
    get_audio_device_ids_for_scope(Scope::Output)
        .unwrap_or_default()
        .into_iter()
        .filter(|&id| get_audio_device_supports_scope(id, Scope::Output).unwrap_or(false))
        .filter_map(|id| get_device_name(id).ok())
        .map(|name| Device {
            id: name.clone(),
            name,
        })
        .collect()
}

pub fn default_output() -> Option<Device> {
    let name = get_device_name(get_default_device_id(false)?).ok()?;
    Some(Device {
        id: name.clone(),
        name,
    })
}

/// The device for this process alone, until it's dropped.
struct Hog(u32);

impl Hog {
    fn new(device: u32) -> Result<Self, Error> {
        let us = process::id() as i32;
        match get_hogging_pid(device)? {
            pid if pid == us => Ok(Hog(device)),
            -1 if toggle_hog_mode(device)? == us => Ok(Hog(device)),
            -1 => Err(Error::NotAllowed),
            _ => Err(Error::Busy),
        }
    }
}

impl Drop for Hog {
    fn drop(&mut self) {
        // It's a toggle: only when it's still ours.
        if get_hogging_pid(self.0).ok() == Some(process::id() as i32) {
            let _ = toggle_hog_mode(self.0);
        }
    }
}

/// Sets the device's best integer format at `rate`, and returns its bits.
fn set_format(device: u32, rate: u32) -> Result<u16, Error> {
    let wanted = f64::from(rate);
    let best = get_supported_physical_stream_formats(device)?
        .into_iter()
        .filter(|f| {
            let (format, rates) = (&f.mFormat, &f.mSampleRateRange);
            format.mFormatID == LINEAR_PCM
                && format.mFormatFlags & IS_SIGNED_INTEGER != 0
                // Those can't take the `f32` samples an audio unit sends.
                && format.mFormatFlags & IS_NON_MIXABLE == 0
                && format.mChannelsPerFrame as usize >= CHANNELS
                && (rates.mMinimum..=rates.mMaximum).contains(&wanted)
        })
        // The most bits, then the fewest channels.
        .max_by_key(|f| {
            (
                f.mFormat.mBitsPerChannel,
                std::cmp::Reverse(f.mFormat.mChannelsPerFrame),
            )
        })
        .ok_or(Error::Rate(rate))?;
    let mut format = best.mFormat;
    format.mSampleRate = wanted;
    set_device_physical_stream_format(device, format)?;
    set_device_sample_rate(device, wanted)?;
    Ok(format.mBitsPerChannel as u16)
}

fn open_unit(
    device: u32,
    rate: u32,
    mut quantizer: Quantizer,
    mut render: Render,
) -> Result<AudioUnit, Error> {
    // Always this very device: the helper for this would follow the system's default one.
    let mut unit = AudioUnit::new_uninitialized(IOType::HalOutput)?;
    unit.set_property(
        CURRENT_DEVICE,
        Scope::Global,
        Element::Output,
        Some(&device),
    )?;
    unit.set_stream_format(
        StreamFormat {
            sample_rate: rate.into(),
            sample_format: SampleFormat::F32,
            flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
            channels: CHANNELS as u32,
        },
        Scope::Input,
        Element::Output,
    )?;
    // Room for any usual buffer, so the callback doesn't allocate.
    let mut samples: Vec<f64> = Vec::with_capacity(8192 * CHANNELS);
    unit.set_render_callback(move |args: render_callback::Args<data::Interleaved<f32>>| {
        let buffer = args.data.buffer;
        samples.resize(buffer.len(), 0.0);
        render(&mut samples);
        let frames = samples.as_chunks::<CHANNELS>().0;
        for (out, &frame) in buffer.as_chunks_mut::<CHANNELS>().0.iter_mut().zip(frames) {
            // Exact: no more than `MAX_BITS` bits.
            let values = quantizer.frame(frame);
            *out = values.map(|value| quantizer.sample(value) as f32);
        }
        Ok(())
    })?;
    unit.initialize()?;
    Ok(unit)
}

pub fn run(config: &Config, render: Render, ready: &Ready, stop: &AtomicBool) -> Result<(), Error> {
    let rate = config.rate;
    let device = get_device_id_from_name(&config.device, false).ok_or(Error::NotFound)?;
    // Dropped last, once the unit has stopped.
    let _hog = Hog::new(device)?;
    let quantizer = config.quantizer(set_format(device, rate)?);
    let bits = quantizer.bits();
    let mut alive = AliveListener::new(device);
    alive.register()?;
    let mut unit = open_unit(device, rate, quantizer, render)?;
    unit.start()?;
    ready.opened(Opened {
        bits,
        latency: LATENCY,
    });
    while !stop.load(Ordering::Relaxed) {
        if !alive.is_alive() {
            return Err(Error::NotFound);
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = unit.stop();
    Ok(())
}
