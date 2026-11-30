//! The Slint UI and its state. Background work (network, decoding) runs on
//! other threads and hands results back via `slint::invoke_from_event_loop`.

mod account;
mod albums;
mod appearance;
mod browse;
mod desktop;
mod eq;
mod history;
mod library;
mod local;
mod lyrics;
mod marks;
mod models;
mod playback;
mod props;
mod radio;
mod settings;
mod smart;
mod trim;
mod visuals;
mod window;

use std::{
    cell::{Cell, RefCell},
    panic::Location,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use hyperplayer::{
    adaptive::{self, Bandwidth, Mode, Monitor},
    api::{Api, types},
    player::Audio,
    settings::Settings,
    tr,
};
use slint::{Timer, TimerMode};

slint::include_modules!();

/// UI-thread state.
pub struct App {
    ui: slint::Weak<AppWindow>,
    api: Api,
    settings: Settings,
    audio: Option<Audio>,
    images: mpsc::Sender<models::ImageJob>,

    album_id: Option<String>,
    album_tracks: Vec<types::Track>,
    /// Bumped per keystroke; only the latest search's results are shown.
    search_seq: u64,
    /// The same for the playlist page's search.
    playlist_search_seq: u64,
    search_tracks: Vec<types::Track>,
    /// Where clearing the search box / closing the queue returns to.
    page_before_search: Page,
    page_before_queue: Page,
    page_before_lyrics: Page,
    page_before_history: Page,
    page_before_albums: Page,
    page_before_settings: Page,
    page_before_favourites: Page,
    albums: albums::AlbumsView,
    appearance: appearance::Appearance,
    visuals: visuals::Visuals,
    playlists: Vec<types::PlaylistSummary>,
    playlist: Option<types::Playlist>,
    /// A smart playlist's rules being edited on its page.
    smart: Option<smart::Editing>,

    /// The server's queue for this device, as last returned.
    queue: Option<types::QueueState>,
    /// Queue requests sent / applied, so a late reply can't overwrite a newer state.
    queue_seq: u64,
    queue_applied: u64,
    /// Where to resume the current track (from the server's saved position).
    resume_at: Duration,
    last_saved: Instant,

    /// True while a stream is being opened (prebuffering).
    loading: bool,
    /// Bumped whenever a new stream is requested; results for older ones are discarded.
    generation: u64,
    session: Option<playback::Session>,
    /// The queue's next track, opened and waiting behind the current one (gapless).
    preload: Option<playback::Preload>,
    /// Which (generation, entry) a preload was started for, so it's attempted once.
    preload_tried: Option<(u64, String)>,
    mode: Mode,
    bandwidth: Bandwidth,
    monitor: Monitor,
    /// Now-playing refreshes done for the current track while enrichment is pending.
    np_polls: u32,
    np_had_banner: bool,
    /// Volume to restore when unmuting.
    unmuted_volume: Option<f32>,
    /// Signed in with a default password: held here until a new one is saved.
    pending: Option<account::Pending>,
    /// Media keys and the desktop's media widget (MPRIS on Linux).
    desktop: Option<desktop::Desktop>,
    /// How much of the current track has really been played, for listening history.
    listening: Option<history::Listening>,
    /// The History page's track lists, for playing and ⋯ menus.
    history_top: Vec<types::Track>,
    history_recent: Vec<types::Track>,
    /// A track's Properties being changed.
    props: Option<props::Editing>,
    /// The Favourites page's tracks, and those left out of the library shuffle (Settings).
    favourites: Vec<types::Track>,
    shuffle_excluded: Vec<types::Track>,
    /// The playing track's lyrics once fetched, and the synced line being sung.
    lyrics: Option<types::Lyrics>,
    lyric_line: Option<usize>,
    /// ReplayGain mode and pre-amplification (dB), from the user's preferences.
    rg_mode: hyperplayer::replaygain::Mode,
    rg_preamp: f32,
    /// The track before the current one, still fading out (a crossfade).
    fading: Option<playback::Session>,
    crossfade: playback::Crossfade,
    /// The signed-in user is an admin: they may change the library (e.g. trim tracks).
    admin: bool,
    trim: trim::Trimming,
    eq: eq::Equalizers,
    /// The Radio page and the station playing, if one is.
    radio: radio::Radio,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// Where the app is borrowed from, while it is.
    static APP_HELD_AT: Cell<Option<&'static Location<'static>>> = const { Cell::new(None) };
}

/// Runs `f` with the app. Must not be called again from inside `f` (directly, or
/// via a Slint callback `f` sets off): that panics, naming both call sites.
#[track_caller]
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    let caller = Location::caller();
    APP.with(|a| {
        let Ok(mut app) = a.try_borrow_mut() else {
            let held = APP_HELD_AT
                .get()
                .map_or("unknown".into(), |l| l.to_string());
            panic!("app borrowed again at {caller} while still in use from {held}");
        };
        let outer = APP_HELD_AT.replace(Some(caller));
        let result = f(app.as_mut().expect("app initialised"));
        APP_HELD_AT.set(outer);
        result
    })
}

/// Runs `work` on a background thread and `done` with its result on the UI thread.
fn background<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    done: impl FnOnce(T) + Send + 'static,
) {
    thread::spawn(move || match work() {
        Ok(value) => {
            let _ = slint::invoke_from_event_loop(move || done(value));
        }
        Err(err) => {
            let msg = format!("{err:#}");
            eprintln!("{msg}");
            let _ = slint::invoke_from_event_loop(move || {
                if !account::handle_error(&err) {
                    with_app(|app| set_status(app, &msg));
                }
            });
        }
    });
}

fn set_status(app: &App, msg: &str) {
    if let Some(ui) = app.ui.upgrade() {
        ui.set_status(msg.into());
    }
}

fn current_entry(app: &App) -> Option<&types::QueueEntry> {
    let q = app.queue.as_ref()?;
    q.entries.get(q.index? as usize)
}

fn current_track(app: &App) -> Option<&types::Track> {
    current_entry(app).map(|e| &e.track)
}

/// The track to mark as playing in lists: the queue's current one, unless a station plays.
fn playing_track(app: &App) -> Option<&types::Track> {
    current_track(app).filter(|_| !radio::is_live(app))
}

fn current_entry_id(app: &App) -> Option<String> {
    current_entry(app).map(|e| e.entry_id.to_string())
}

pub fn mode_from(name: &str) -> Mode {
    match name {
        "original" => Mode::Original,
        "data-saver" => Mode::DataSaver,
        _ => Mode::Auto,
    }
}

pub fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Auto => "auto",
        Mode::Original => "original",
        Mode::DataSaver => "data-saver",
    }
}

/// Switches the streaming quality mode (saved locally and as the user's preference),
/// restarting the stream if it changes what should be playing.
pub fn set_quality_mode(mode: Mode) {
    let switch = with_app(|app| {
        app.mode = mode;
        app.settings.quality = mode_name(app.mode).into();
        app.settings.save();
        let (api, quality) = (app.api.clone(), mode_name(app.mode));
        thread::spawn(move || {
            if let Err(e) = api.set_quality_preference(quality) {
                eprintln!("saving preference: {e:#}");
            }
        });
        playback::update_stream_info(app);
        let s = app.session.as_ref()?;
        let q = adaptive::choose(&s.track, app.mode, app.bandwidth.get());
        (q != s.quality).then(|| (s.track.clone(), q, s.position()))
    });
    if let Some((track, quality, at)) = switch {
        playback::start_stream(track, quality, at, true);
    }
}

pub fn set_replaygain_mode(mode: hyperplayer::replaygain::Mode) {
    with_app(|app| {
        app.rg_mode = mode;
        playback::apply_replaygain(app);
        let (api, mode) = (app.api.clone(), app.rg_mode.name());
        thread::spawn(move || {
            if let Err(e) = api.set_replaygain_preference(mode) {
                eprintln!("saving preference: {e:#}");
            }
        });
    })
}

/// Pre-amplification added to ReplayGain, in dB (applied at once; saved as a preference).
pub fn set_replaygain_preamp(db: f32) {
    with_app(|app| {
        app.rg_preamp = db;
        playback::apply_replaygain(app);
    });
}

pub fn save_replaygain_preamp() {
    let (api, db) = with_app(|app| (app.api.clone(), app.rg_preamp));
    thread::spawn(move || {
        if let Err(e) = api.set_preamp_preference(db) {
            eprintln!("saving preference: {e:#}");
        }
    });
}

/// Shows the player in the language a setting stands for ("" for the system's). Slint's
/// own text switches at once; the text built in Rust is rebuilt for the sidebar, the queue,
/// the now-playing panel and Settings, and elsewhere when next shown.
pub fn apply_language(setting: &str) {
    select_language(setting);
    browse::load_artists();
    library::load_playlists();
    let (track, settings_open) = with_app(|app| {
        library::sync_queue_ui(app);
        playback::update_stream_info(app);
        let settings_open = app
            .ui
            .upgrade()
            .is_some_and(|ui| ui.get_page() == Page::Settings);
        (current_track(app).map(|t| t.id.to_string()), settings_open)
    });
    if let Some(id) = track {
        browse::fetch_now_playing(id);
    }
    if settings_open {
        settings::load();
    }
    radio::relabel();
}

/// Sets the language for both the Slint UI (once it exists) and the text built in Rust.
fn select_language(setting: &str) {
    let code = hyperplayer::i18n::resolve(setting);
    hyperplayer::i18n::set_language(code);
    // English is the text as written, which Slint selects by the empty name.
    if let Err(e) = slint::select_bundled_translation(if code == "en" { "" } else { code }) {
        eprintln!("language {code}: {e}");
    }
}

/// The app's id on the desktop (Wayland app id, desktop entry, Flatpak).
pub const APP_ID: &str = "io.ansaloni.HyperPlayer";

pub fn run() -> anyhow::Result<()> {
    let settings = Settings::load();
    // HP_TITLEBAR=system forces the desktop's title bar for this run. macOS always has
    // its own: its buttons belong on the left, in its style.
    let system_title_bar = cfg!(target_os = "macos")
        || settings.system_title_bar
        || std::env::var("HP_TITLEBAR").is_ok_and(|v| v == "system");
    let server = account::initial_server(&settings.server);
    let token = (!settings.username.is_empty())
        .then(|| hyperplayer::credentials::load(&server, &settings.username))
        .flatten();
    let api = Api::with_token(server.clone(), token.as_deref());
    // The app id must be set before the first window, and needs the backend chosen first.
    slint::BackendSelector::new().select()?;
    // Matches the desktop entry, so the desktop shows our icon and name for the window.
    slint::set_xdg_app_id(APP_ID)?;
    let ui = AppWindow::new()?;
    // After the window: Slint picks the system's language when it's created.
    select_language(&settings.language);

    let audio = match Audio::open() {
        Ok(a) => Some(a),
        Err(err) => {
            eprintln!("audio output unavailable: {err:#}");
            None
        }
    };
    ui.set_volume(settings.volume);
    if let Some(a) = &audio {
        a.set_volume(settings.volume);
        a.set_exclusive(settings.exclusive_output());
    }
    let mode = mode_from(&std::env::var("HP_QUALITY").unwrap_or_else(|_| settings.quality.clone()));

    APP.with(|cell| {
        *cell.borrow_mut() = Some(App {
            ui: ui.as_weak(),
            images: models::spawn_image_worker(),
            api,
            settings,
            audio,
            album_id: None,
            album_tracks: Vec::new(),
            search_seq: 0,
            playlist_search_seq: 0,
            search_tracks: Vec::new(),
            page_before_search: Page::Welcome,
            page_before_queue: Page::Welcome,
            page_before_lyrics: Page::Welcome,
            page_before_history: Page::Welcome,
            page_before_albums: Page::Welcome,
            page_before_settings: Page::Welcome,
            page_before_favourites: Page::Welcome,
            albums: Default::default(),
            appearance: Default::default(),
            visuals: Default::default(),
            listening: None,
            history_top: Vec::new(),
            history_recent: Vec::new(),
            props: None,
            favourites: Vec::new(),
            shuffle_excluded: Vec::new(),
            lyrics: None,
            lyric_line: None,
            playlists: Vec::new(),
            playlist: None,
            smart: None,
            queue: None,
            queue_seq: 0,
            queue_applied: 0,
            resume_at: Duration::ZERO,
            last_saved: Instant::now(),
            loading: false,
            generation: 0,
            session: None,
            preload: None,
            preload_tried: None,
            mode,
            bandwidth: Bandwidth::default(),
            monitor: Monitor::default(),
            np_polls: 0,
            np_had_banner: false,
            unmuted_volume: None,
            pending: None,
            desktop: None,
            rg_mode: hyperplayer::replaygain::Mode::Auto,
            rg_preamp: 0.0,
            fading: None,
            crossfade: playback::Crossfade::default(),
            admin: false,
            trim: trim::Trimming::default(),
            eq: eq::Equalizers::load(),
            radio: radio::Radio::default(),
        })
    });
    ui.set_status(tr!("Connecting to {}…", server).into());
    with_app(|app| playback::update_stream_info(app));

    // Browsing
    ui.on_select_artist(browse::select_artist);
    ui.on_select_album(browse::select_album);
    ui.on_back_to_artist(|| {
        with_app(|app| {
            if let Some(ui) = app.ui.upgrade() {
                ui.set_page(Page::Artist)
            }
        })
    });
    ui.on_search_changed(browse::search_changed);
    ui.on_search_accepted(browse::search_accepted);

    // Starting playback from a list: the server builds the queue.
    ui.on_play_track(|i| {
        if let Some(id) = with_app(|app| app.album_id.clone()) {
            playback::play_from(
                types::TrackSource::Album {
                    id: id.as_str().try_into().expect("album id"),
                },
                i as usize,
                None,
            );
        }
    });
    ui.on_show_history(history::toggle_page);
    ui.on_show_favourites(marks::toggle_page);
    ui.on_play_favourite(marks::play_favourite);
    ui.on_shuffle_favourites(marks::shuffle_favourites);
    ui.on_play_shuffle_excluded(marks::play_excluded);
    ui.on_show_albums(albums::toggle_page);
    ui.on_show_settings(settings::toggle_page);
    ui.on_open_settings(|tab| settings::open(&tab));
    ui.on_toggle_eq(eq::toggle);
    ui.on_show_radio(radio::toggle_page);
    ui.on_radio_search_changed(radio::search_changed);
    ui.on_radio_filter(radio::set_filters);
    ui.on_radio_load_more(radio::load_more);
    ui.on_radio_play(radio::play);
    ui.on_radio_favourite(radio::set_favourite);
    ui.on_radio_add(radio::add_station);
    ui.on_radio_back_to_queue(radio::back_to_queue);
    ui.on_radio_open_homepage(radio::open_homepage);
    settings::init(&ui);
    eq::init(&ui);
    props::init(&ui);
    window::init(&ui, system_title_bar);
    visuals::init(&ui);
    ui.on_albums_sort_by(|key| albums::load(key.to_string()));
    ui.on_albums_columns(albums::set_columns);
    ui.on_albums_visible(albums::visible_rows);
    ui.on_play_history_track(|list, i| {
        let ids = with_app(|app| {
            let tracks = if list == "history-top" {
                &app.history_top
            } else {
                &app.history_recent
            };
            tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>()
        });
        if !ids.is_empty() {
            playback::play_from(
                types::TrackSource::Tracks { track_ids: ids },
                i as usize,
                None,
            );
        }
    });
    ui.on_play_search_track(|i| {
        let ids = with_app(|app| {
            app.search_tracks
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>()
        });
        if !ids.is_empty() {
            playback::play_from(
                types::TrackSource::Tracks { track_ids: ids },
                i as usize,
                None,
            );
        }
    });

    // Transport
    ui.on_toggle(playback::toggle_play);
    ui.on_next(|| playback::next(false));
    ui.on_prev(playback::previous);
    ui.on_toggle_shuffle(playback::toggle_shuffle);
    ui.on_set_shuffle_scope(playback::set_shuffle_scope);
    ui.on_cycle_repeat(playback::cycle_repeat);
    ui.on_seek(|secs| playback::seek_to(Duration::from_secs_f32(secs.max(0.0))));
    ui.on_trim(|kind, at| trim::pick(&kind, at));
    ui.on_trim_offer_answer(|choice| trim::answer(&choice));
    ui.on_cycle_quality_mode(|| set_quality_mode(with_app(|app| app.mode.next())));
    ui.on_cycle_replaygain(|| set_replaygain_mode(with_app(|app| app.rg_mode.next())));
    ui.on_volume_changed(|v| {
        with_app(|app| {
            if let Some(a) = &app.audio {
                a.set_volume(v);
                a.set_muted(false);
            }
            app.unmuted_volume = None;
            app.settings.volume = v;
            desktop::publish_volume(app, v);
        })
    });

    ui.on_shortcut(|name| match name.as_str() {
        "seek-back" => seek_by(-SEEK_STEP),
        "seek-forward" => seek_by(SEEK_STEP),
        "toggle-mute" => toggle_mute(),
        _ => {}
    });

    // Playlists, queue, menus
    ui.on_select_playlist(library::select_playlist);
    ui.on_new_playlist(library::new_playlist);
    ui.on_playlist_add_search(library::playlist_add_search);
    ui.on_playlist_add(library::playlist_add);
    ui.on_smart_set_match(smart::set_match);
    ui.on_smart_rule_field(smart::set_field);
    ui.on_smart_rule_op(smart::set_op);
    ui.on_smart_rule_value(smart::set_value);
    ui.on_smart_rule_value2(smart::set_value2);
    ui.on_smart_remove_rule(smart::remove_rule);
    ui.on_smart_add_rule(smart::add_rule);
    ui.on_smart_set_order(smart::set_order);
    ui.on_smart_set_descending(smart::set_descending);
    ui.on_smart_set_limit(smart::set_limit);
    ui.on_smart_set_min_favourites(smart::set_min_favourites);
    ui.on_smart_apply(smart::apply);
    ui.on_smart_save_copy(smart::save_copy);
    ui.on_play_playlist(library::play_playlist);
    ui.on_shuffle_playlist(library::shuffle_playlist);
    ui.on_rename_playlist(library::rename_playlist);
    ui.on_delete_playlist(library::delete_playlist);
    ui.on_track_action(library::track_action);
    ui.on_album_action(library::album_action);
    ui.on_show_queue(library::show_queue);
    ui.on_show_lyrics(lyrics::toggle_page);
    ui.on_seek_lyric_line(lyrics::seek_to_line);
    ui.on_jump_in_queue(library::jump_in_queue);
    ui.on_clear_queue(library::clear_queue);

    #[cfg(not(windows))]
    {
        let media = desktop::start(None);
        with_app(|app| app.desktop = media);
    }
    // On Windows the controls belong to the window, which exists some time after the event loop starts.
    #[cfg(windows)]
    desktop::start_when_window_exists(0);

    let timer = Timer::default();
    timer.start(
        TimerMode::Repeated,
        Duration::from_millis(250),
        playback::tick,
    );

    ui.on_login_submit(account::submit);
    ui.on_login_check_server(account::check_server);
    ui.on_login_change_password(account::change_password);
    ui.on_login_onboard(account::onboard);
    ui.on_login_skip_onboarding(account::skip_onboarding);
    ui.on_login_trust(account::trust_server);
    ui.on_login_cancel_trust(account::cancel_trust);
    ui.on_login_use_local(local::start);
    ui.on_login_use_server(account::use_server);
    ui.on_login_browse_music_folder(account::browse_music_folder);
    ui.on_login_use_music_folder(account::use_music_folder);
    ui.on_login_back_to_choice(|| account::show_choice(None));
    ui.on_login_back_to_library(account::back_to_library);
    ui.on_sign_out(account::sign_out);
    ui.on_switch_library(account::switch_library);
    account::begin(token.is_some());

    ui.run()?;

    // Quitting: remember where we were (blocking, the event loop is gone).
    let (api, position, settings) = with_app(|app| {
        eq::save(app);
        (
            app.api.clone(),
            app.session.as_ref().map(|s| s.position()),
            app.settings.clone(),
        )
    });
    settings.save();
    if let Some(pos) = position
        && let Err(e) = api.save_position(pos)
    {
        eprintln!("saving position: {e:#}");
    }
    // Release audio, decoding and the media controls now, while their threads still run:
    // left to the thread-local's destructor, Windows has already ended those threads at
    // exit and joining them panics.
    drop(APP.with(|cell| cell.borrow_mut().take()));
    // Last: the queue's position was just saved through it.
    local::stop();
    Ok(())
}

/// Arrow-key seek distance, in seconds.
const SEEK_STEP: f64 = 10.0;

pub(super) fn seek_by(delta: f64) {
    let target = with_app(|app| {
        let s = app.session.as_ref()?;
        let end = s.track.duration_ms as f64 / 1000.0;
        // Stop just short of the end, so seeking forward never skips the track outright.
        Some((s.position().as_secs_f64() + delta).clamp(0.0, (end - 1.0).max(0.0)))
    });
    if let Some(t) = target {
        playback::seek_to(Duration::from_secs_f64(t));
    }
}

/// Sets the volume from outside the slider (desktop media controls).
pub(super) fn set_volume(volume: f32) {
    with_app(|app| {
        // Bit-perfect output has no volume.
        if app.audio.as_ref().is_some_and(|a| a.is_bit_perfect()) {
            return;
        }
        if let Some(ui) = app.ui.upgrade() {
            ui.set_volume(volume);
        }
        if let Some(a) = &app.audio {
            a.set_volume(volume);
            a.set_muted(false);
        }
        app.unmuted_volume = None;
        app.settings.volume = volume;
    });
}

fn toggle_mute() {
    with_app(|app| {
        let Some(ui) = app.ui.upgrade() else { return };
        let volume = match app.unmuted_volume.take() {
            Some(previous) => previous,
            None => {
                app.unmuted_volume = Some(ui.get_volume());
                0.0
            }
        };
        ui.set_volume(volume);
        if let Some(a) = &app.audio {
            a.set_volume(volume);
            a.set_muted(app.unmuted_volume.is_some());
        }
    });
}

/// Once the saved queue has loaded, show its current track in the player (paused).
pub(super) fn restore_now_playing_when_ready() {
    Timer::single_shot(Duration::from_millis(200), || {
        let state = with_app(|app| {
            app.queue.as_ref()?;
            Some(current_track(app).map(|t| (t.id.to_string(), t.duration_ms, app.resume_at)))
        });
        match state {
            None => restore_now_playing_when_ready(), // not loaded yet
            Some(None) => {}
            Some(Some((id, duration_ms, at))) => {
                with_app(|app| {
                    if let Some(ui) = app.ui.upgrade() {
                        ui.set_duration(duration_ms as f32 / 1000.0);
                        ui.set_position(at.as_secs_f32());
                        ui.set_position_text(models::fmt_duration(at.as_millis() as i64).into());
                    }
                });
                browse::fetch_now_playing(id);
            }
        }
    });
}
