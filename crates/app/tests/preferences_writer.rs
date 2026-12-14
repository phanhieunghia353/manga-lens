//! Non-blocking preferences writer thread and `Store::close` gate
//! (refused edits, drain timeout, and `Store::close` semantics).
//!
//! Never initializes a Slint platform.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use manga_lens_app::preferences_writer::{DrainResult, PreferenceField, spawn, spawn_with_ack};
use manga_lens_core::language::Language;
use manga_lens_core::preferences::{PreferencesError, Store, Theme};

const BOUND: Duration = Duration::from_secs(5);


/// A languages choice stamped with the current time: only a
/// stamped edit can change the comic's language, so only it can be refused for it.
#[expect(clippy::unwrap_used, reason = "test clock helper: a clock before 1970 must abort the test")]
fn languages_now() -> manga_lens_core::preferences::Intent {
    manga_lens_core::preferences::Intent { languages: Some(manga_lens_core::preferences::now_ms().unwrap()), ..Default::default() }
}
#[test]
fn edits_apply_in_fifo_order_and_advance_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let (store, problem) = Store::load(path.clone());
    assert!(problem.is_none());
    let store = Arc::new(store);

    let (writer, drain) = spawn(Arc::clone(&store), |_| {}).unwrap();
    for theme in [Theme::Light, Theme::Dark, Theme::Auto, Theme::Light, Theme::Dark] {
        assert!(writer.send(PreferenceField::Theme, Box::new(move |prefs| prefs.theme = theme)));
    }
    writer.close();

    let DrainResult { finished, unseen_refusals } = drain.wait(Duration::from_secs(10));
    assert!(finished);
    assert_eq!(unseen_refusals, 0);

    let (reloaded, problem) = Store::load(path);
    assert!(problem.is_none());
    assert_eq!(reloaded.get().preferences.theme, Theme::Dark);
    assert_eq!(store.get().revision, 6);
}

#[test]
fn send_never_blocks_while_store_update_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let (store, _) = Store::load(path);
    let store = Arc::new(store);

    let (writer, drain) = spawn(Arc::clone(&store), |_| {}).unwrap();

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let store_bg = Arc::clone(&store);
    let handle = std::thread::spawn(move || {
        store_bg.update(|prefs| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(BOUND).unwrap();
            prefs.theme = Theme::Light;
        }).unwrap();
        done_tx.send(()).unwrap();
    });

    entered_rx.recv_timeout(BOUND).unwrap();

    let started = Instant::now();
    assert!(writer.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Dark)));
    assert!(started.elapsed() < Duration::from_millis(200), "writer.send must not block");

    release_tx.send(()).unwrap();
    done_rx.recv_timeout(BOUND).unwrap();
    handle.join().unwrap();

    writer.close();
    let res = drain.wait(BOUND);
    assert!(res.finished);
    assert_eq!(store.get().preferences.theme, Theme::Dark);
}

#[test]
fn refused_edit_reports_once_and_counts_unseen_when_unacknowledged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let (store, _) = Store::load(path.clone());
    let store = Arc::new(store);

    let (refused_tx, refused_rx) = mpsc::channel::<String>();
    let (writer, drain) = spawn(Arc::clone(&store), move |msg| {
        refused_tx.send(msg).unwrap();
    })
    .unwrap();

    assert!(writer.send_stamped(PreferenceField::Languages, languages_now(), Box::new(|prefs| prefs.source = Language::En)));
    writer.close();

    let res = drain.wait(BOUND);
    assert!(res.finished);
    assert_eq!(res.unseen_refusals, 1);

    let msg = refused_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_ne!(msg, "");
    assert!(refused_rx.try_recv().is_err(), "refused callback must run once");
    assert!(!path.exists(), "file must remain unchanged on refusal");
}

#[test]
fn drain_wait_times_out_when_store_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let (store, _) = Store::load(path);
    let store = Arc::new(store);

    let (writer, drain) = spawn(Arc::clone(&store), |_| {}).unwrap();

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let store_bg = Arc::clone(&store);
    let handle = std::thread::spawn(move || {
        store_bg.update(|prefs| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(BOUND).unwrap();
            prefs.theme = Theme::Light;
        }).unwrap();
        done_tx.send(()).unwrap();
    });

    entered_rx.recv_timeout(BOUND).unwrap();
    assert!(writer.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Dark)));
    writer.close();

    let started = Instant::now();
    let res = drain.wait(Duration::from_millis(200));
    assert!(!res.finished);
    assert!(started.elapsed() < Duration::from_secs(1));

    release_tx.send(()).unwrap();
    done_rx.recv_timeout(BOUND).unwrap();
    handle.join().unwrap();
}

#[test]
fn store_close_blocks_future_updates_and_waits_for_in_flight_update() {
    // (1) Idle store: close returns true and subsequent update returns Closed without writing.
    let dir1 = tempfile::tempdir().unwrap();
    let path1 = dir1.path().join("preferences.json");
    let (store1, _) = Store::load(path1.clone());
    assert!(store1.close(Duration::from_secs(1)));
    assert!(matches!(store1.update(|prefs| prefs.theme = Theme::Dark), Err(PreferencesError::Closed)));
    assert!(!path1.exists());

    // (2) In-flight update: close times out while held, then succeeds after release.
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = dir2.path().join("preferences.json");
    let (store2, _) = Store::load(path2);
    let store2 = Arc::new(store2);

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let store_bg = Arc::clone(&store2);
    let handle = std::thread::spawn(move || {
        store_bg.update(|prefs| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(BOUND).unwrap();
            prefs.theme = Theme::Dark;
        }).unwrap();
        done_tx.send(()).unwrap();
    });

    entered_rx.recv_timeout(BOUND).unwrap();

    let started = Instant::now();
    assert!(!store2.close(Duration::from_millis(200)));
    assert!(started.elapsed() < Duration::from_secs(1));

    release_tx.send(()).unwrap();
    done_rx.recv_timeout(BOUND).unwrap();
    handle.join().unwrap();

    assert!(store2.close(Duration::from_secs(1)));
}

#[test]
fn spawn_with_ack_calls_callback_once_per_edit_in_order_and_tracks_acknowledgement() {
    let dir1 = tempfile::tempdir().unwrap();
    let (store1, problem1) = Store::load(dir1.path().join("preferences.json"));
    assert!(problem1.is_none());
    let store1 = Arc::new(store1);

    let (tx1, rx1) = mpsc::channel();
    let (writer1, drain1) = spawn_with_ack(Arc::clone(&store1), move |_field, _baseline, res| {
        tx1.send(res).unwrap();
    })
    .unwrap();

    // 1. No-op (theme set to its current Auto), 2. Refused (source non-Japanese), 3. Change (theme Dark).
    assert!(writer1.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Auto)));
    assert!(writer1.send_stamped(PreferenceField::Languages, languages_now(), Box::new(|prefs| prefs.source = Language::En)));
    assert!(writer1.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Dark)));
    writer1.close();

    let first = rx1.recv_timeout(BOUND).unwrap().expect("no-op edit must report Ok");
    assert_eq!(first.revision, 1);
    assert_eq!(first.preferences.theme, Theme::Auto);
    let (msg, _unseen_ack) = rx1.recv_timeout(BOUND).unwrap().expect_err("refused edit must report Err");
    assert_ne!(msg.get(), "");
    let third = rx1.recv_timeout(BOUND).unwrap().expect("valid change must report Ok");
    assert_eq!(third.revision, 2);
    assert_eq!(third.preferences.theme, Theme::Dark);
    assert!(rx1.try_recv().is_err(), "callback must run once per edit");

    let res1 = drain1.wait(BOUND);
    assert!(res1.finished);
    assert_eq!(res1.unseen_refusals, 1);
    assert_eq!(store1.get().preferences.theme, Theme::Dark);

    // Same sequence, this time acknowledging the refusal.
    let dir2 = tempfile::tempdir().unwrap();
    let (store2, problem2) = Store::load(dir2.path().join("preferences.json"));
    assert!(problem2.is_none());
    let store2 = Arc::new(store2);

    let (tx2, rx2) = mpsc::channel();
    let (writer2, drain2) = spawn_with_ack(Arc::clone(&store2), move |_field, _baseline, res| {
        tx2.send(res).unwrap();
    })
    .unwrap();

    assert!(writer2.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Auto)));
    assert!(writer2.send_stamped(PreferenceField::Languages, languages_now(), Box::new(|prefs| prefs.source = Language::En)));
    assert!(writer2.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Dark)));
    writer2.close();

    let first2 = rx2.recv_timeout(BOUND).unwrap().expect("no-op edit must report Ok");
    assert_eq!(first2.revision, 1);
    let (_msg2, ack) = rx2.recv_timeout(BOUND).unwrap().expect_err("refused edit must report Err");
    ack.acknowledge();
    let third2 = rx2.recv_timeout(BOUND).unwrap().expect("valid change must report Ok");
    assert_eq!(third2.revision, 2);
    assert_eq!(third2.preferences.theme, Theme::Dark);
    assert!(rx2.try_recv().is_err(), "callback must run once per edit");

    let res2 = drain2.wait(BOUND);
    assert!(res2.finished);
    assert_eq!(res2.unseen_refusals, 0);
}

#[test]
fn writer_send_returns_true_while_open_and_false_after_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let (store, _) = Store::load(path);
    let store = Arc::new(store);

    let (writer, drain) = spawn(Arc::clone(&store), |_| {}).unwrap();
    assert!(writer.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Dark)));
    writer.close();
    assert!(!writer.send(PreferenceField::Theme, Box::new(|prefs| prefs.theme = Theme::Light)));

    let res = drain.wait(BOUND);
    assert!(res.finished);
    assert_eq!(store.get().preferences.theme, Theme::Dark);
}
