//! Windows: WASAPI's exclusive mode, which bypasses the system's audio engine.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use wasapi::{
    AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat,
    calculate_period_100ns, deinitialize, initialize_mta,
};

use super::{CHANNELS, Config, Device, Error, Layout, Opened, Ready, Render};

// From audioclient.h.
const AUDCLNT_E_DEVICE_IN_USE: u32 = 0x8889_000A;
const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: u32 = 0x8889_000E;
const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: u32 = 0x8889_0019;
const AUDCLNT_E_DEVICE_INVALIDATED: u32 = 0x8889_0004;
const E_NOTFOUND: u32 = 0x8007_0490;

/// 100 ms, in WASAPI's units of 100 ns.
const BUFFER: i64 = 1_000_000;

/// Layouts with their valid bits, the best first: 24 bits are all that's needed, but
/// some devices only take 32.
const LAYOUTS: [(Layout, usize); 4] = [
    (Layout::S32, 24),
    (Layout::S24Packed, 24),
    (Layout::S32, 32),
    (Layout::S16, 16),
];

fn code(e: &WasapiError) -> Option<u32> {
    match e {
        WasapiError::Windows(e) => Some(e.code().0 as u32),
        _ => None,
    }
}

impl From<WasapiError> for Error {
    fn from(e: WasapiError) -> Self {
        match code(&e) {
            Some(AUDCLNT_E_DEVICE_IN_USE) => Error::Busy,
            Some(AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED) => Error::NotAllowed,
            Some(AUDCLNT_E_DEVICE_INVALIDATED | E_NOTFOUND) => Error::NotFound,
            _ => Error::Other(e.to_string()),
        }
    }
}

/// COM on this thread, while this lives. Anything that uses COM must be dropped first.
struct Com;

impl Com {
    fn new() -> Result<Self, Error> {
        initialize_mta()
            .ok()
            .map_err(|e| Error::Other(e.to_string()))?;
        Ok(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: `new` initialized COM on this thread, and whatever uses it is gone.
        unsafe { deinitialize() };
    }
}

/// Runs `f` on a thread of its own, as the UI's uses COM in another mode.
fn with_com<T: Send + 'static>(f: fn() -> Result<T, Error>) -> Option<T> {
    let result = thread::spawn(move || {
        let _com = Com::new()?;
        f()
    })
    .join()
    .ok()?;
    result
        .inspect_err(|e| eprintln!("listing audio devices: {e}"))
        .ok()
}

pub fn devices() -> Vec<Device> {
    with_com(|| {
        let enumerator = DeviceEnumerator::new()?;
        let collection = enumerator.get_device_collection(Direction::Render)?;
        let mut devices = Vec::new();
        for i in 0..collection.get_nbr_devices()? {
            let device = collection.get_device_at_index(i)?;
            devices.push(Device {
                id: device.get_id()?,
                name: device.get_friendlyname()?,
            });
        }
        Ok(devices)
    })
    .unwrap_or_default()
}

pub fn default_output() -> Option<Device> {
    with_com(|| {
        let device = DeviceEnumerator::new()?.get_default_device(Direction::Render)?;
        Ok(Device {
            id: device.get_id()?,
            name: device.get_friendlyname()?,
        })
    })
}

/// A format the device takes at `rate`.
fn find_format(client: &AudioClient, rate: u32) -> Result<(Layout, WaveFormat), Error> {
    for (layout, valid) in LAYOUTS {
        let store = layout.bytes() * 8;
        let format = WaveFormat::new(store, valid, SampleType::Int, rate as usize, CHANNELS, None);
        match client.is_supported_exclusive_with_quirks(&format) {
            Ok(format) => return Ok((layout, format)),
            Err(WasapiError::UnsupportedFormat) => {}
            Err(e) => return Err(e.into()),
        }
    }
    // Nothing at all usually means the rate; it's also what's wrong in practice.
    Err(Error::Rate(rate))
}

pub fn run(
    config: &Config,
    mut render: Render,
    ready: &Ready,
    stop: &AtomicBool,
) -> Result<(), Error> {
    let _com = Com::new()?;
    let rate = config.rate;
    let device = DeviceEnumerator::new()?
        .get_device(&config.device)
        .map_err(|_| Error::NotFound)?;
    let mut client = device.get_iaudioclient()?;
    let (layout, format) = find_format(&client, rate)?;
    let (period, _) = client.get_device_period()?;
    // Polled rather than event-driven: Windows' own USB audio driver stutters with events.
    let mode = |buffer| StreamMode::PollingExclusive {
        period_hns: period,
        buffer_duration_hns: buffer,
    };
    match client.initialize_client(&format, Direction::Render, mode(BUFFER), None) {
        // It says which size would do, for a new client to ask for.
        Err(e) if code(&e) == Some(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED) => {
            let frames = client.get_buffer_size()?;
            let aligned = calculate_period_100ns(frames.into(), rate.into());
            client = device.get_iaudioclient()?;
            client.initialize_client(&format, Direction::Render, mode(aligned), None)?;
        }
        result => result?,
    }
    let frames = client.get_buffer_size()?;
    let latency = Duration::from_secs_f64(f64::from(frames) / f64::from(rate));
    let output = client.get_audiorenderclient()?;
    let mut quantizer = config.quantizer(format.get_validbitspersample());
    let bits = quantizer.bits();

    let mut samples = Vec::new();
    let mut packed = Vec::new();
    let mut fill = |client: &AudioClient| -> Result<(), Error> {
        let free = client.get_available_space_in_frames()? as usize;
        if free > 0 {
            samples.resize(free * CHANNELS, 0.0);
            render(&mut samples);
            layout.pack(&samples, CHANNELS, &mut quantizer, &mut packed);
            output.write_to_device(&packed, None)?;
        }
        Ok(())
    };
    // Full before it starts, or it would start with a gap.
    fill(&client)?;
    client.start_stream()?;
    ready.opened(Opened { bits, latency });
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(latency / 8);
        fill(&client)?;
    }
    let _ = client.stop_stream();
    Ok(())
}
