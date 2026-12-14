//! `Store` readers (`get()` and `subscribe().borrow()`) must never block while
//! another thread is inside `Store::update`.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use manga_lens_core::preferences::{Store, Theme};

const BOUND: Duration = Duration::from_secs(5);

#[test]
fn readers_do_not_wait_for_blocked_update() {
    let dir = tempfile::tempdir().unwrap();
    let (store, problem) = Store::load(dir.path().join("preferences.json"));
    assert!(problem.is_none());
    let store = Arc::new(store);

    let rx = store.subscribe();
    let initial_rev = store.get().revision;

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let updater_store = Arc::clone(&store);
    let updater = std::thread::spawn(move || {
        updater_store
            .update(|prefs| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(BOUND).unwrap();
                prefs.theme = Theme::Dark;
            })
            .unwrap();
    });

    entered_rx.recv_timeout(BOUND).unwrap();

    let (read_tx, read_rx) = mpsc::sync_channel(1);
    let reader_store = Arc::clone(&store);
    let reader_rx = rx.clone();
    let reader = std::thread::spawn(move || {
        let started = Instant::now();
        let snap_rev = reader_store.get().revision;
        let sub_rev = reader_rx.borrow().revision;
        let elapsed = started.elapsed();
        read_tx.send((snap_rev, sub_rev, elapsed)).unwrap();
    });

    let read_result = read_rx.recv_timeout(Duration::from_secs(1));
    if read_result.is_err() {
        release_tx.send(()).unwrap();
        updater.join().unwrap();
        reader.join().unwrap();
        panic!("store.get() or subscribe().borrow() blocked while update closure was held");
    }

    let (snap_rev, sub_rev, elapsed) = read_result.unwrap();
    reader.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(200),
        "readers must return within 200 ms, took {elapsed:?}"
    );
    assert_eq!(snap_rev, initial_rev);
    assert_eq!(sub_rev, initial_rev);

    release_tx.send(()).unwrap();
    updater.join().unwrap();

    assert_eq!(store.get().revision, initial_rev + 1);
    assert_eq!(store.get().preferences.theme, Theme::Dark);
    assert_eq!(rx.borrow().revision, initial_rev + 1);
}
