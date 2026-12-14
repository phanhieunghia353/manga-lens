//! Window preferences wiring (`preferences_writer::wire` and `finish_edit`):
//! pending edits keeping user choices, guide close while pending,
//! non-blocking UI callbacks, target language index resolution from `shown_preferences`,
//! and refusal redraw without reading the store.
//!
//! Uses one `#[test]` with `i_slint_backend_testing::init_no_event_loop()`.

use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use manga_lens_app::preferences_writer::{self, PreferenceField, spawn, wire};
use manga_lens_app::view;
use manga_lens_app::window::{self, Shared, SharedState};
use manga_lens_core::i18n::Msg;
use manga_lens_core::language::Language;
use manga_lens_core::preferences::{self, Interface, Preferences, Store, Theme};
use manga_lens_ui::AppWindow;
use slint::ComponentHandle;

const BOUND: Duration = Duration::from_secs(5);

fn snap(revision: u64, preferences: Preferences) -> preferences::Shared {
    preferences::Shared { preferences, revision, ..preferences::Shared::default() }
}

#[test]
#[expect(clippy::too_many_lines, reason = "a Slint platform can be set once per process, so every preferences wire case shares one test")]
fn wired_callbacks_do_not_block_and_refusal_redraws_from_shown_preferences() {
    i_slint_backend_testing::init_no_event_loop();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    let state: SharedState = Arc::new(Mutex::new(Shared::default()));

    // Pending edits keep user's choice visible, guide stays closed while pending,
    // and finish_edit handles success and refusal (`last-error` + `preferences-error`).
    let dir0 = tempfile::tempdir().unwrap();
    let path0 = dir0.path().join("preferences.json");
    let (store0, _) = Store::load(path0);
    let store0 = Arc::new(store0);
    window::show_preferences(&app, &state, store0.get());

    let (writer0, drain0) = spawn(Arc::clone(&store0), |_| {}).unwrap();
    let writer0 = Rc::new(writer0);
    wire(&app, &state, Rc::clone(&writer0));

    let dark_index = view::theme_index(Theme::Dark);
    let light_index = view::theme_index(Theme::Light);

    app.set_theme_mode(dark_index);
    app.invoke_theme_mode_changed(dark_index);
    assert_eq!(window::shared(&state).pending_edits, 1);

    let light_prefs = Preferences { theme: Theme::Light, ..Preferences::default() };
    window::show_preferences(&app, &state, snap(2, light_prefs));
    assert_eq!(app.get_theme_mode(), dark_index);
    assert_eq!(window::shared(&state).shown_preferences.preferences.theme, Theme::Light);

    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Ok(snap(2, light_prefs)));
    assert_eq!(window::shared(&state).pending_edits, 0);
    assert_eq!(app.get_theme_mode(), light_index);
    assert_eq!(app.get_preferences_error().as_str(), "");

    // Guide: guide-open true -> guide-close -> show_preferences(guide_closed: false) while pending -> stays false.
    let guide_open_prefs = Preferences { guide_closed: false, ..Preferences::default() };
    window::show_preferences(&app, &state, snap(3, guide_open_prefs));
    assert!(app.get_guide_open());
    app.set_guide_open(false);
    app.invoke_guide_close();
    assert_eq!(window::shared(&state).pending_edits, 1);
    window::show_preferences(&app, &state, snap(3, guide_open_prefs));
    assert!(!app.get_guide_open());
    preferences_writer::finish_edit(&app, &state, PreferenceField::Guide, 0, Ok(snap(3, guide_open_prefs)));
    assert_eq!(window::shared(&state).pending_edits, 0);

    // Refusal: finish_edit(..., Err(Msg::capture(|| "msg".to_owned()))) sets `last-error` and `preferences-error`, redraws from `shown_preferences`;
    // a later finish_edit(..., Ok(...)) clears `preferences-error`.
    let p0 = Preferences { theme: Theme::Light, ..Preferences::default() };
    window::show_preferences(&app, &state, snap(4, p0));
    assert_eq!(app.get_theme_mode(), light_index);
    app.set_theme_mode(dark_index);
    app.invoke_theme_mode_changed(dark_index);
    assert_eq!(window::shared(&state).pending_edits, 1);

    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Err(Msg::capture(|| "msg".to_owned())));
    assert_eq!(window::shared(&state).pending_edits, 0);
    assert_eq!(app.get_last_error().as_str(), "msg");
    assert_eq!(app.get_preferences_error().as_str(), "Sáng/tối: msg");
    assert_eq!(app.get_theme_mode(), light_index);

    app.invoke_theme_mode_changed(light_index);
    assert_eq!(window::shared(&state).pending_edits, 1);
    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Ok(snap(4, p0)));
    assert_eq!(window::shared(&state).pending_edits, 0);
    assert_eq!(app.get_preferences_error().as_str(), "");

    // Writer completes first, then older engine snapshot is ignored.
    let dark_prefs = Preferences { theme: Theme::Dark, ..Preferences::default() };
    app.set_theme_mode(dark_index);
    app.invoke_theme_mode_changed(dark_index);
    assert_eq!(window::shared(&state).pending_edits, 1);

    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Ok(snap(5, dark_prefs)));
    assert_eq!(window::shared(&state).pending_edits, 0);
    assert_eq!(app.get_theme_mode(), dark_index);
    assert_eq!(window::shared(&state).shown_preferences.revision, 5);

    window::show_preferences(&app, &state, snap(4, light_prefs));
    assert_eq!(app.get_theme_mode(), dark_index);
    assert_eq!(window::shared(&state).shown_preferences.revision, 5);

    // Engine first while pending, then older writer completion draws from newer engine snapshot.
    app.set_theme_mode(light_index);
    app.invoke_theme_mode_changed(light_index);
    assert_eq!(window::shared(&state).pending_edits, 1);

    window::show_preferences(&app, &state, snap(7, dark_prefs));
    assert_eq!(app.get_theme_mode(), light_index);
    assert_eq!(window::shared(&state).shown_preferences.revision, 7);

    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Ok(snap(6, dark_prefs)));
    assert_eq!(window::shared(&state).pending_edits, 0);
    assert_eq!(app.get_theme_mode(), dark_index);
    assert_eq!(window::shared(&state).shown_preferences.revision, 7);

    // Equal revision is drawn when nothing is pending.
    window::show_preferences(&app, &state, snap(7, light_prefs));
    assert_eq!(app.get_theme_mode(), light_index);
    assert_eq!(window::shared(&state).shown_preferences.revision, 7);

    writer0.close();
    assert!(drain0.wait(Duration::from_secs(10)).finished);

    // Invoking a wired callback after writer.close() leaves pending_edits unchanged.
    let pending_before = window::shared(&state).pending_edits;
    app.invoke_theme_mode_changed(dark_index);
    assert_eq!(window::shared(&state).pending_edits, pending_before);

    // 1. Callbacks return immediately while store lock is held elsewhere, and edits land in order.
    let dir1 = tempfile::tempdir().unwrap();
    let path1 = dir1.path().join("preferences.json");
    let (store1, _) = Store::load(path1.clone());
    let store1 = Arc::new(store1);
    let state1: SharedState = Arc::new(Mutex::new(Shared::default()));
    window::show_preferences(&app, &state1, store1.get());

    let (writer1, drain1) = spawn(Arc::clone(&store1), |_| {}).unwrap();
    let writer1 = Rc::new(writer1);
    wire(&app, &state1, Rc::clone(&writer1));

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let store_bg = Arc::clone(&store1);
    let handle = std::thread::spawn(move || {
        store_bg.update(|prefs| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(BOUND).unwrap();
            prefs.theme = Theme::Light;
        }).unwrap();
        done_tx.send(()).unwrap();
    });

    entered_rx.recv_timeout(BOUND).unwrap();

    let t_theme = Instant::now();
    app.invoke_theme_mode_changed(2);
    assert!(t_theme.elapsed() < Duration::from_millis(200), "theme_mode_changed must not block");

    let t_lang = Instant::now();
    app.invoke_ui_language_chosen(1);
    assert!(t_lang.elapsed() < Duration::from_millis(200), "ui_language_changed must not block");

    release_tx.send(()).unwrap();
    done_rx.recv_timeout(BOUND).unwrap();
    handle.join().unwrap();

    writer1.close();
    assert!(drain1.wait(Duration::from_secs(10)).finished);

    let (reloaded1, _) = Store::load(path1);
    assert_eq!(reloaded1.get().preferences.theme, Theme::Dark);
    assert_eq!(reloaded1.get().preferences.interface, Interface::En);

    // 2. Target language index resolves against `view::target_choices(source)`.
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = dir2.path().join("preferences.json");
    let (store2, _) = Store::load(path2.clone());
    let store2 = Arc::new(store2);
    let state2: SharedState = Arc::new(Mutex::new(Shared::default()));
    window::show_preferences(&app, &state2, store2.get());

    let (writer2, drain2) = spawn(Arc::clone(&store2), |_| {}).unwrap();
    let writer2 = Rc::new(writer2);
    wire(&app, &state2, Rc::clone(&writer2));

    let en_index = view::choice_index(&view::target_choices(Language::Ja), Language::En);
    app.invoke_target_language_chosen(en_index);
    writer2.close();
    assert!(drain2.wait(Duration::from_secs(10)).finished);

    let (reloaded2, _) = Store::load(path2);
    assert_eq!(reloaded2.get().preferences.target, Language::En);

    // 3. Re-selecting the already shown interface/target via `*-chosen` queues stamped edits.
    let dir3 = tempfile::tempdir().unwrap();
    let (store3, _) = Store::open(dir3.path());
    let store3 = Arc::new(store3);
    let state3: SharedState = Arc::new(Mutex::new(Shared::default()));
    window::show_preferences(&app, &state3, store3.get());

    let (writer3, drain3) = spawn(Arc::clone(&store3), |_| {}).unwrap();
    let writer3 = Rc::new(writer3);
    wire(&app, &state3, Rc::clone(&writer3));

    let shown_interface = view::interface_index(store3.get().preferences.interface);
    app.invoke_ui_language_chosen(shown_interface);
    assert_eq!(window::shared(&state3).pending_edits, 1);

    let shown_target = view::choice_index(
        &view::target_choices(store3.get().preferences.source),
        store3.get().preferences.target,
    );
    app.invoke_target_language_chosen(shown_target);
    assert_eq!(window::shared(&state3).pending_edits, 2);

    writer3.close();
    assert!(drain3.wait(Duration::from_secs(10)).finished);

    let v2_bytes = std::fs::read(preferences::path_in(dir3.path())).unwrap();
    let v2_json: serde_json::Value = serde_json::from_slice(&v2_bytes).unwrap();
    assert!(v2_json["changedAt"]["interface"].as_u64().unwrap() > 0);
    assert!(v2_json["changedAt"]["languages"].as_u64().unwrap() > 0);

    let (reloaded3, _) = Store::open(dir3.path());
    assert!(reloaded3.get().stamps.interface > 0);
    assert!(reloaded3.get().stamps.languages > 0);
}
