//! Linux: ALSA's `hw:` devices, which play exactly what they're given or not at all.

use std::{
    io::{self, ErrorKind},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use alsa::{
    Ctl, Direction, Output, ValueOr, card,
    ctl::DeviceIter,
    pcm::{Access, Format, Frames, HwParams, PCM, State},
};

use super::{CHANNELS, Config, Device, Error, Layout, Opened, Ready, Render, reserve};

/// How long a card may stay busy after the sound server let it go.
const BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// The widest first: a narrower sample just leaves the lowest bits zero.
const LAYOUTS: [(Layout, Format); 4] = [
    (Layout::S32, Format::S32LE),
    (Layout::S24Packed, Format::S243LE),
    (Layout::S24Low, Format::S24LE),
    (Layout::S16, Format::S16LE),
];

/// Not among Rust's error kinds: the device is gone (unplugged).
const ENXIO: i32 = 6;
const ENODEV: i32 = 19;

fn kind(e: &alsa::Error) -> ErrorKind {
    io::Error::from_raw_os_error(e.errno()).kind()
}

impl From<alsa::Error> for Error {
    fn from(e: alsa::Error) -> Self {
        match kind(&e) {
            _ if matches!(e.errno(), ENXIO | ENODEV) => Error::NotFound,
            ErrorKind::NotFound => Error::NotFound,
            ErrorKind::ResourceBusy => Error::Busy,
            ErrorKind::PermissionDenied => Error::NotAllowed,
            _ => Error::Other(e.to_string()),
        }
    }
}

/// By the card's name rather than its number, which changes with what's plugged in.
fn hw_id(card: &str, device: i64) -> String {
    format!("hw:CARD={card},DEV={device}")
}

pub fn devices() -> Vec<Device> {
    let mut devices = Vec::new();
    for card in card::Iter::new().flatten() {
        let Ok(ctl) = Ctl::from_card(&card, true) else {
            continue;
        };
        let Ok(info) = ctl.card_info() else { continue };
        let (Ok(id), Ok(card_name)) = (info.get_id(), info.get_name()) else {
            continue;
        };
        for device in DeviceIter::new(&ctl) {
            // Cards have capture-only devices too.
            let Ok(pcm) = ctl.pcm_info(device as u32, 0, Direction::Playback) else {
                continue;
            };
            devices.push(Device {
                id: hw_id(id, device.into()),
                name: match pcm.get_name() {
                    Ok(name) if !name.is_empty() && name != card_name => {
                        format!("{card_name} – {name}")
                    }
                    _ => card_name.into(),
                },
            });
        }
    }
    devices
}

/// The sound server's default output: the ALSA device behind it, or, when there's none
/// (Bluetooth, say), the output itself. ALSA itself only knows "the sound server".
pub fn default_output() -> Option<Device> {
    let pactl = |args: &[&str]| {
        let out = Command::new("pactl")
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .ok()?;
        out.status.success().then_some(())?;
        String::from_utf8(out.stdout).ok()
    };
    let sink = pactl(&["get-default-sink"])?;
    let sink = sink.trim();
    let list = pactl(&["list", "sinks"])?;
    let hardware = || {
        let (card, device) = sink_device(&list, sink)?;
        let ctl = Ctl::from_card(&alsa::Card::new(card), true).ok()?;
        let id = hw_id(ctl.card_info().ok()?.get_id().ok()?, device);
        devices().into_iter().find(|d| d.id == id)
    };
    hardware().or_else(|| {
        Some(Device {
            id: format!("sink:{sink}"),
            name: sink_description(&list, sink)?,
        })
    })
}

/// `sink`'s part of what `pactl list sinks` printed.
fn sink_block<'a>(list: &'a str, sink: &str) -> Option<&'a str> {
    let name = format!("Name: {sink}");
    list.split("\n\n")
        .find(|block| block.lines().any(|l| l.trim() == name))
}

fn sink_description(list: &str, sink: &str) -> Option<String> {
    let mut lines = sink_block(list, sink)?.lines();
    let description = lines.find_map(|l| l.trim().strip_prefix("Description: "))?;
    Some(description.to_owned())
}

/// The card and device numbers of `sink`, in what `pactl list sinks` printed.
fn sink_device(list: &str, sink: &str) -> Option<(i32, i64)> {
    let block = sink_block(list, sink)?;
    let property = |key: &str| {
        block.lines().find_map(|l| {
            let value = l.trim().strip_prefix(key)?.trim_start().strip_prefix('=')?;
            Some(value.trim().trim_matches('"').to_owned())
        })
    };
    Some((
        property("alsa.card")?.parse().ok()?,
        property("alsa.device")?.parse().ok()?,
    ))
}

/// The number the card in `device` has now.
fn card_number(device: &str) -> Result<i32, Error> {
    let wanted = device
        .strip_prefix("hw:CARD=")
        .and_then(|d| d.split(',').next())
        .ok_or(Error::NotFound)?;
    card::Iter::new()
        .flatten()
        .find(|card| {
            Ctl::from_card(card, true)
                .and_then(|ctl| ctl.card_info())
                .is_ok_and(|info| info.get_id() == Ok(wanted))
        })
        .map(|card| card.get_index())
        .ok_or(Error::NotFound)
}

fn open_pcm(device: &str) -> Result<PCM, Error> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        // Non-blocking, as opening a busy device would wait for it otherwise.
        match PCM::new(device, Direction::Playback, true).map_err(Error::from) {
            Err(Error::Busy) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

struct Setup {
    layout: Layout,
    channels: usize,
    buffer: Frames,
    period: Frames,
}

fn configure(pcm: &PCM, rate: u32) -> Result<Setup, Error> {
    let hw = HwParams::any(pcm)?;
    hw.set_rate_resample(false)?;
    hw.set_access(Access::RWInterleaved)?;
    if hw.test_rate(rate).is_err() {
        return Err(Error::Rate(rate));
    }
    hw.set_rate(rate, ValueOr::Nearest)?;
    // Some interfaces only take all their channels at once.
    let channels = hw.set_channels_near(CHANNELS as u32)? as usize;
    if channels < CHANNELS {
        return Err(Error::Other("the device is mono".into()));
    }
    let (layout, format) = LAYOUTS
        .into_iter()
        .find(|&(_, format)| hw.test_format(format).is_ok())
        .ok_or_else(|| Error::Other("the device takes no integer samples".into()))?;
    hw.set_format(format)?;
    // 100 ms, filled 25 ms at a time.
    hw.set_buffer_size_near(Frames::from(rate / 10))?;
    hw.set_period_size_near(Frames::from(rate / 40), ValueOr::Nearest)?;
    pcm.hw_params(&hw)?;
    let (buffer, period) = (hw.get_buffer_size()?, hw.get_period_size()?);

    let sw = pcm.sw_params_current()?;
    // Starts once it's full (but for what doesn't fill a period).
    sw.set_start_threshold(buffer / period * period)?;
    sw.set_avail_min(period)?;
    pcm.sw_params(&sw)?;
    Ok(Setup {
        layout,
        channels,
        buffer,
        period,
    })
}

/// The bits the hardware really uses: often 24 of 32. Only ALSA's own description of
/// the device has them, for lack of a call in the bindings.
fn significant_bits(pcm: &PCM) -> Option<u16> {
    let mut out = Output::buffer_open().ok()?;
    pcm.dump_hw_setup(&mut out).ok()?;
    out.buffer_string(|text| {
        let text = String::from_utf8_lossy(text);
        text.lines().find_map(|l| {
            let (key, value) = l.split_once(':')?;
            (key.trim() == "msbits").then(|| value.trim().parse().ok())?
        })
    })
}

pub fn run(
    config: &Config,
    mut render: Render,
    ready: &Ready,
    stop: &AtomicBool,
) -> Result<(), Error> {
    let Config { device, rate, .. } = config;
    let rate = *rate;
    // Until this returns; dropped after `pcm`, so the card is free when it's given back.
    let _reservation = reserve::reserve(card_number(device)?, device)?;
    let pcm = open_pcm(device)?;
    let setup = configure(&pcm, rate)?;
    let bits = setup.layout.bits();
    let mut quantizer = config.quantizer(significant_bits(&pcm).map_or(bits, |b| b.min(bits)));
    ready.opened(Opened {
        bits: quantizer.bits(),
        latency: Duration::from_secs_f64(setup.buffer as f64 / f64::from(rate)),
    });

    let io = pcm.io_bytes();
    let frame_bytes = setup.layout.bytes() * setup.channels;
    let mut samples = vec![0.0; setup.period as usize * CHANNELS];
    let mut packed = Vec::new();
    // Bytes of `packed` already written.
    let mut written = 0;
    while !stop.load(Ordering::Relaxed) {
        if written == packed.len() {
            render(&mut samples);
            setup
                .layout
                .pack(&samples, setup.channels, &mut quantizer, &mut packed);
            written = 0;
        }
        match io.writei(&packed[written..]) {
            Ok(frames) => written += frames * frame_bytes,
            Err(e) if kind(&e) == ErrorKind::WouldBlock => {
                // Full: wait for room, but not so long that stopping has to.
                if pcm.state() == State::Prepared {
                    pcm.start()?;
                }
                if let Err(e) = pcm.wait(Some(100)) {
                    pcm.try_recover(e, true)?;
                }
            }
            Err(e) => {
                eprintln!("exclusive output: {e}, recovering");
                pcm.try_recover(e, true)?;
            }
        }
    }
    let _ = pcm.drop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_card_behind_a_sink() {
        let list = "Sink #55\n\tState: IDLE\n\tName: alsa_output.analog\n\tProperties:\n\
                    \t\tapi.alsa.pcm.card = \"7\"\n\t\talsa.card = \"1\"\n\
                    \t\talsa.card_name = \"HD-Audio\"\n\t\talsa.device = \"0\"\n\n\
                    Sink #56\n\tState: RUNNING\n\tName: alsa_output.hdmi\n\tProperties:\n\
                    \t\talsa.card = \"0\"\n\t\talsa.device = \"8\"\n\n\
                    Sink #57\n\tName: bluez_output.headphones\n\tDescription: My headphones\n\
                    \tProperties:\n";
        assert_eq!(sink_device(list, "alsa_output.analog"), Some((1, 0)));
        assert_eq!(sink_device(list, "alsa_output.hdmi"), Some((0, 8)));
        assert_eq!(sink_device(list, "bluez_output.headphones"), None);
        assert_eq!(sink_device(list, "missing"), None);
        let description = sink_description(list, "bluez_output.headphones");
        assert_eq!(description.as_deref(), Some("My headphones"));
        assert_eq!(sink_description(list, "missing"), None);
    }
}
