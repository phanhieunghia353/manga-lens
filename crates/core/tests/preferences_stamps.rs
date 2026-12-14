//! Intent timestamps and v2 file storage for [`Store`].

use std::time::{SystemTime, UNIX_EPOCH};

use manga_lens_core::language::Language;
use manga_lens_core::preferences::{
    self, Intent, Interface, LoadNote, PreferencesError, Stamps, Store, Theme,
};

#[expect(clippy::unwrap_used, reason = "test clock helper: a clock before 1970 must abort the test")]
fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[test]
fn update_stamped_orders_groups_independently_and_persists_same_value_stamps() {
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::open(dir.path());
    assert!(problem.is_none());

    let t0 = now_ms().saturating_sub(10_000);

    // Newer stamp applies the group and stores the stamp.
    let s1 = store
        .update_stamped(
            || true,
            Intent { languages: Some(t0 + 100), interface: None },
            |prefs| prefs.target = Language::En,
        )
        .unwrap();
    assert_eq!(s1.preferences.target, Language::En);
    assert_eq!(s1.stamps.languages, t0 + 100);
    assert_eq!(s1.revision, 2);

    // Older stamp leaves the group (value and stamp) unchanged.
    let s2 = store
        .update_stamped(
            || true,
            Intent { languages: Some(t0 + 50), interface: None },
            |prefs| prefs.target = Language::Vi,
        )
        .unwrap();
    assert_eq!(s2.preferences.target, Language::En);
    assert_eq!(s2.stamps.languages, t0 + 100);
    assert_eq!(s2.revision, 2);

    // Equal stamp leaves the group (value and stamp) unchanged.
    let s3 = store
        .update_stamped(
            || true,
            Intent { languages: Some(t0 + 100), interface: None },
            |prefs| prefs.target = Language::Vi,
        )
        .unwrap();
    assert_eq!(s3.preferences.target, Language::En);
    assert_eq!(s3.stamps.languages, t0 + 100);
    assert_eq!(s3.revision, 2);

    // Newer stamp with the SAME value advances the stamp and revision and persists.
    let s4 = store
        .update_stamped(
            || true,
            Intent { languages: Some(t0 + 200), interface: None },
            |prefs| prefs.target = Language::En,
        )
        .unwrap();
    assert_eq!(s4.preferences.target, Language::En);
    assert_eq!(s4.stamps.languages, t0 + 200);
    assert_eq!(s4.revision, 3);

    let (reloaded, problem) = Store::open(dir.path());
    assert!(problem.is_none());
    assert_eq!(reloaded.get().preferences.target, Language::En);
    assert_eq!(reloaded.get().stamps.languages, t0 + 200);

    // Groups are independent: languages newer, interface older -> only languages changes.
    store
        .update_stamped(
            || true,
            Intent { languages: None, interface: Some(t0 + 300) },
            |prefs| prefs.interface = Interface::En,
        )
        .unwrap();

    let s5 = store
        .update_stamped(
            || true,
            Intent { languages: Some(t0 + 400), interface: Some(t0 + 250) },
            |prefs| {
                prefs.target = Language::Vi;
                prefs.interface = Interface::Vi;
            },
        )
        .unwrap();
    assert_eq!(s5.preferences.target, Language::Vi);
    assert_eq!(s5.stamps.languages, t0 + 400);
    assert_eq!(s5.preferences.interface, Interface::En);
    assert_eq!(s5.stamps.interface, t0 + 300);

    // Group without a stamp in the intent is left unchanged; non-group fields apply.
    let s6 = store
        .update_stamped(
            || true,
            Intent { languages: None, interface: None },
            |prefs| {
                prefs.target = Language::En;
                prefs.interface = Interface::Vi;
                prefs.theme = Theme::Dark;
            },
        )
        .unwrap();
    assert_eq!(s6.preferences.target, Language::Vi);
    assert_eq!(s6.preferences.interface, Interface::En);
    assert_eq!(s6.preferences.theme, Theme::Dark);
    assert_eq!(
        s6.stamps,
        Stamps { languages: t0 + 400, interface: t0 + 300 }
    );
}

#[test]
fn unstamped_update_cannot_change_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::open(dir.path());
    assert!(problem.is_none());

    let shared = store
        .update(|prefs| {
            prefs.target = Language::En;
            prefs.theme = Theme::Dark;
        })
        .unwrap();
    assert_eq!(shared.preferences.theme, Theme::Dark);
    assert_eq!(shared.preferences.target, Language::Vi);
    assert_eq!(shared.stamps, Stamps::default());
    assert_eq!(shared.revision, 2);

    let (reloaded, problem) = Store::open(dir.path());
    assert!(problem.is_none());
    assert_eq!(reloaded.get().preferences.theme, Theme::Dark);
    assert_eq!(reloaded.get().preferences.target, Language::Vi);
}

#[test]
fn future_stamp_is_refused_and_recent_past_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::open(dir.path());
    assert!(problem.is_none());

    let future = now_ms() + 10_000;
    let err = store.update_stamped(
        || true,
        Intent { languages: Some(future), interface: None },
        |prefs| prefs.target = Language::En,
    );
    assert!(matches!(err, Err(PreferencesError::Future)));
    assert_eq!(store.get().revision, 1);
    assert_eq!(store.get().preferences.target, Language::Vi);
    assert_eq!(store.get().stamps.languages, 0);
    assert!(!preferences::path_in(dir.path()).exists());

    let past = now_ms().saturating_sub(1_000);
    let ok = store
        .update_stamped(
            || true,
            Intent { languages: Some(past), interface: None },
            |prefs| prefs.target = Language::En,
        )
        .unwrap();
    assert_eq!(ok.preferences.target, Language::En);
    assert_eq!(ok.stamps.languages, past);
    assert_eq!(ok.revision, 2);
}

#[test]
fn open_imports_legacy_file_writes_v2_and_path_in_prefers_v2() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_path = dir.path().join("preferences.json");
    let v2_path = dir.path().join("preferences-v2.json");

    // Empty dir -> path_in returns v2.
    assert_eq!(preferences::path_in(dir.path()), v2_path);

    // Legacy preferences file without changedAt.
    let legacy_bytes = br#"{"schemaVersion":1,"source":"ja","target":"en","interface":"en","theme":"dark","guideClosed":true,"translatedOnce":true}"#;
    std::fs::write(&legacy_path, legacy_bytes).unwrap();
    assert_eq!(preferences::path_in(dir.path()), legacy_path);

    let (store, problem) = Store::open(dir.path());
    assert!(problem.is_none());
    let initial = store.get();
    assert_eq!(initial.preferences.target, Language::En);
    assert_eq!(initial.preferences.interface, Interface::En);
    assert_eq!(initial.preferences.theme, Theme::Dark);
    assert!(initial.preferences.guide_closed);
    assert!(initial.preferences.translated_once);
    assert_eq!(initial.stamps, Stamps { languages: 0, interface: 0 });
    assert!(!v2_path.exists());

    // After one change, preferences-v2.json exists with changedAt and legacy is untouched.
    let stamp = now_ms().saturating_sub(5_000);
    store
        .update_stamped(
            || true,
            Intent { languages: Some(stamp), interface: None },
            |prefs| prefs.target = Language::Vi,
        )
        .unwrap();
    assert!(v2_path.exists());
    assert_eq!(preferences::path_in(dir.path()), v2_path);
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    let v2_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&v2_path).unwrap()).unwrap();
    assert_eq!(v2_json["changedAt"]["languages"].as_u64(), Some(stamp));
    assert_eq!(v2_json["changedAt"]["interface"].as_u64(), Some(0));

    // With both files, v2 wins.
    let (reloaded, problem) = Store::open(dir.path());
    assert!(problem.is_none());
    assert_eq!(reloaded.get().preferences.target, Language::Vi);
    assert_eq!(reloaded.get().stamps.languages, stamp);
}

#[test]
fn snapshot_json_includes_changed_at() {
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::open(dir.path());
    assert!(problem.is_none());

    let stamp = now_ms().saturating_sub(2_000);
    store
        .update_stamped(
            || true,
            Intent { languages: Some(stamp), interface: None },
            |prefs| prefs.target = Language::En,
        )
        .unwrap();

    let json = serde_json::to_value(store.get()).unwrap();
    assert_eq!(json["changedAt"]["languages"].as_u64(), Some(stamp));
    assert_eq!(json["changedAt"]["interface"].as_u64(), Some(0));
}

#[test]
fn future_persisted_stamp_in_v2_resets_to_zero_with_problem_note_and_allows_now_update() {
    let dir = tempfile::tempdir().unwrap();
    let v2_path = dir.path().join("preferences-v2.json");

    let now = now_ms();
    let future_lang_stamp = now + 3_600_000;
    let valid_iface_stamp = now.saturating_sub(5_000);
    let v2_json = serde_json::json!({
        "schemaVersion": 1,
        "source": "ja",
        "target": "en",
        "interface": "vi",
        "theme": "auto",
        "guideClosed": false,
        "translatedOnce": false,
        "changedAt": {
            "languages": future_lang_stamp,
            "interface": valid_iface_stamp,
        },
    });
    std::fs::write(&v2_path, serde_json::to_vec(&v2_json).unwrap()).unwrap();

    let (store, problem) = Store::open(dir.path());
    assert!(matches!(problem, Some(LoadNote::StampsReset)));
    assert_ne!(problem.as_ref().unwrap().message("preferences-v2.json"), "");

    let loaded = store.get();
    assert_eq!(loaded.preferences.target, Language::En);
    assert_eq!(loaded.stamps.languages, 0);
    assert_eq!(loaded.stamps.interface, valid_iface_stamp);

    let stamp_now = now_ms();
    let updated = store
        .update_stamped(
            || true,
            Intent { languages: Some(stamp_now), interface: None },
            |prefs| prefs.target = Language::Vi,
        )
        .unwrap();
    assert_eq!(updated.preferences.target, Language::Vi);
    assert_eq!(updated.stamps.languages, stamp_now);
}
