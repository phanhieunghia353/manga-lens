//! Per-field preference error state, pruning, and rendering.
//!
//! Uses a single `#[test]`
//! because `i_slint_backend_testing::init_no_event_loop()` can only be called
//! once per process.

use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use manga_lens_app::preferences_writer::{self, PreferenceField, spawn_with_ack, wire};
use manga_lens_app::view;
use manga_lens_app::window::{self, PreferenceError, Shared, SharedState};
use manga_lens_core::i18n::Msg;
use manga_lens_core::i18n;
use manga_lens_core::language::Language;
use manga_lens_core::preferences::{self, FUTURE_BOUND_MS, Intent, Preferences, Stamps, Store, Theme, now_ms};
use manga_lens_ui::AppWindow;
use slint::ComponentHandle;

const BOUND: Duration = Duration::from_secs(5);

fn snap(revision: u64, languages: u64, interface: u64) -> preferences::Shared {
    preferences::Shared {
        preferences: Preferences::default(),
        revision,
        stamps: Stamps { languages, interface },
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "Slint testing backend can only be initialized once per process, so every section D case shares one test")]
fn preference_errors_per_field_and_rendering() {
    i_slint_backend_testing::init_no_event_loop();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    i18n::set(i18n::Lang::Vi);

    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    window::show_preferences(&app, &state, snap(1, 100, 100));

    // 1. Theme error survives a Languages success; shown with the Theme label.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Err(Msg::capture(|| "theme failed".to_owned())));
    assert_eq!(app.get_preferences_error().as_str(), "Sáng/tối: theme failed");
    assert_eq!(window::shared(&state).preference_errors.len(), 1);
    let first_err: PreferenceError = window::shared(&state).preference_errors[0].clone();
    assert_eq!(first_err.field, PreferenceField::Theme);
    assert_eq!(first_err.message.get(), "theme failed");
    assert_eq!(first_err.baseline, 0);

    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        100,
        Ok(snap(2, 200, 100)),
    );
    assert_eq!(
        app.get_preferences_error().as_str(),
        "Sáng/tối: theme failed",
        "Languages Ok must not clear a Theme error"
    );
    assert_eq!(window::shared(&state).preference_errors.len(), 1);

    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Theme,
        0,
        Ok(snap(3, 200, 100)),
    );
    assert_eq!(app.get_preferences_error().as_str(), "");
    assert_eq!(window::shared(&state).preference_errors, Vec::new());

    // 2. A stamped error (Languages) is cleared by finish_edit Ok only when
    //    snapshot.stamps.languages resolves (stamp > 0 && stamp != baseline),
    //    not when it equals the baseline (a dropped older click) or is 0.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Languages, 1_000, Err(Msg::capture(|| "lang err".to_owned())));
    assert_eq!(app.get_preferences_error().as_str(), "Ngôn ngữ dịch: lang err");

    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        1_000,
        Ok(snap(4, 1_000, 100)),
    );
    assert_eq!(
        app.get_preferences_error().as_str(),
        "Ngôn ngữ dịch: lang err",
        "stamp == baseline must not clear the Languages error"
    );

    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        1_000,
        Ok(snap(5, 0, 100)),
    );
    assert_eq!(
        app.get_preferences_error().as_str(),
        "Ngôn ngữ dịch: lang err",
        "stamp == 0 must not clear the Languages error"
    );

    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        1_000,
        Ok(snap(6, 1_500, 100)),
    );
    assert_eq!(app.get_preferences_error().as_str(), "");
    assert_eq!(window::shared(&state).preference_errors, Vec::new());

    // 3. An Err whose baseline is already resolved by the shown snapshot adds no entry
    //    but still sets last-error.
    window::show_preferences(&app, &state, snap(7, 2_000, 100));
    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        1_000,
        Err(Msg::capture(|| "stale refusal".to_owned())),
    );
    assert_eq!(app.get_last_error().as_str(), "stale refusal");
    assert!(
        window::shared(&state).preference_errors.is_empty(),
        "already-resolved Err must not add a preference_errors entry"
    );
    assert_eq!(app.get_preferences_error().as_str(), "");

    // 4. An engine snapshot (window::show_preferences) with a newer languages stamp
    //    prunes the Languages error even while pending_edits > 0.
    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        2_000,
        Err(Msg::capture(|| "lang pending err".to_owned())),
    );
    assert_eq!(window::shared(&state).preference_errors.len(), 1);
    window::shared(&state).pending_edits = 1;
    window::show_preferences(&app, &state, snap(8, 3_000, 100));
    assert!(
        window::shared(&state).preference_errors.is_empty(),
        "show_preferences must prune resolved Languages error even when pending_edits > 0"
    );
    assert_eq!(app.get_preferences_error().as_str(), "");
    window::shared(&state).pending_edits = 0;

    // 5. Newest of Languages/Interface/Theme is shown in preferences-error;
    //    guide-language-error shows only the Interface error;
    //    guide-error shows only the Guide error.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Languages, 3_000, Err(Msg::capture(|| "lang err".to_owned())));
    preferences_writer::finish_edit(&app, &state, PreferenceField::Interface, 100, Err(Msg::capture(|| "iface err".to_owned())));
    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Err(Msg::capture(|| "theme err".to_owned())));
    preferences_writer::finish_edit(&app, &state, PreferenceField::Guide, 0, Err(Msg::capture(|| "guide err".to_owned())));

    assert_eq!(app.get_preferences_error().as_str(), "Sáng/tối: theme err");
    assert_eq!(app.get_guide_language_error().as_str(), "iface err");
    assert_eq!(app.get_guide_error().as_str(), "guide err");

    // Clearing Theme falls back to Interface in preferences-error; guide errors stay.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Theme, 0, Ok(snap(9, 3_000, 100)));
    assert_eq!(app.get_preferences_error().as_str(), "Ngôn ngữ giao diện: iface err");
    assert_eq!(app.get_guide_language_error().as_str(), "iface err");
    assert_eq!(app.get_guide_error().as_str(), "guide err");

    // Clearing Interface clears guide-language-error and falls back to Languages in preferences-error.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Interface, 100, Ok(snap(10, 3_000, 4_000)));
    assert_eq!(app.get_guide_language_error().as_str(), "");
    assert_eq!(app.get_preferences_error().as_str(), "Ngôn ngữ dịch: lang err");
    assert_eq!(app.get_guide_error().as_str(), "guide err");

    // Clearing Languages leaves only Guide error.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Languages, 3_000, Ok(snap(11, 4_000, 4_000)));
    assert_eq!(app.get_preferences_error().as_str(), "");
    assert_eq!(app.get_guide_language_error().as_str(), "");
    assert_eq!(app.get_guide_error().as_str(), "guide err");

    // Clearing Guide clears guide-error.
    preferences_writer::finish_edit(&app, &state, PreferenceField::Guide, 0, Ok(snap(12, 4_000, 4_000)));
    assert_eq!(app.get_guide_error().as_str(), "");

    // 6. The label is drawn in the current interface language (switch i18n to English
    //    and call window::show_preference_errors again).
    preferences_writer::finish_edit(&app, &state, PreferenceField::Languages, 4_000, Err(Msg::capture(|| "only ja".to_owned())));
    i18n::set(i18n::Lang::Vi);
    window::show_preference_errors(&app, &state);
    let vi_err = app.get_preferences_error();
    assert_eq!(vi_err.as_str(), "Ngôn ngữ dịch: only ja");

    i18n::set(i18n::Lang::En);
    window::show_preference_errors(&app, &state);
    let en_err = app.get_preferences_error();
    assert_ne!(en_err, vi_err, "label must change when interface language switches to English");
    assert!(en_err.ends_with(": only ja"), "refusal message must remain intact: {en_err}");
    i18n::set(i18n::Lang::Vi);
    preferences_writer::finish_edit(&app, &state, PreferenceField::Languages, 4_000, Ok(snap(13, 5_000, 4_000)));
    assert_eq!(app.get_preferences_error().as_str(), "");

    // 7. Clock-back case: baseline 9_000_000 then Ok snapshot with stamp 5_001_000 clears the error.
    window::show_preferences(&app, &state, snap(14, 9_000_000, 4_000));
    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        9_000_000,
        Err(Msg::capture(|| "clock back err".to_owned())),
    );
    assert_eq!(window::shared(&state).preference_errors.len(), 1);
    preferences_writer::finish_edit(
        &app,
        &state,
        PreferenceField::Languages,
        9_000_000,
        Ok(snap(15, 5_001_000, 4_000)),
    );
    assert!(
        window::shared(&state).preference_errors.is_empty(),
        "clock-back stamp 5_001_000 != baseline 9_000_000 must clear the error"
    );
    assert_eq!(app.get_preferences_error().as_str(), "");

    // 8. spawn_with_ack + wire delivers (PreferenceField, baseline, outcome) in order.
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::open(dir.path());
    assert!(problem.is_none());
    let store = Arc::new(store);
    let state_w: SharedState = Arc::new(Mutex::new(Shared::default()));
    window::show_preferences(&app, &state_w, store.get());

    let (tx, rx) = mpsc::channel();
    let (writer, drain) = spawn_with_ack(Arc::clone(&store), move |field, baseline, outcome| {
        tx.send((field, baseline, outcome)).unwrap();
    })
    .unwrap();
    let writer = Rc::new(writer);
    wire(&app, &state_w, Rc::clone(&writer));

    let dark_index = view::theme_index(Theme::Dark);
    app.invoke_theme_mode_changed(dark_index);

    // A stamp more than FUTURE_BOUND_MS in the future is refused with PreferencesError::Future.
    let far_future_ms = now_ms().unwrap().saturating_add(FUTURE_BOUND_MS + 60_000);
    assert!(writer.send_stamped(
        PreferenceField::Languages,
        Intent { languages: Some(far_future_ms), interface: None },
        Box::new(|p| p.target = Language::En),
    ));

    writer.close();
    let (f1, b1, o1) = rx.recv_timeout(BOUND).unwrap();
    assert_eq!(f1, PreferenceField::Theme);
    assert_eq!(b1, 0);
    assert!(o1.is_ok());

    let (f2, b2, o2) = rx.recv_timeout(BOUND).unwrap();
    assert_eq!(f2, PreferenceField::Languages);
    assert_eq!(b2, 0);
    let (_msg, ack) = o2.expect_err("future intent timestamp must be refused");
    ack.acknowledge();

    let drain_res = drain.wait(BOUND);
    assert!(drain_res.finished);
    assert_eq!(drain_res.unseen_refusals, 0);
}
