//! The equalizer and the effects (Settings → Sound): each output device has its own,
//! which follow what the music plays through. Its state lives in the `EqState` Slint global.

use std::{
    fmt::Write,
    fs, thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use hyperplayer::{
    eq::{
        self, BANDS, Crossfeed, Curve, Kind, MAX_FREQ, MAX_GAIN, MAX_Q, MIN_FREQ, MIN_Q, Sound,
        Store,
    },
    exclusive::{self, Device},
    i18n, tr,
};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{App, AppWindow, EqBand, EqState, Page, with_app};

/// How often to check what the system plays through, while that matters.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// The rate the graph and the automatic pre-amp are shown for.
const RATE: f64 = 48_000.0;
/// The graph's size, in its path's units, and how many points its curve has.
const GRAPH: (f64, f64) = (1000.0, 300.0);
const POINTS: usize = 240;
/// Files to import are far smaller.
const MAX_IMPORT: u64 = 64 * 1024;
const MAX_NAME: usize = 40;

pub struct Equalizers {
    store: Store,
    /// What the system (the normal output) plays through, if that's known.
    system: Option<Device>,
    checked: Option<Instant>,
    checking: bool,
    /// The band being changed below the graph.
    selected: usize,
    /// The device whose equalizer is on screen.
    shown: String,
    unsaved: bool,
}

impl Equalizers {
    pub fn load() -> Self {
        Self {
            store: Store::load(),
            system: None,
            checked: None,
            checking: false,
            selected: 0,
            shown: String::new(),
            unsaved: false,
        }
    }

    fn system_id(&self) -> &str {
        self.system.as_ref().map_or("system", |d| &d.id)
    }
}

/// The device the music plays (or would play) through: its id and name.
fn device(app: &App) -> (String, String) {
    let fell_back = app.audio.as_ref().is_some_and(|a| a.fallback().is_some());
    if let Some(target) = app.settings.exclusive_output().filter(|_| !fell_back) {
        return (target.device, app.settings.output_device_name.clone());
    }
    match &app.eq.system {
        Some(device) => (device.id.clone(), device.name.clone()),
        None => (
            app.eq.system_id().to_owned(),
            tr!("the system's output").into(),
        ),
    }
}

fn current(app: &App) -> Sound {
    app.eq.store.device(&device(app).0)
}

/// The effects on what's playing, to show in the player bar (the equalizer has an icon).
pub fn active_effects(app: &App) -> Vec<&'static str> {
    let mut active = Vec::new();
    if audio_bypasses(app) {
        return active;
    }
    let effects = current(app).effects;
    if effects.crossfeed != Crossfeed::Off {
        active.push(tr!("Crossfeed"));
    }
    if effects.balance != 0.0 {
        active.push(tr!("Balance"));
    }
    active
}

/// Gives the outputs the sound of their devices.
pub fn apply(app: &App) {
    let Some(audio) = &app.audio else { return };
    let store = &app.eq.store;
    let target = app.settings.exclusive_output();
    let exclusive = target.map(|t| store.device(&t.device)).unwrap_or_default();
    audio.set_sounds(&store.device(app.eq.system_id()), &exclusive);
}

/// From the playback tick: follows changes of the system's output device (only while
/// the sound depends on it), and of the device in use.
pub fn watch(app: &mut App, ui: &AppWindow) {
    let on_screen =
        ui.get_page() == Page::Settings && ui.global::<super::SettingsState>().get_tab() == "sound";
    let audio = app.audio.as_ref();
    // With its device taken, the system's output is another one for the time being.
    let exclusive = audio.is_some_and(|a| a.exclusive_bits().is_some());
    let playing = audio.is_some_and(|a| !a.is_paused());
    let matters = !exclusive && (on_screen || (playing && app.eq.store.any_on()));
    let due = app.eq.checked.is_none_or(|at| at.elapsed() > CHECK_EVERY);
    // Once at the start too, so it's known before anything plays.
    if due && !app.eq.checking && (matters || app.eq.checked.is_none()) {
        app.eq.checking = true;
        thread::spawn(|| {
            let system = exclusive::default_output();
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| {
                    app.eq.checking = false;
                    app.eq.checked = Some(Instant::now());
                    // It may have been taken in the meantime.
                    let taken = app.audio.as_ref().and_then(|a| a.exclusive_bits());
                    if taken.is_none() && app.eq.system != system {
                        app.eq.system = system;
                        apply(app);
                        show(app);
                    }
                })
            });
        });
    }
    // Not only on screen: the player bar shows whether it's on.
    if app.eq.shown != device(app).0 {
        show(app);
    }
    let bypassed = audio_bypasses(app);
    ui.global::<EqState>().set_bypassed(bypassed);
    let fell_back = app.audio.as_ref().is_none_or(|a| a.fallback().is_some());
    let exclusive = app.settings.exclusive_output().is_some();
    ui.global::<super::SettingsState>()
        .set_output_active(exclusive && !fell_back);
}

fn audio_bypasses(app: &App) -> bool {
    app.audio.as_ref().is_some_and(|a| a.is_bit_perfect())
}

// ------------------------------------------------------------------- scales

/// `value`'s place between `min` and `max`, from 0 to 1, on a logarithmic scale.
fn place(value: f64, min: f64, max: f64) -> f64 {
    (value / min).ln() / (max / min).ln()
}

fn value_at(place: f64, min: f64, max: f64) -> f64 {
    min * (max / min).powf(place.clamp(0.0, 1.0))
}

/// A gain's height in the graph, from 0 (the top) to 1.
fn height(gain: f64) -> f64 {
    (MAX_GAIN - gain.clamp(-MAX_GAIN, MAX_GAIN)) / (2.0 * MAX_GAIN)
}

/// Frequencies in steps too small to hear, that read well.
fn round_freq(freq: f64) -> f64 {
    let step = match freq {
        f if f < 200.0 => 1.0,
        f if f < 1000.0 => 5.0,
        f if f < 5000.0 => 10.0,
        _ => 50.0,
    };
    ((freq / step).round() * step).clamp(MIN_FREQ, MAX_FREQ)
}

fn round_to(value: f64, step: f64, min: f64, max: f64) -> f64 {
    // Divided, not multiplied by the step: 0.3 rather than 0.30000000000000004.
    let per = (1.0 / step).round();
    // + 0.0: never -0.
    ((value * per).round() / per).clamp(min, max) + 0.0
}

fn round_gain(gain: f64) -> f64 {
    round_to(gain, 0.1, -MAX_GAIN, MAX_GAIN)
}

fn round_q(q: f64) -> f64 {
    round_to(q, 0.01, MIN_Q, MAX_Q)
}

fn freq_text(freq: f64) -> String {
    if freq < 1000.0 {
        format!("{} Hz", (freq * 10.0).round() / 10.0)
    } else {
        format!("{} kHz", (freq / 10.0).round() / 100.0)
    }
}

fn gain_text(gain: f64) -> String {
    let sign = if gain > 0.0 { "+" } else { "" };
    format!("{sign}{:.1} dB", round_to(gain, 0.1, -99.0, 99.0))
}

/// A balance from the slider's -100 to 100, with a middle that's easy to find.
fn balance_at(percent: f64) -> f64 {
    let percent = if percent.abs() < 3.0 { 0.0 } else { percent };
    round_to(percent / 100.0, 0.01, -1.0, 1.0)
}

fn balance_text(balance: f64) -> String {
    let percent = (balance.abs() * 100.0).round();
    if balance < 0.0 {
        tr!("{}% left", percent)
    } else if balance > 0.0 {
        tr!("{}% right", percent)
    } else {
        tr!("Centre").into()
    }
}

// -------------------------------------------------------------------- state

fn preset_list(store: &Store) -> Vec<(String, Curve)> {
    let own = store.presets.iter().map(|(name, c)| (name.clone(), *c));
    eq::presets()
        .into_iter()
        .map(|(name, curve)| (i18n::tr(name).to_owned(), curve))
        .chain(own)
        .collect()
}

/// The response as a path in the graph.
fn path(curve: &Curve) -> String {
    let at = |i: usize| i as f64 / (POINTS - 1) as f64;
    let freqs = (0..POINTS).map(|i| value_at(at(i), MIN_FREQ, MAX_FREQ));
    let mut commands = String::new();
    for (i, gain) in curve.response(RATE, freqs).into_iter().enumerate() {
        let command = if i == 0 { 'M' } else { 'L' };
        let (x, y) = (at(i) * GRAPH.0, height(gain) * GRAPH.1);
        let _ = write!(commands, "{command} {x:.1} {y:.1} ");
    }
    commands
}

/// Shows the equalizer of the device in use.
pub fn show(app: &mut App) {
    let Some(ui) = app.ui.upgrade() else { return };
    let s = ui.global::<EqState>();
    let (id, name) = device(app);
    let sound = app.eq.store.device(&id);
    let curve = &sound.curve;
    s.set_device(name.into());
    s.set_bypassed(audio_bypasses(app));
    s.set_on(sound.eq_on);
    let bands: Vec<EqBand> = curve
        .bands
        .iter()
        .map(|b| EqBand {
            on: b.on,
            freq: freq_text(b.freq).into(),
            gain: if b.kind.has_gain() {
                gain_text(b.gain).into()
            } else {
                "–".into()
            },
            x: place(b.freq, MIN_FREQ, MAX_FREQ) as f32,
            y: height(if b.kind.has_gain() { b.gain } else { 0.0 }) as f32,
        })
        .collect();
    s.set_bands(ModelRc::new(VecModel::from(bands)));
    s.set_response(path(curve).into());

    let band = &curve.bands[app.eq.selected];
    s.set_selected(app.eq.selected as i32);
    s.set_band_on(band.on);
    let kind = Kind::ALL.iter().position(|&k| k == band.kind);
    s.set_kind(kind.map_or(-1, |i| i as i32));
    s.set_has_gain(band.kind.has_gain());
    s.set_freq(place(band.freq, MIN_FREQ, MAX_FREQ) as f32);
    s.set_gain(band.gain as f32);
    s.set_q(place(band.q, MIN_Q, MAX_Q) as f32);
    s.set_q_text(format!("{:.2}", band.q).into());

    let preamp = curve.preamp_at(RATE);
    s.set_auto_preamp(curve.preamp.is_none());
    s.set_preamp(preamp as f32);
    s.set_preamp_text(gain_text(preamp).into());

    let effects = &sound.effects;
    let crossfeed = Crossfeed::ALL.iter().find(|(_, c)| *c == effects.crossfeed);
    s.set_crossfeed(crossfeed.map_or("off", |&(key, _)| key).into());
    s.set_balance((effects.balance * 100.0) as f32);
    s.set_balance_text(balance_text(effects.balance).into());

    let presets = preset_list(&app.eq.store);
    let index = presets.iter().position(|(_, preset)| preset == curve);
    s.set_own_preset(index.is_some_and(|i| i >= eq::presets().len()));
    let names: Vec<SharedString> = presets.into_iter().map(|(name, _)| name.into()).collect();
    s.set_presets(ModelRc::new(VecModel::from(names)));
    s.set_preset(index.map_or(-1, |i| i as i32));
    app.eq.shown = id;
}

/// Changes the equalizer of the device in use; `change` gets the selected band's index
/// too. It's heard at once, and saved unless more is to come (`save` is called then).
fn edit(keep: bool, change: impl FnOnce(&mut Sound, usize)) {
    with_app(|app| {
        let id = device(app).0;
        let mut equalizer = app.eq.store.device(&id);
        change(&mut equalizer, app.eq.selected);
        app.eq.store.devices.insert(id, equalizer);
        app.eq.unsaved = true;
        if keep {
            save(app);
        }
        apply(app);
        show(app);
        super::playback::update_stream_info(app);
    });
    message("", false);
}

/// Saves what's changed since the last time (while dragging, or with the keyboard).
pub fn save(app: &mut App) {
    if std::mem::take(&mut app.eq.unsaved) {
        app.eq.store.save();
    }
}

fn message(text: &str, error: bool) {
    if let Some(ui) = with_app(|app| app.ui.upgrade()) {
        let s = ui.global::<EqState>();
        s.set_message(text.into());
        s.set_error(error);
    }
}

// ------------------------------------------------------------------ actions

/// Connects the page's actions; called once at startup.
pub fn init(ui: &AppWindow) {
    // What's saved, before anything plays; `watch` then follows the system's device.
    with_app(|app| apply(app));
    let s = ui.global::<EqState>();
    s.on_set_on(|on| edit(true, |e, _| e.eq_on = on));
    s.on_select(|i| select(usize::try_from(i).unwrap_or(0)));
    s.on_press(|x, y| press(x.into(), y.into()));
    s.on_drag(|x, y| drag(x.into(), y.into()));
    s.on_release(|| with_app(save));
    s.on_set_band_on(|on| edit(true, |e, i| e.curve.bands[i].on = on));
    s.on_set_kind(|kind| {
        let kind = usize::try_from(kind).ok().and_then(|k| Kind::ALL.get(k));
        if let Some(&kind) = kind {
            edit(true, |e, i| e.curve.bands[i].kind = kind);
        }
    });
    s.on_set_freq(|at| {
        edit(false, |e, i| {
            e.curve.bands[i].freq = round_freq(value_at(at.into(), MIN_FREQ, MAX_FREQ));
        })
    });
    s.on_set_gain(|gain| {
        edit(false, |e, i| {
            e.curve.bands[i].gain = round_gain(gain.into())
        })
    });
    s.on_set_q(|at| {
        edit(false, |e, i| {
            e.curve.bands[i].q = round_q(value_at(at.into(), MIN_Q, MAX_Q));
        })
    });
    s.on_nudge(|what, by| nudge(&what, by.into()));
    s.on_set_auto_preamp(|auto| {
        edit(true, |e, _| {
            // From where it was, so switching it off changes nothing.
            let now = round_gain(e.curve.preamp_at(RATE));
            e.curve.preamp = (!auto).then_some(now);
        })
    });
    s.on_set_preamp(|gain| edit(false, |e, _| e.curve.preamp = Some(round_gain(gain.into()))));
    s.on_set_crossfeed(|key| {
        let crossfeed = Crossfeed::ALL.iter().find(|(k, _)| *k == key.as_str());
        if let Some(&(_, crossfeed)) = crossfeed {
            edit(true, |e, _| e.effects.crossfeed = crossfeed);
        }
    });
    s.on_set_balance(|percent| {
        edit(false, |e, _| e.effects.balance = balance_at(percent.into()));
    });
    s.on_save(|| with_app(save));
    s.on_load_preset(|i| {
        let preset = with_app(|app| {
            let presets = preset_list(&app.eq.store);
            presets
                .get(usize::try_from(i).ok()?)
                .map(|(_, curve)| *curve)
        });
        if let Some(curve) = preset {
            edit(true, |e, _| e.curve = curve);
        }
    });
    s.on_save_preset(|name| save_preset(name.trim()));
    s.on_delete_preset(delete_preset);
    s.on_import(import);
}

/// The player bar's button: the equalizer of the device in use on or off.
pub fn toggle() {
    edit(true, |e, _| e.eq_on = !e.eq_on);
}

fn select(band: usize) {
    with_app(|app| {
        app.eq.selected = band.min(BANDS - 1);
        show(app);
    });
}

/// Selects the band nearest to a place in the graph (0 to 1 both ways).
fn press(x: f64, y: f64) {
    let nearest = with_app(|app| {
        let distance = |band: &eq::Band| {
            let gain = if band.kind.has_gain() { band.gain } else { 0.0 };
            let dx = (place(band.freq, MIN_FREQ, MAX_FREQ) - x) * GRAPH.0;
            let dy = (height(gain) - y) * GRAPH.1;
            dx.hypot(dy)
        };
        let bands = current(app).curve.bands;
        (0..BANDS).min_by(|&a, &b| distance(&bands[a]).total_cmp(&distance(&bands[b])))
    });
    select(nearest.unwrap_or(0));
}

/// Moves the selected band there.
fn drag(x: f64, y: f64) {
    edit(false, |e, i| {
        let band = &mut e.curve.bands[i];
        band.freq = round_freq(value_at(x, MIN_FREQ, MAX_FREQ));
        if band.kind.has_gain() {
            band.gain = round_gain(MAX_GAIN - y.clamp(0.0, 1.0) * 2.0 * MAX_GAIN);
        }
    });
}

/// The smallest change up (`by` 1) or down (-1).
fn nudge(what: &str, by: f64) {
    edit(true, |e, i| {
        let band = &mut e.curve.bands[i];
        match what {
            "freq" => {
                let step = if band.freq < 1000.0 { 1.0 } else { 10.0 };
                band.freq = (band.freq + by * step).clamp(MIN_FREQ, MAX_FREQ);
            }
            "gain" => band.gain = round_gain(band.gain + by * 0.1),
            "q" => band.q = round_q(band.q + by * 0.01),
            _ => {}
        }
    });
}

fn save_preset(name: &str) {
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return message(
            &tr!("A preset's name has 1 to {} characters.", MAX_NAME),
            true,
        );
    }
    let mut built_in = eq::presets().into_iter();
    if built_in.any(|(preset, _)| name == i18n::tr(preset) || name == preset) {
        return message(tr!("There's already a preset with that name."), true);
    }
    with_app(|app| {
        let curve = current(app).curve;
        app.eq.store.presets.insert(name.to_owned(), curve);
        app.eq.store.save();
        show(app);
        if let Some(ui) = app.ui.upgrade() {
            ui.global::<EqState>().set_preset_name("".into());
        }
    });
    message(&tr!("Saved as “{}”.", name), false);
}

/// Deletes the user's preset that's in use; the equalizer stays as it is.
fn delete_preset() {
    with_app(|app| {
        let curve = current(app).curve;
        let presets = &mut app.eq.store.presets;
        let found = presets.iter().find(|(_, preset)| **preset == curve);
        if let Some(name) = found.map(|(name, _)| name.clone()) {
            presets.remove(&name);
            app.eq.store.save();
            show(app);
        }
    });
    message("", false);
}

/// Asks for a file with the system's dialog, and uses its equalizer.
fn import() {
    let title = tr!("Import an equalizer");
    let ask = move || {
        let path = rfd::FileDialog::new()
            .set_title(title)
            .add_filter("Equalizer APO, AutoEq", &["txt"])
            .pick_file()?;
        let read = || -> Result<Curve> {
            let size = fs::metadata(&path)?.len();
            anyhow::ensure!(size <= MAX_IMPORT, tr!("It's too big."));
            Curve::parse(&fs::read_to_string(&path)?)
        };
        Some(read())
    };
    let done = |imported: Option<Result<Curve>>| match imported {
        None => {}
        Some(Ok(curve)) => {
            edit(true, |e, _| {
                e.curve = curve;
                e.eq_on = true;
            });
            message(tr!("Imported."), false);
        }
        Some(Err(e)) => message(&tr!("Not imported. {}", format!("{e:#}")), true),
    };
    // As in `local::pick_folder`.
    if cfg!(target_os = "macos") {
        done(ask());
    } else {
        thread::spawn(move || {
            let imported = ask();
            let _ = slint::invoke_from_event_loop(move || done(imported));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_go_both_ways() {
        for freq in [MIN_FREQ, 105.0, 1000.0, MAX_FREQ] {
            let at = place(freq, MIN_FREQ, MAX_FREQ);
            assert!((0.0..=1.0).contains(&at));
            assert_eq!(round_freq(value_at(at, MIN_FREQ, MAX_FREQ)), freq);
        }
        assert_eq!(value_at(7.0, MIN_FREQ, MAX_FREQ).round(), MAX_FREQ);
        assert_eq!(
            (height(MAX_GAIN), height(0.0), height(-99.0)),
            (0.0, 0.5, 1.0)
        );
    }

    #[test]
    fn values_read_well() {
        assert_eq!(freq_text(105.0), "105 Hz");
        assert_eq!(freq_text(2345.6), "2.35 kHz");
        assert_eq!(gain_text(3.0), "+3.0 dB");
        assert_eq!(gain_text(-0.01), "0.0 dB");
        assert_eq!(round_gain(0.1 + 0.2), 0.3);
        assert_eq!(round_q(0.0), MIN_Q);
        assert_eq!((balance_at(-2.9), balance_at(25.4)), (0.0, 0.25));
        assert_eq!(balance_text(balance_at(0.0)), "Centre");
        assert_eq!(balance_text(balance_at(-100.0)), "100% left");
    }

    #[test]
    fn the_graph_shows_the_whole_range() {
        let flat = path(&Curve::default());
        assert!(flat.starts_with("M 0.0 150.0 L "), "{flat}");
        assert!(flat.trim_end().ends_with("L 1000.0 150.0"), "{flat}");
        assert_eq!(flat.matches('L').count(), POINTS - 1);
    }
}
