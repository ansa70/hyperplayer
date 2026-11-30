//! The Settings page: playback preferences, the account (profile, password,
//! devices), scrobbling, and for admins the server's library and users.
//! Its state lives in the `SettingsState` Slint global.

use std::{
    cell::{Cell, RefCell},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, Utc};
use hyperplayer::{
    api::{Api, ServerError, Unauthorized, types},
    exclusive, replaygain, tr, trn,
    trust::{self, UntrustedCertificate},
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};

use super::{
    App, AppWindow, DeviceItem, FolderItem, Page, SettingsState, SourceItem, UserItem, background,
    with_app,
};

/// Connects the page's actions; called once at startup.
pub fn init(ui: &AppWindow) {
    let s = ui.global::<SettingsState>();
    s.on_set_quality(|key| super::set_quality_mode(super::mode_from(&key)));
    s.on_set_replaygain(|key| super::set_replaygain_mode(replaygain::Mode::from_name(&key)));
    s.on_preamp_changed(super::set_replaygain_preamp);
    s.on_preamp_released(|db| {
        super::set_replaygain_preamp(db);
        super::save_replaygain_preamp();
    });
    s.on_crossfade_changed(|secs| set_crossfade(|c| c.seconds = secs.max(0) as u32, None));
    s.on_crossfade_released(|secs| {
        let secs = secs.clamp(0, 12);
        set_crossfade(
            |c| c.seconds = secs as u32,
            Some(serde_json::json!({ "crossfade": secs })),
        )
    });
    s.on_set_crossfade_on_skip(|on| {
        set_crossfade(
            |c| c.on_skip = on,
            Some(serde_json::json!({ "crossfadeOnSkip": on })),
        )
    });
    s.on_set_crossfade_albums(|on| {
        set_crossfade(
            |c| c.albums = on,
            Some(serde_json::json!({ "crossfadeAlbums": on })),
        )
    });
    s.on_set_output_mode(|mode| set_output_mode(&mode));
    s.on_set_output_device(|i| {
        let device = OUTPUTS.with_borrow(|o| o.get(usize::try_from(i).ok()?).cloned());
        if let Some(device) = device {
            choose_output(device);
        }
    });
    s.on_set_accent(|key| super::appearance::update(serde_json::json!({ "accent": key.as_str() })));
    s.on_set_cover_background(|on| {
        super::appearance::update(serde_json::json!({ "coverBackground": on }))
    });
    s.on_set_visualizer(|on| super::appearance::update(serde_json::json!({ "visualizer": on })));
    s.on_set_system_title_bar(|on| {
        with_app(|app| {
            app.settings.system_title_bar = on;
            app.settings.save();
        });
        state(|s| s.set_system_title_bar(on));
    });
    s.on_set_language(|language| {
        with_app(|app| {
            app.settings.language = language.to_string();
            app.settings.save();
        });
        state(|s| s.set_language(language.clone()));
        super::apply_language(&language);
    });
    s.on_save_name(save_name);
    s.on_change_password(change_password);
    s.on_revoke_device(revoke_device);
    s.on_lb_connect(connect_listenbrainz);
    s.on_lb_disconnect(disconnect_listenbrainz);
    s.on_fm_connect(connect_lastfm);
    s.on_fm_open(|url| open_in_browser(&url));
    s.on_fm_cancel(|| {
        LASTFM_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        state(|s| s.set_fm_waiting(false));
    });
    s.on_fm_disconnect(disconnect_lastfm);
    s.on_rescan(rescan);
    s.on_cancel_scan(|| {
        let api = with_app(|app| app.api.clone());
        background(
            move || api.cancel_library_scan(),
            |library| state(|s| show_library(&s, &library)),
        );
    });
    s.on_add_folder(add_folder);
    s.on_browse_folder(|| {
        super::local::pick_folder(tr!("Add a music folder"), |picked| {
            if let Some(path) = picked {
                let mut paths = folder_paths();
                if !paths.contains(&path) {
                    paths.push(path);
                    set_folders(paths, tr!("Folder added; scanning it now."));
                }
            }
        })
    });
    s.on_remove_folder(|path| {
        let paths = folder_paths()
            .into_iter()
            .filter(|p| *p != path.as_str())
            .collect();
        set_folders(paths, tr!("Folder removed; rescanning."));
    });
    s.on_switch_library(super::account::switch_library);
    s.on_add_source(|| add_source(false));
    s.on_trust_source(|| add_source(true));
    s.on_cancel_trust_source(|| {
        state(|s| s.set_source_fingerprint("".into()));
        sources_message(tr!("Not added: its certificate isn't trusted."), true);
    });
    s.on_remove_source(|id| {
        let api = with_app(|app| app.api.clone());
        background(
            move || api.remove_source(&id),
            |library| {
                state(|s| show_library(&s, &library));
                sources_message(
                    tr!("Server removed; its music is out of the library."),
                    false,
                );
            },
        );
    });
    s.on_import_source_playlists(|id| {
        let api = with_app(|app| app.api.clone());
        sources_message(tr!("Copying its playlists…"), false);
        background(
            move || api.import_source_playlists(&id),
            |library| {
                state(|s| show_library(&s, &library));
                super::library::load_playlists();
                sources_message(tr!("Playlists copied from the server."), false);
            },
        );
    });
    s.on_set_admin(|id, admin| {
        update_user(id, serde_json::json!({ "admin": admin }), tr!("Saved."))
    });
    s.on_reset_password(|id, password| {
        if password.chars().count() < 8 {
            return users_message(tr!("A password needs at least 8 characters."), true);
        }
        update_user(
            id,
            serde_json::json!({ "password": password.as_str() }),
            tr!("Temporary password set: they're signed out, and choose their own at the next sign-in."),
        )
    });
    s.on_delete_user(delete_user);
    s.on_create_user(create_user);
}

/// Mirrors the playback preferences (also changed from the transport bar).
pub fn show_preferences(app: &App, ui: &AppWindow) {
    let s = ui.global::<SettingsState>();
    s.set_quality(super::mode_name(app.mode).into());
    s.set_replaygain(app.rg_mode.name().into());
    s.set_preamp(app.rg_preamp);
    s.set_crossfade(app.crossfade.seconds as i32);
    s.set_crossfade_on_skip(app.crossfade.on_skip);
    s.set_crossfade_albums(app.crossfade.albums);
    s.set_output_mode(app.settings.output_mode.clone().into());
    let audio = app.audio.as_ref();
    let (text, failed) = if let Some(bits) = audio.and_then(|a| a.exclusive_bits()) {
        let khz = f64::from(audio.and_then(|a| a.rate()).unwrap_or(0)) / 1000.0;
        (tr!("Playing at {} kHz, up to {} bits.", khz, bits), false)
    } else if app.settings.output_mode == "normal" {
        (String::new(), false)
    } else if app.settings.output_device.is_empty() {
        (tr!("Choose the device to play through.").into(), false)
    } else if let Some(why) = audio.and_then(|a| a.fallback()) {
        let why = why.to_string();
        (tr!("Using the normal output instead: {}.", why), true)
    } else {
        (String::new(), false)
    };
    s.set_output_status(text.into());
    s.set_output_failed(failed);
}

// ---------------------------------------------------------------- output

thread_local! {
    /// The devices in the list, in its order.
    static OUTPUTS: RefCell<Vec<exclusive::Device>> = const { RefCell::new(Vec::new()) };
}

/// Changes the output mode. The first time one needs a device, it's the system's current
/// one, when that's known.
fn set_output_mode(mode: &str) {
    let (changed, normal, choose) = with_app(|app| {
        let changed = app.settings.output_mode != mode;
        app.settings.output_mode = mode.into();
        app.settings.save();
        let normal = mode == "normal";
        let choose = !normal && app.settings.output_device.is_empty();
        (changed, normal, choose)
    });
    // Until there's a device, the normal output plays on (choosing one applies it).
    if changed && !choose {
        apply_output();
    } else {
        with_app(|app| {
            if let Some(ui) = app.ui.upgrade() {
                show_preferences(app, &ui);
            }
        });
    }
    if !normal {
        load_outputs(choose);
    }
}

fn choose_output(device: exclusive::Device) {
    let changed = with_app(|app| {
        let changed = app.settings.output_device != device.id;
        app.settings.output_device = device.id;
        app.settings.output_device_name = device.name;
        app.settings.save();
        changed
    });
    if changed {
        apply_output();
    }
}

/// Plays through the output the settings say, from now on.
fn apply_output() {
    // By what's chosen, not by what still plays: never into full level unasked.
    let pause = with_app(|app| {
        let output = app.settings.exclusive_output();
        let pause = output.as_ref().is_some_and(|o| o.bit_perfect);
        if let Some(a) = &app.audio {
            a.set_exclusive(output);
        }
        // Before anything plays through it.
        super::eq::apply(app);
        pause
    });
    super::playback::restart_output(pause);
    with_app(|app| {
        if let Some(ui) = app.ui.upgrade() {
            show_preferences(app, &ui);
        }
    });
}

/// Lists the connected devices; with `choose`, also picks the system's current one.
fn load_outputs(choose: bool) {
    background(
        move || {
            let devices = exclusive::devices();
            let default = choose.then(|| exclusive::default_device(&devices));
            Ok((devices, default.flatten()))
        },
        |(mut devices, default)| {
            // Unless one was, or the normal output, in the meantime.
            let unset = with_app(|app| {
                app.settings.output_mode != "normal" && app.settings.output_device.is_empty()
            });
            if let Some(device) = default.filter(|_| unset) {
                choose_output(device);
            }
            let (id, name) = with_app(|app| {
                let s = &app.settings;
                (s.output_device.clone(), s.output_device_name.clone())
            });
            let mut names: Vec<SharedString> =
                devices.iter().map(|d| d.name.as_str().into()).collect();
            let mut current = devices.iter().position(|d| d.id == id);
            if current.is_none() && !id.is_empty() {
                current = Some(devices.len());
                names.push(tr!("{} (not connected)", name).into());
                devices.push(exclusive::Device { id, name });
            }
            OUTPUTS.set(devices);
            state(|s| {
                s.set_output_devices(ModelRc::new(VecModel::from(names)));
                s.set_output_device(current.map_or(-1, |i| i as i32));
            });
            with_app(|app| {
                if let Some(ui) = app.ui.upgrade() {
                    show_preferences(app, &ui);
                }
            });
        },
    );
}

/// Changes the crossfade settings, and saves `change` to the account's preferences.
fn set_crossfade(
    f: impl FnOnce(&mut super::playback::Crossfade),
    change: Option<serde_json::Value>,
) {
    let api = with_app(|app| {
        f(&mut app.crossfade);
        if let Some(ui) = app.ui.upgrade() {
            show_preferences(app, &ui);
        }
        app.api.clone()
    });
    if let Some(change) = change {
        std::thread::spawn(move || {
            if let Err(e) = api.update_preferences(change) {
                eprintln!("saving preference: {e:#}");
            }
        });
    }
}

fn state(f: impl FnOnce(SettingsState)) {
    if let Some(ui) = with_app(|app| app.ui.upgrade()) {
        f(ui.global::<SettingsState>());
    }
}

/// Opens the page on `tab`, or switches to it there.
pub fn open(tab: &str) {
    let page = with_app(|app| app.ui.upgrade().map(|ui| ui.get_page()));
    if page != Some(Page::Settings) {
        toggle_page();
    }
    state(|s| s.set_tab(tab.into()));
}

pub fn toggle_page() {
    let open = with_app(|app| {
        let ui = app.ui.upgrade()?;
        if ui.get_page() == Page::Settings {
            ui.set_page(app.page_before_settings);
            return None;
        }
        app.page_before_settings = ui.get_page();
        ui.set_page(Page::Settings);
        show_preferences(app, &ui);
        ui.global::<SettingsState>()
            .set_system_title_bar(app.settings.system_title_bar);
        ui.global::<SettingsState>()
            .set_language(app.settings.language.clone().into());
        Some(())
    });
    if open.is_some() {
        load();
    }
}

pub fn load() {
    // Outcomes of earlier actions (perhaps by another account) are stale now.
    users_message("", false);
    state(|s| s.set_folders_message("".into()));
    super::marks::load_excluded();
    load_outputs(false);
    sources_message("", false);
    let api = with_app(|app| app.api.clone());
    background(
        move || {
            let server = api.auth_status()?.server_version;
            Ok((api.me()?, api.devices()?, api.scrobbling()?, server))
        },
        |(me, devices, scrobbling, server)| {
            state(|s| {
                s.set_versions(
                    tr!(
                        "HyperPlayer {} · server {}",
                        env!("CARGO_PKG_VERSION"),
                        server
                    )
                    .into(),
                );
                s.set_is_admin(me.user.admin);
                s.set_full_name(me.user.full_name.clone().unwrap_or_default().into());
                s.set_name_message("".into());
                show_devices(&s, &devices);
                show_scrobbling(&s, &scrobbling);
            });
            load_library();
            if me.user.admin {
                load_users(me.user.id.to_string());
            }
        },
    );
}

// ----------------------------------------------------------------- account

fn show_devices(s: &SettingsState, devices: &[types::Device]) {
    let items: Vec<DeviceItem> = devices
        .iter()
        .map(|d| DeviceItem {
            id: d.id.to_string().into(),
            name: d.name.clone().into(),
            detail: tr!(
                "Last used {} · signed in {}",
                when(d.last_seen_at),
                when(d.created_at)
            )
            .into(),
            current: d.current,
        })
        .collect();
    s.set_devices(ModelRc::new(VecModel::from(items)));
}

fn when(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local)
        .format(tr!("%-d %b %Y, %H:%M"))
        .to_string()
}

fn save_name() {
    let (api, name) = with_app(|app| {
        let name = app
            .ui
            .upgrade()
            .map(|ui| {
                ui.global::<SettingsState>()
                    .get_full_name()
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        (app.api.clone(), name)
    });
    background(
        move || api.update_me((!name.is_empty()).then_some(name.as_str())),
        |_| state(|s| s.set_name_message(tr!("Saved.").into())),
    );
}

fn change_password() {
    let Some((current, new, confirm)) = with_app(|app| {
        let ui = app.ui.upgrade()?;
        let s = ui.global::<SettingsState>();
        Some((s.get_pw_current(), s.get_pw_new(), s.get_pw_confirm()))
    }) else {
        return;
    };
    let fail = |msg: &str| {
        state(|s| {
            s.set_pw_message(msg.into());
            s.set_pw_error(true);
        })
    };
    if new.chars().count() < 8 {
        return fail(tr!("The new password needs at least 8 characters."));
    }
    if new != confirm {
        return fail(tr!("The new passwords don't match."));
    }
    let api = with_app(|app| app.api.clone());
    thread::spawn(move || {
        let result = api
            .change_password(&current, &new)
            .and_then(|_| api.devices());
        let _ = slint::invoke_from_event_loop(move || {
            state(|s| match result {
                Ok(devices) => {
                    s.set_pw_current("".into());
                    s.set_pw_new("".into());
                    s.set_pw_confirm("".into());
                    s.set_pw_message(
                        tr!("Password changed; your other devices were signed out.").into(),
                    );
                    s.set_pw_error(false);
                    show_devices(&s, &devices);
                }
                Err(e) => {
                    s.set_pw_message(format!("{e:#}").into());
                    s.set_pw_error(true);
                }
            })
        });
    });
}

fn revoke_device(id: SharedString) {
    let api = with_app(|app| app.api.clone());
    background(
        move || {
            api.revoke_device(&id)?;
            api.devices()
        },
        |devices| state(|s| show_devices(&s, &devices)),
    );
}

// -------------------------------------------------------------- scrobbling

fn show_scrobbling(s: &SettingsState, settings: &types::ScrobbleSettings) {
    let lb = &settings.listenbrainz;
    s.set_lb_connected(lb.connected);
    s.set_lb_username(lb.username.clone().unwrap_or_default().into());
    s.set_lb_status(account_status(lb).into());
    s.set_lb_failing(lb.last_error.is_some());
    let fm = &settings.lastfm;
    s.set_fm_available(fm.available);
    s.set_fm_connected(fm.connected);
    s.set_fm_username(fm.username.clone().unwrap_or_default().into());
    s.set_fm_status(account_status(fm).into());
    s.set_fm_failing(fm.last_error.is_some());
}

fn account_status(account: &types::ScrobbleAccount) -> String {
    match (&account.last_error, account.pending) {
        (Some(e), _) => e.clone(),
        (None, 0) => tr!("Your listens are sent as you play.").into(),
        (None, n) => trn!(
            "{n} listen waiting to be sent.",
            "{n} listens waiting to be sent.",
            n
        ),
    }
}

/// Connects (or reconnects) ListenBrainz with the pasted token.
fn connect_listenbrainz(token: SharedString) {
    let token = token.trim().to_string();
    if token.is_empty() {
        return;
    }
    state(|s| {
        s.set_lb_busy(true);
        s.set_lb_error("".into());
    });
    let api = with_app(|app| app.api.clone());
    // Not `background`: a refused token is shown on the page, not in the status line.
    thread::spawn(move || {
        let result = api.connect_listenbrainz(&token);
        let _ = slint::invoke_from_event_loop(move || {
            state(|s| {
                s.set_lb_busy(false);
                match result {
                    Ok(settings) => {
                        s.set_lb_token("".into());
                        show_scrobbling(&s, &settings);
                    }
                    Err(e) => s.set_lb_error(format!("{e:#}").into()),
                }
            })
        });
    });
}

fn disconnect_listenbrainz() {
    let api = with_app(|app| app.api.clone());
    background(
        move || api.disconnect_listenbrainz(),
        |settings| state(|s| show_scrobbling(&s, &settings)),
    );
}

/// Bumped to stop waiting for a Last.fm authorization (cancelled, or started again).
static LASTFM_ATTEMPT: AtomicU64 = AtomicU64::new(0);
/// How often to ask whether the user has allowed HyperPlayer, and for how long
/// (Last.fm's tokens last an hour).
const LASTFM_POLL: Duration = Duration::from_secs(3);
const LASTFM_WAIT: Duration = Duration::from_secs(15 * 60);

/// Opens Last.fm's authorization page in the browser, then waits for the user to allow it.
fn connect_lastfm() {
    let attempt = LASTFM_ATTEMPT.fetch_add(1, Ordering::Relaxed) + 1;
    let current = move || LASTFM_ATTEMPT.load(Ordering::Relaxed) == attempt;
    state(|s| {
        s.set_fm_busy(true);
        s.set_fm_error("".into());
    });
    let api = with_app(|app| app.api.clone());
    let report = move |f: Box<dyn FnOnce(SettingsState) + Send>| {
        let _ = slint::invoke_from_event_loop(move || state(f));
    };
    thread::spawn(move || {
        let auth = match api.authorize_lastfm() {
            Ok(auth) => auth,
            Err(e) => {
                return report(Box::new(move |s| {
                    s.set_fm_busy(false);
                    s.set_fm_error(format!("{e:#}").into());
                }));
            }
        };
        open_in_browser(&auth.url);
        let url = SharedString::from(auth.url.as_str());
        report(Box::new(move |s| {
            s.set_fm_busy(false);
            s.set_fm_url(url);
            s.set_fm_waiting(true);
        }));
        let started = Instant::now();
        while current() && started.elapsed() < LASTFM_WAIT {
            thread::sleep(LASTFM_POLL);
            if !current() {
                return;
            }
            let result = api.connect_lastfm(&auth.token);
            let waiting = matches!(&result, Err(e)
                if e.downcast_ref::<ServerError>().is_some_and(|e| e.code == "not_authorized"));
            // A network hiccup while waiting: just ask again.
            if waiting
                || result
                    .as_ref()
                    .is_err_and(|e| e.downcast_ref::<ServerError>().is_none())
            {
                continue;
            }
            return report(Box::new(move |s| {
                s.set_fm_waiting(false);
                match result {
                    Ok(settings) => show_scrobbling(&s, &settings),
                    Err(e) => s.set_fm_error(format!("{e:#}").into()),
                }
            }));
        }
        if current() {
            report(Box::new(|s| {
                s.set_fm_waiting(false);
                s.set_fm_error(
                    tr!("Last.fm wasn't allowed in time; connect again when you're ready.").into(),
                );
            }));
        }
    });
}

fn disconnect_lastfm() {
    let api = with_app(|app| app.api.clone());
    background(
        move || api.disconnect_lastfm(),
        |settings| state(|s| show_scrobbling(&s, &settings)),
    );
}

pub(super) fn open_in_browser(url: &str) {
    let mut command = if cfg!(target_os = "windows") {
        // Not `cmd /C start`: cmd would cut the URL at its first `&`.
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    if let Err(e) = command.arg(url).spawn() {
        eprintln!("opening {url}: {e}");
    }
}

// ------------------------------------------------------------------ server

/// For everyone: listeners get the counts, admins the folders too.
fn load_library() {
    let api = with_app(|app| app.api.clone());
    background(
        move || api.library_status(),
        |library| state(|s| show_library(&s, &library)),
    );
}

fn load_users(me: String) {
    let api = with_app(|app| app.api.clone());
    background(
        move || api.users(),
        move |users| state(|s| show_users(&s, &users, &me)),
    );
}

fn show_library(s: &SettingsState, l: &types::LibraryStatus) {
    let scanned = l
        .last_scan_at
        .map(|t| tr!(" · last scan {}", when(t)))
        .unwrap_or_default();
    let enriching = if l.enrichment_queue > 0 {
        tr!(
            " · {} waiting for artist and album info",
            l.enrichment_queue
        )
    } else {
        String::new()
    };
    s.set_library_summary(
        format!(
            "{} · {} · {}{scanned}{enriching}",
            trn!("{n} track", "{n} tracks", l.tracks),
            trn!("{n} album", "{n} albums", l.albums),
            trn!("{n} artist", "{n} artists", l.artists)
        )
        .into(),
    );
    let folders: Vec<FolderItem> = l
        .folders
        .iter()
        .map(|f| FolderItem {
            path: f.path.clone().into(),
            detail: if f.available {
                trn!("{n} track", "{n} tracks", f.tracks)
            } else {
                trn!(
                    "unavailable · keeping {n} track",
                    "unavailable · keeping {n} tracks",
                    f.tracks
                )
            }
            .into(),
            available: f.available,
        })
        .collect();
    s.set_folders(ModelRc::new(VecModel::from(folders)));
    s.set_scanning(l.scanning);
    s.set_folder_example(match l.path_style {
        types::LibraryStatusPathStyle::Windows => r"D:\Music".into(),
        types::LibraryStatusPathStyle::Posix => "/mnt/music".into(),
    });
    let (progress, detail) = match &l.scan_progress {
        Some(p) if p.phase == types::LibraryStatusScanProgressPhase::Listing => {
            (-1.0, tr!("Looking for music files… {} found", p.total))
        }
        Some(p) if p.done < p.total => (
            p.done as f32 / p.total as f32,
            tr!("Reading files: {} of {}", p.done, p.total),
        ),
        _ => (1.0, tr!("Finishing up…").to_string()),
    };
    s.set_scan_progress(progress);
    s.set_scan_detail(detail.into());
    let sources: Vec<SourceItem> = l
        .sources
        .iter()
        .map(|source| SourceItem {
            id: source.id.to_string().into(),
            title: format!(
                "{} · {}",
                source
                    .url
                    .split_once("://")
                    .map_or(&*source.url, |(_, rest)| rest),
                source.username
            )
            .into(),
            detail: {
                // Tracks also on this computer (or another server) are shown once.
                let tracks = if source.duplicates > 0 {
                    tr!(
                        "{} ({} already in the library)",
                        trn!("{n} track", "{n} tracks", source.tracks),
                        source.duplicates
                    )
                } else {
                    trn!("{n} track", "{n} tracks", source.tracks)
                };
                let tracks = match source.playlists {
                    0 => tracks,
                    n => format!("{tracks}, {}", trn!("{n} playlist", "{n} playlists", n)),
                };
                match (&source.error, source.syncing, source.last_sync_at) {
                    (_, true, _) => tr!("Copying its catalog… · {}", tracks),
                    (Some(error), _, _) => format!("{tracks} · {error}"),
                    (None, _, Some(t)) => tr!("{} · synced {}", tracks, when(t)),
                    (None, _, None) => tracks,
                }
            }
            .into(),
            failing: source.error.is_some() && !source.syncing,
        })
        .collect();
    s.set_sources(ModelRc::new(VecModel::from(sources)));
    // A server's playlists arrive after its tracks: the sidebar shows them once they're here.
    let playlists: u64 = l.sources.iter().map(|s| s.playlists as u64).sum();
    if SOURCE_PLAYLISTS
        .replace(Some(playlists))
        .is_some_and(|n| n != playlists)
    {
        super::library::load_playlists();
    }
    if l.scanning || l.sources.iter().any(|s| s.syncing) {
        follow_scan();
    }
}

fn sources_message(msg: &str, error: bool) {
    state(|s| {
        s.set_sources_message(msg.into());
        s.set_sources_error(error);
    });
}

/// What adding a server came to.
enum Added {
    Library(types::LibraryStatus),
    /// Its certificate needs the user's trust first.
    Untrusted(String),
    Failed(String),
}

/// An error in the words worth showing: the server's own message when it gave one.
fn error_text(e: &anyhow::Error) -> String {
    if let Some(e) = e.downcast_ref::<ServerError>() {
        return e.message.clone();
    }
    if let Some(Unauthorized(msg)) = e.downcast_ref::<Unauthorized>()
        && !msg.is_empty()
    {
        return msg.clone();
    }
    format!("{e:#}")
}

/// Adds a server's music to the local library: signs in to the server as a device of its
/// own (the library's), then hands the library that session. `trusted`: the user just
/// accepted the server's certificate.
fn add_source(trusted: bool) {
    let Some((url, username, password, fingerprint, device_id)) = with_app(|app| {
        let ui = app.ui.upgrade()?;
        let s = ui.global::<SettingsState>();
        Some((
            Some(s.get_source_url().trim().to_string())
                .filter(|u| !u.is_empty())
                .map(|u| super::account::normalize_server(&u))
                .unwrap_or_default(),
            s.get_source_username().trim().to_string(),
            s.get_source_password().to_string(),
            s.get_source_fingerprint().to_string(),
            // Its own device on the server, apart from this player's if it signs in there too.
            format!("{}-library", app.settings.device_id),
        ))
    }) else {
        return;
    };
    if url.is_empty() || username.is_empty() || password.is_empty() {
        return sources_message(
            tr!("Enter the server's address, your username there and its password."),
            true,
        );
    }
    if trusted && !fingerprint.is_empty() {
        trust::trust(&url, &fingerprint);
    }
    let library = with_app(|app| app.api.clone());
    let device_name = format!("{} (library)", super::account::device_name());
    state(|s| {
        s.set_source_busy(true);
        s.set_source_fingerprint("".into());
    });
    sources_message("", false);
    thread::spawn(move || {
        // Connections are set up with the trusted certificates, so this one is new.
        let server = Api::new(url.clone());
        let outcome = match server.login(&username, &password, &device_name, &device_id) {
            Err(e) => match e.downcast_ref::<UntrustedCertificate>() {
                Some(u) => Added::Untrusted(u.fingerprint.clone()),
                None => Added::Failed(error_text(&e)),
            },
            Ok(session) => {
                let signed_in = Api::with_token(url.clone(), Some(&session.token));
                if session.user.must_change_password {
                    let _ = signed_in.logout();
                    Added::Failed(
                        tr!("This account still has the password it was given: sign in to the server with HyperPlayer once to choose your own, then add it here.")
                            .into(),
                    )
                } else {
                    let pinned = trust::pinned(&url);
                    match library.add_source(&url, &session.token, &username, pinned.as_deref()) {
                        Ok(status) => Added::Library(status),
                        Err(e) => {
                            // Not added: the session is of no use to anyone.
                            let _ = signed_in.logout();
                            Added::Failed(error_text(&e))
                        }
                    }
                }
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            state(|s| s.set_source_busy(false));
            match outcome {
                Added::Library(status) => {
                    state(|s| {
                        s.set_source_url("".into());
                        s.set_source_username("".into());
                        s.set_source_password("".into());
                        show_library(&s, &status);
                    });
                    sources_message(
                        tr!("Server added: its music is being copied into your library."),
                        false,
                    );
                }
                Added::Untrusted(fingerprint) => {
                    state(|s| s.set_source_fingerprint(fingerprint.into()))
                }
                Added::Failed(msg) => sources_message(&msg, true),
            }
        });
    });
}

fn show_users(s: &SettingsState, users: &[types::User], me: &str) {
    let items: Vec<UserItem> = users
        .iter()
        .map(|u| {
            let mut detail = vec![u.full_name.clone().unwrap_or_default()];
            detail.push(if u.admin {
                tr!("admin").into()
            } else {
                tr!("listener").into()
            });
            if u.must_change_password {
                detail.push(tr!("must choose a new password").into());
            }
            detail.push(tr!(
                "since {}",
                u.created_at.with_timezone(&Local).format(tr!("%-d %b %Y"))
            ));
            UserItem {
                id: u.id.to_string().into(),
                username: u.username.clone().into(),
                detail: detail
                    .into_iter()
                    .filter(|d| !d.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ")
                    .into(),
                admin: u.admin,
                me: u.id.as_str() == me,
            }
        })
        .collect();
    s.set_users(ModelRc::new(VecModel::from(items)));
}

fn users_message(msg: &str, error: bool) {
    state(|s| {
        s.set_users_message(msg.into());
        s.set_users_error(error);
    })
}

/// Runs an admin action, then reloads the user list and reports the outcome on the page.
fn admin_action(
    action: impl FnOnce(&hyperplayer::api::Api) -> anyhow::Result<()> + Send + 'static,
    done: &'static str,
) {
    let api = with_app(|app| app.api.clone());
    thread::spawn(move || {
        let result = action(&api).and_then(|_| {
            let me = api.me()?;
            // Took away our own admin role: the user list isn't ours to see any more.
            let users = if me.user.admin {
                Some(api.users()?)
            } else {
                None
            };
            Ok((users, me))
        });
        let _ = slint::invoke_from_event_loop(move || match result {
            Ok((Some(users), me)) => {
                state(|s| show_users(&s, &users, me.user.id.as_str()));
                users_message(done, false);
            }
            // Back to the listener's view of the page.
            Ok((None, _)) => load(),
            Err(e) => users_message(&format!("{e:#}"), true),
        });
    });
}

fn update_user(id: SharedString, changes: serde_json::Value, done: &'static str) {
    admin_action(move |api| api.update_user(&id, changes).map(|_| ()), done);
}

fn delete_user(id: SharedString) {
    admin_action(move |api| api.delete_user(&id), tr!("User deleted."));
}

fn create_user() {
    let Some((username, full_name, password, admin)) = with_app(|app| {
        let ui = app.ui.upgrade()?;
        let s = ui.global::<SettingsState>();
        Some((
            s.get_new_username().trim().to_string(),
            s.get_new_full_name().trim().to_string(),
            s.get_new_password().to_string(),
            s.get_new_admin(),
        ))
    }) else {
        return;
    };
    if username.is_empty() {
        return users_message(tr!("Choose a username."), true);
    }
    if password.chars().count() < 8 {
        return users_message(tr!("A password needs at least 8 characters."), true);
    }
    admin_action(
        move |api| {
            api.create_user(
                &username,
                &password,
                (!full_name.is_empty()).then_some(full_name.as_str()),
                admin,
            )?;
            let _ = slint::invoke_from_event_loop(|| {
                state(|s| {
                    s.set_new_username("".into());
                    s.set_new_full_name("".into());
                    s.set_new_password("".into());
                    s.set_new_admin(false);
                })
            });
            Ok(())
        },
        tr!("User added."),
    );
}

thread_local! {
    /// A status refresh is already due.
    static FOLLOWING_SCAN: Cell<bool> = const { Cell::new(false) };
    /// Playlists copied from servers, as last seen.
    static SOURCE_PLAYLISTS: Cell<Option<u64>> = const { Cell::new(None) };
}

/// While a scan runs, refreshes its progress every second as long as Settings is open.
fn follow_scan() {
    if FOLLOWING_SCAN.replace(true) {
        return;
    }
    Timer::single_shot(Duration::from_secs(1), || {
        FOLLOWING_SCAN.set(false);
        let open = with_app(|app| {
            app.ui
                .upgrade()
                .is_some_and(|ui| ui.get_page() == Page::Settings)
        });
        if open {
            load_library();
        }
    });
}

/// The folders as last shown.
fn folder_paths() -> Vec<String> {
    with_app(|app| {
        app.ui.upgrade().map_or_else(Vec::new, |ui| {
            let folders = ui.global::<SettingsState>().get_folders();
            folders.iter().map(|f| f.path.to_string()).collect()
        })
    })
}

fn add_folder() {
    let path = with_app(|app| {
        app.ui.upgrade().map(|ui| {
            ui.global::<SettingsState>()
                .get_new_folder()
                .trim()
                .to_string()
        })
    })
    .unwrap_or_default();
    if path.is_empty() {
        return;
    }
    let mut paths = folder_paths();
    paths.push(path);
    set_folders(paths, tr!("Folder added; scanning it now."));
}

/// Sends the new folder list; the server refuses paths that aren't folders on it.
fn set_folders(paths: Vec<String>, done: &'static str) {
    let api = with_app(|app| app.api.clone());
    thread::spawn(move || {
        let result = api.set_library_folders(paths);
        let _ = slint::invoke_from_event_loop(move || {
            state(|s| match result {
                Ok(library) => {
                    show_library(&s, &library);
                    s.set_new_folder("".into());
                    s.set_folders_message(done.into());
                    s.set_folders_error(false);
                }
                Err(e) => {
                    // The server's own words ("There's no folder … on the server") are the useful part.
                    let msg = format!("{e:#}");
                    s.set_folders_message(msg.rsplit(": ").next().unwrap_or(&msg).into());
                    s.set_folders_error(true);
                }
            })
        });
    });
}

fn rescan() {
    let api = with_app(|app| app.api.clone());
    background(
        move || api.rescan_library(),
        |library| state(|s| show_library(&s, &library)),
    );
}
