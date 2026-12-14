//! Saved GGUF header read and drawing / staleness invariants.
//!
//! Uses a single `#[test]`
//! because `i_slint_backend_testing::init_no_event_loop()` can only be called
//! once per process.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use manga_lens_app::window::{
    self, AfterSave, HeldGguf, Inspected, LatestPick, Shared, SharedState,
};
use manga_lens_core::gguf::{Gguf, GgufError, Header, Stamp};
use manga_lens_core::i18n;
use manga_lens_core::settings::Draft;
use manga_lens_ui::AppWindow;
use slint::{ComponentHandle, SharedString};
use tokio_util::sync::CancellationToken;

fn sample_header(name: &str, bytes: u64) -> Header {
    Header {
        architecture: "qwen3".to_owned(),
        name: name.to_owned(),
        context_length: 8192,
        template_sha256: "0".repeat(64),
        tensors: 100,
        quantization: Some("Q4_K_M"),
        bytes,
    }
}

fn sample_stamp(bytes: u64, modified_ns: u64) -> Stamp {
    Stamp {
        bytes,
        modified_ns: Some(modified_ns),
        created_ns: Some(1_000_000),
    }
}

fn sample_gguf(path: PathBuf, stamp: Stamp) -> Gguf {
    Gguf {
        path,
        sha256: "0".repeat(64),
        stamp,
        context_length: 8192,
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "Slint testing backend can only be initialized once per process, so every C.2-C.4 case shares one test")]
fn saved_gguf_header_drawing_and_staleness_invariants() {
    i_slint_backend_testing::init_no_event_loop();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    i18n::set(i18n::Lang::Vi);

    let path_a = PathBuf::from("C:/m/model-a.gguf");
    let path_b = PathBuf::from("C:/m/model-b.gguf");
    let stamp_a = sample_stamp(4_000_000_000, 10_000);
    let stamp_a_other = sample_stamp(4_000_000_128, 20_000);
    let stamp_b = sample_stamp(3_200_000_000, 30_000);

    let gguf_a = sample_gguf(path_a.clone(), stamp_a);
    let header_a = sample_header("Model A Saved", 4_000_000_000);
    let header_a_other = sample_header("Model A Stale Pick", 4_000_000_128);
    let header_b = sample_header("Model B Picked", 3_200_000_000);

    let state: SharedState = Arc::new(Mutex::new(Shared {
        saved: Some(Draft { gguf: Some(path_a.clone()), ..Draft::default() }),
        saved_gguf: Some(gguf_a.clone()),
        ..Shared::default()
    }));

    // 1. Does not draw and leaves saved_header unchanged when form_loaded is false.
    window::shared(&state).gguf = Some(path_a.clone());
    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());
    assert!(app.get_gguf_detail().is_empty(), "must not draw before form_loaded");
    assert!(window::shared(&state).saved_header.is_none(), "saved_header must stay None before form_loaded");

    // Load the form with show_saved.
    window::show_saved(&app, &state);
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert!(app.get_gguf_detail().is_empty());

    // 2. Does not draw and leaves saved_header unchanged when stale_gguf is true.
    window::shared(&state).stale_gguf = true;
    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());
    assert!(app.get_gguf_detail().is_empty(), "must not draw when stale_gguf is true");
    assert!(window::shared(&state).saved_header.is_none(), "saved_header must stay None when stale_gguf is true");
    window::shared(&state).stale_gguf = false;

    // 3. Does not draw and leaves saved_header unchanged when saved_gguf stamp differs.
    let gguf_a_different_stamp = sample_gguf(path_a.clone(), stamp_a_other);
    window::apply_saved_header(&app, &state, gguf_a_different_stamp, header_a.clone());
    assert!(app.get_gguf_detail().is_empty(), "must not draw when saved_gguf stamp differs");
    assert!(window::shared(&state).saved_header.is_none(), "saved_header must stay None when saved_gguf stamp differs");

    // 4. Does not draw and leaves saved_header unchanged when a Save owns the form (save_cancel Some).
    window::shared(&state).save_cancel = Some(CancellationToken::new());
    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());
    assert!(app.get_gguf_detail().is_empty(), "must not draw while save_cancel is Some");
    assert!(window::shared(&state).saved_header.is_none(), "saved_header must stay None while save_cancel is Some");
    window::shared(&state).save_cancel = None;

    // 5. Does not draw A's detail when form gguf is another path (path_b).
    window::shared(&state).gguf = Some(path_b.clone());
    window::show_gguf(&app, &state);
    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());
    assert_eq!(app.get_gguf_name().as_str(), "model-b.gguf");
    assert!(app.get_gguf_detail().is_empty(), "must not draw saved A's detail onto form B");
    window::shared(&state).saved_header = None;
    window::shared(&state).gguf = Some(path_a.clone());
    window::show_gguf(&app, &state);

    // 6. apply_saved_header draws the detail when form gguf == saved path, stamp matches saved_gguf,
    //    form_loaded, no Save, !stale; and never changes inspected, form fields, save-failure, or latest_pick.
    let sentinel_inspected = Inspected {
        path: path_b.clone(),
        header: header_b.clone(),
        stamp: stamp_b,
    };
    {
        let mut guard = window::shared(&state);
        guard.inspected = Some(sentinel_inspected);
    }
    let sentinel_pick_id = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    app.set_context_size(SharedString::from("4321"));
    app.set_max_tokens(SharedString::from("654"));
    app.set_temperature(SharedString::from("0.42"));
    app.set_save_failure(SharedString::from("Existing failure text"));

    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());

    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert!(app.get_gguf_detail().contains("Model A Saved"), "apply_saved_header must draw the saved detail");
    assert_eq!(app.get_context_size().as_str(), "4321", "apply_saved_header must not change context_size");
    assert_eq!(app.get_max_tokens().as_str(), "654", "apply_saved_header must not change max_tokens");
    assert_eq!(app.get_temperature().as_str(), "0.42", "apply_saved_header must not change temperature");
    assert_eq!(app.get_save_failure().as_str(), "Existing failure text", "apply_saved_header must not change save-failure");
    {
        let guard = window::shared(&state);
        assert_eq!(
            guard.inspected.as_ref().map(|i| (&i.path, &i.header, i.stamp)),
            Some((&path_b, &header_b, stamp_b)),
            "apply_saved_header must never change inspected"
        );
        assert_eq!(guard.latest_pick, LatestPick::Path(path_b.clone()), "apply_saved_header must never change latest_pick");
        assert_eq!(guard.latest_pick_id, sentinel_pick_id);
        assert_eq!(
            guard.saved_header.as_ref().map(|h| (&h.path, &h.header, h.stamp)),
            Some((&path_a, &header_a, stamp_a)),
            "saved_header must record the saved GGUF header and stamp"
        );
    }
    app.set_save_failure(SharedString::default());

    // 7. Drawing rule: an inspected header whose stamp differs from saved_gguf at the same path
    //    is not drawn. With saved_header present, saved_header is drawn; without saved_header, detail is empty.
    window::shared(&state).inspected = Some(Inspected {
        path: path_a.clone(),
        header: header_a_other.clone(),
        stamp: stamp_a_other,
    });
    window::show_gguf(&app, &state);
    assert!(
        !app.get_gguf_detail().contains("Model A Stale Pick"),
        "inspected header with stamp != saved_gguf.stamp must not be drawn"
    );
    assert!(
        app.get_gguf_detail().contains("Model A Saved"),
        "saved_header matching saved_gguf.stamp must be drawn instead"
    );

    let saved_header_backup = window::shared(&state).saved_header.take();
    window::show_gguf(&app, &state);
    assert!(
        app.get_gguf_detail().is_empty(),
        "with no saved_header and mismatched inspected stamp, gguf-detail must be empty"
    );
    window::shared(&state).saved_header = saved_header_backup;
    window::shared(&state).inspected = None;
    window::show_gguf(&app, &state);
    assert!(app.get_gguf_detail().contains("Model A Saved"));

    // 8. Pick B then Discard -> the saved header of A is drawn again.
    let pick_b = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((header_b.clone(), stamp_b)), pick: Some(pick_b) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "model-b.gguf");
    assert!(app.get_gguf_detail().contains("Model B Picked"));

    assert!(window::discard(&app, &state));
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert!(
        app.get_gguf_detail().contains("Model A Saved"),
        "Discard after picking B must draw the saved header of A again"
    );

    // 9. apply_or_hold_gguf with Ok((header, stamp)) at the saved path with a different stamp sets stale_gguf = true.
    assert!(!window::shared(&state).stale_gguf);
    let pick_a_stale = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a.clone(),
            result: Ok((header_a_other, stamp_a_other)),
            pick: Some(pick_a_stale),
        },
        AfterSave::NotSaving,
    );
    assert!(
        window::shared(&state).stale_gguf,
        "Ok((header, different_stamp)) at saved path must set stale_gguf = true"
    );
    assert!(
        app.get_gguf_detail().is_empty(),
        "stale_gguf = true must hide gguf-detail"
    );

    // 10. apply_or_hold_gguf with Err(Truncated | NotGgufFile | Changed) at the saved path
    //     sets stale_gguf = true and clears inspected/saved_header for that path.
    for err in [GgufError::Truncated, GgufError::NotGgufFile, GgufError::Changed] {
        {
            let mut guard = window::shared(&state);
            guard.stale_gguf = false;
            guard.inspected = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
            guard.saved_header = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
        }
        let pick_err = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
        window::apply_or_hold_gguf(
            &app,
            &state,
            HeldGguf { path: path_a.clone(), result: Err(err), pick: Some(pick_err) },
            AfterSave::NotSaving,
        );
        let guard = window::shared(&state);
        assert!(guard.stale_gguf, "format/changed error at saved path must set stale_gguf = true");
        assert!(guard.inspected.is_none(), "format/changed error at saved path must clear inspected for that path");
        assert!(guard.saved_header.is_none(), "format/changed error at saved path must clear saved_header for that path");
    }

    // 11. Transient Io error (PermissionDenied) at the saved path does NOT set stale_gguf
    //     and does NOT clear saved_header.
    {
        let mut guard = window::shared(&state);
        guard.stale_gguf = false;
        guard.inspected = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
        guard.saved_header = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
    }
    let pick_io = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a,
            result: Err(GgufError::Io(io::Error::from(io::ErrorKind::PermissionDenied))),
            pick: Some(pick_io),
        },
        AfterSave::NotSaving,
    );
    {
        let guard = window::shared(&state);
        assert!(!guard.stale_gguf, "transient PermissionDenied Io error must not set stale_gguf");
        assert!(guard.saved_header.is_some(), "transient PermissionDenied Io error must not clear saved_header");
        assert!(guard.inspected.is_some(), "transient PermissionDenied Io error must not clear inspected");
    }

    // 12. saved_at_pick: an inspection started before or at the last commit
    //     (pick <= saved_at_pick) never marks stale_gguf, even with a different
    //     stamp or content error; a pick taken after does; pick: None never does.
    let path_a = PathBuf::from("C:/m/model-a.gguf");
    let header_a_other = sample_header("Model A Stale Pick", 4_000_000_128);
    let pick_before_commit = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
    {
        let mut guard = window::shared(&state);
        guard.stale_gguf = false;
        guard.saved_at_pick = guard.latest_pick_id;
        guard.saved_header = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
    }
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a.clone(),
            result: Ok((header_a_other.clone(), stamp_a_other)),
            pick: Some(pick_before_commit),
        },
        AfterSave::NotSaving,
    );
    assert!(
        !window::shared(&state).stale_gguf,
        "Ok with different stamp from a pick <= saved_at_pick must not set stale_gguf"
    );

    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a.clone(),
            result: Err(GgufError::Truncated),
            pick: Some(pick_before_commit),
        },
        AfterSave::NotSaving,
    );
    {
        let guard = window::shared(&state);
        assert!(!guard.stale_gguf, "Truncated from a pick <= saved_at_pick must not set stale_gguf");
        assert!(guard.saved_header.is_some(), "Truncated from a pick <= saved_at_pick must keep saved_header");
    }

    let pick_after_commit = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a.clone(),
            result: Ok((header_a_other.clone(), stamp_a_other)),
            pick: Some(pick_after_commit),
        },
        AfterSave::NotSaving,
    );
    assert!(
        window::shared(&state).stale_gguf,
        "Ok with different stamp from a pick > saved_at_pick must set stale_gguf"
    );

    {
        let mut guard = window::shared(&state);
        guard.stale_gguf = false;
        guard.saved_header = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
    }
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a.clone(),
            result: Ok((header_a_other, stamp_a_other)),
            pick: None,
        },
        AfterSave::NotSaving,
    );
    assert!(!window::shared(&state).stale_gguf, "Ok with pick: None must never mark stale_gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf {
            path: path_a.clone(),
            result: Err(GgufError::Truncated),
            pick: None,
        },
        AfterSave::NotSaving,
    );
    {
        let guard = window::shared(&state);
        assert!(!guard.stale_gguf, "Err with pick: None must never mark stale_gguf");
        assert!(guard.saved_header.is_some(), "Err with pick: None must keep saved_header");
    }

    // 13. Every content error after the commit sets stale_gguf = true and clears
    //     inspected/saved_header for the saved path; Cancelled and PermissionDenied do not.
    for err in [
        GgufError::Split,
        GgufError::Template,
        GgufError::Context,
        GgufError::Version,
        GgufError::Invalid(manga_lens_core::text::Text::EmptyTensor),
    ] {
        {
            let mut guard = window::shared(&state);
            guard.stale_gguf = false;
            guard.inspected = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
            guard.saved_header = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
        }
        let pick_err = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
        window::apply_or_hold_gguf(
            &app,
            &state,
            HeldGguf { path: path_a.clone(), result: Err(err), pick: Some(pick_err) },
            AfterSave::NotSaving,
        );
        let guard = window::shared(&state);
        assert!(guard.stale_gguf, "content error at saved path must set stale_gguf = true");
        assert!(guard.inspected.is_none(), "content error at saved path must clear inspected");
        assert!(guard.saved_header.is_none(), "content error at saved path must clear saved_header");
    }

    for err in [
        GgufError::Cancelled,
        GgufError::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
    ] {
        {
            let mut guard = window::shared(&state);
            guard.stale_gguf = false;
            guard.inspected = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
            guard.saved_header = Some(Inspected { path: path_a.clone(), header: header_a.clone(), stamp: stamp_a });
        }
        let pick_non_stale = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
        window::apply_or_hold_gguf(
            &app,
            &state,
            HeldGguf { path: path_a.clone(), result: Err(err), pick: Some(pick_non_stale) },
            AfterSave::NotSaving,
        );
        let guard = window::shared(&state);
        assert!(!guard.stale_gguf, "Cancelled / PermissionDenied must not set stale_gguf");
        assert!(guard.inspected.is_some(), "Cancelled / PermissionDenied must not clear inspected");
        assert!(guard.saved_header.is_some(), "Cancelled / PermissionDenied must not clear saved_header");
    }
}
