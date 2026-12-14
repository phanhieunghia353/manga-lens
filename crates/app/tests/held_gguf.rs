//! A GGUF inspection result that finishes while a Save owns the form is held
//! in `Shared::held_gguf` (newest wins) and applied once the Save ends.
//!
//! Uses a single `#[test]` because `slint::platform::set_platform` can only be
//! called once per process.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use manga_lens_app::window::{self, AfterSave, DownloadRequest, HeldGguf, LatestPick, Shared, SharedState};
use manga_lens_core::i18n::Msg;
use manga_lens_core::gguf;
use manga_lens_core::settings::{Draft, Field, Issue};
use manga_lens_ui::AppWindow;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, PlatformError, SharedString};
use tokio_util::sync::CancellationToken;

/// Size and times of the fixture file (any value: no saved GGUF shares its path).
const TEST_STAMP: gguf::Stamp = gguf::Stamp { bytes: 1, modified_ns: None, created_ns: None };

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn sample_header() -> gguf::Header {
    gguf::Header {
        architecture: "qwen3".to_owned(),
        name: "test-model".to_owned(),
        context_length: 8192,
        template_sha256: "0".repeat(64),
        tensors: 100,
        quantization: Some("Q4_K_M"),
        bytes: 4_000_000_000,
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "a Slint platform can be set once per process, so every step shares one test")]
fn held_gguf_waits_for_save_and_applies_afterward() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));

    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    window::shared(&state).save_cancel = Some(CancellationToken::new());

    let before_name = app.get_gguf_name();
    let before_context = app.get_context_size();
    let before_max_tokens = app.get_max_tokens();
    let before_failure = app.get_save_failure();
    let before_gguf = window::shared(&state).gguf.clone();

    let first_path = PathBuf::from("C:/m/new.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: first_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );

    assert_eq!(app.get_gguf_name(), before_name, "gguf-name must stay unchanged while saving");
    assert_eq!(app.get_context_size(), before_context, "context-size must stay unchanged while saving");
    assert_eq!(app.get_max_tokens(), before_max_tokens, "max-tokens must stay unchanged while saving");
    assert_eq!(app.get_save_failure(), before_failure, "save-failure must stay unchanged while saving");
    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf, before_gguf, "shared.gguf must stay unchanged while saving");
        assert_eq!(
            guard.held_gguf.as_ref().map(|held| &held.path),
            Some(&first_path),
            "shared.held_gguf must hold the first inspected path while saving"
        );
    }

    let second_path = PathBuf::from("C:/m/second.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: second_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );

    assert_eq!(app.get_gguf_name(), before_name, "gguf-name must still be unchanged on second held GGUF");
    assert_eq!(app.get_context_size(), before_context, "context-size must still be unchanged on second held GGUF");
    assert_eq!(app.get_max_tokens(), before_max_tokens, "max-tokens must still be unchanged on second held GGUF");
    assert_eq!(app.get_save_failure(), before_failure, "save-failure must still be unchanged on second held GGUF");
    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf, before_gguf, "shared.gguf must still be unchanged on second held GGUF");
        assert_eq!(
            guard.held_gguf.as_ref().map(|held| &held.path),
            Some(&second_path),
            "shared.held_gguf must overwrite with the newest inspected path"
        );
    }

    let held = {
        let mut guard = window::shared(&state);
        guard.save_cancel = None;
        guard.held_gguf.take().expect("held_gguf must be present before draining at Save end")
    };
    window::apply_or_hold_gguf(&app, &state, held, AfterSave::Ok);

    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf.as_ref(), Some(&second_path), "shared.gguf must update to the second path after Save ends");
        assert!(guard.held_gguf.is_none(), "shared.held_gguf must be empty after draining");
    }
    assert_eq!(app.get_gguf_name().as_str(), "second.gguf", "gguf-name must show the second file name after Save ends");
    assert!(!app.get_context_size().is_empty(), "context-size must be populated after applying held GGUF");
    assert!(!app.get_max_tokens().is_empty(), "max-tokens must be populated after applying held GGUF");
    assert!(app.get_save_failure().is_empty(), "save-failure must stay empty after applying valid held GGUF");

    window::shared(&state).save_cancel = Some(CancellationToken::new());
    let err_path = PathBuf::from("C:/m/bad.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: err_path.clone(), result: Err(gguf::GgufError::Version), pick: None },
        AfterSave::NotSaving,
    );

    assert!(app.get_save_failure().is_empty(), "save-failure must stay empty while saving");
    {
        let guard = window::shared(&state);
        assert_eq!(
            guard.held_gguf.as_ref().map(|held| &held.path),
            Some(&err_path),
            "shared.held_gguf must hold the failed inspection path while saving"
        );
        assert!(
            matches!(guard.held_gguf.as_ref().map(|held| &held.result), Some(Err(gguf::GgufError::Version))),
            "shared.held_gguf must hold the inspection error while saving"
        );
    }

    let held_err = {
        let mut guard = window::shared(&state);
        guard.save_cancel = None;
        guard.held_gguf.take().expect("held_gguf error must be present before draining at Save end")
    };
    window::apply_or_hold_gguf(&app, &state, held_err, AfterSave::Ok);

    assert!(
        !app.get_save_failure().is_empty(),
        "save-failure must show the held inspection error after Save ends"
    );
    assert!(
        window::shared(&state).held_gguf.is_none(),
        "shared.held_gguf must be empty after draining the error"
    );

    let save_error = "Lưu cấu hình thất bại";
    app.set_save_failure(SharedString::from(save_error));
    window::shared(&state).save_cancel = Some(CancellationToken::new());
    let third_path = PathBuf::from("C:/m/third.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: third_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    let held_after_fail = {
        let mut guard = window::shared(&state);
        guard.save_cancel = None;
        guard.held_gguf.take().expect("held_gguf must be present before draining after failed Save")
    };
    window::apply_or_hold_gguf(&app, &state, held_after_fail, AfterSave::Failed);

    assert_eq!(
        window::shared(&state).gguf.as_ref(),
        Some(&third_path),
        "shared.gguf must update to the third path after failed Save ends"
    );
    assert!(window::shared(&state).held_gguf.is_none(), "shared.held_gguf must be empty after draining");
    assert_eq!(app.get_gguf_name().as_str(), "third.gguf", "gguf-name must show the new file after failed Save");
    assert_eq!(
        app.get_save_failure().as_str(),
        save_error,
        "save-failure must keep the Save error when draining a valid held GGUF after a failed Save"
    );

    window::shared(&state).save_cancel = Some(CancellationToken::new());
    let bad_after_fail = PathBuf::from("C:/m/bad-after-fail.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: bad_after_fail, result: Err(gguf::GgufError::Version), pick: None },
        AfterSave::NotSaving,
    );
    let held_err_after_fail = {
        let mut guard = window::shared(&state);
        guard.save_cancel = None;
        guard.held_gguf.take().expect("held_gguf error must be present before draining after failed Save")
    };
    window::apply_or_hold_gguf(&app, &state, held_err_after_fail, AfterSave::Failed);

    assert_eq!(
        app.get_save_failure().as_str(),
        save_error,
        "save-failure must keep the Save error when draining a held Err after a failed Save"
    );
    assert_eq!(app.get_gguf_name().as_str(), "third.gguf", "gguf-name must still show the previous file");
    assert!(window::shared(&state).held_gguf.is_none(), "shared.held_gguf must be empty after draining");

    // A late NotSaving inspection with Ok header preserves save-failure when save_failed is true, and clears it when save_failed is false.
    window::shared(&state).save_failed = true;
    let fourth_path = PathBuf::from("C:/m/fourth.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: fourth_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "fourth.gguf", "gguf-name must update to the fourth file when NotSaving arrives after a failed Save");
    assert_eq!(
        app.get_save_failure().as_str(),
        save_error,
        "save-failure must keep the Save error when NotSaving arrives while save_failed is true"
    );
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&fourth_path));

    window::shared(&state).save_failed = false;
    let fifth_path = PathBuf::from("C:/m/fifth.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: fifth_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "fifth.gguf", "gguf-name must update to the fifth file when save_failed is false");
    assert!(app.get_save_failure().is_empty(), "save-failure must be cleared by a usable file when save_failed is false");
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&fifth_path));

    // clear_save_failure resets save_failed so a NotSaving Err GGUF shows its file error;
    // show_save_failure sets save_failed so a NotSaving Err GGUF does not replace the Save error.
    window::show_save_failure(&app, &state, Msg::capture(|| (save_error).to_owned()));
    window::clear_save_failure(&app, &state);
    assert!(!window::shared(&state).save_failed, "clear_save_failure must set shared.save_failed to false");
    assert!(app.get_save_failure().is_empty(), "clear_save_failure must clear save-failure");

    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: PathBuf::from("C:/m/l1-bad.gguf"), result: Err(gguf::GgufError::Version), pick: None },
        AfterSave::NotSaving,
    );
    assert!(
        !app.get_save_failure().is_empty(),
        "NotSaving Err GGUF must show its file error when save_failed is false"
    );
    assert_ne!(
        app.get_save_failure().as_str(),
        save_error,
        "save-failure must show the GGUF file error rather than the old Save error"
    );
    assert!(!window::shared(&state).save_failed, "showing a GGUF file error must leave save_failed false");

    window::show_save_failure(&app, &state, Msg::capture(|| (save_error).to_owned()));
    assert!(window::shared(&state).save_failed, "show_save_failure must set shared.save_failed to true");
    assert_eq!(app.get_save_failure().as_str(), save_error);

    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: PathBuf::from("C:/m/l1-bad-after-fail.gguf"), result: Err(gguf::GgufError::Version), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(
        app.get_save_failure().as_str(),
        save_error,
        "NotSaving Err GGUF must not replace the Save error when save_failed is true"
    );
    assert!(window::shared(&state).save_failed, "save_failed must remain true while the Save error is shown");

    // Applying an Ok GGUF with AfterSave::Failed updates gguf-name while preserving backend
    // field issues (e.g. Field::ApiKey); without preserve (save_failed false, NotSaving),
    // refresh_form(..., true) recomputes form issues and clears the backend-only API key error.
    let api_key_issue = "Remove the API key on its own";
    window::show_field_issues(&app, &[Issue { field: Field::ApiKey, message: Msg::capture(|| api_key_issue.to_owned()) }]);
    assert_eq!(app.get_api_key_error().as_str(), api_key_issue);
    window::show_save_failure(&app, &state, Msg::capture(|| (save_error).to_owned()));

    let l2_preserve_path = PathBuf::from("C:/m/l2-preserve.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: l2_preserve_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::Failed,
    );
    assert_eq!(app.get_gguf_name().as_str(), "l2-preserve.gguf", "gguf-name must update on AfterSave::Failed");
    assert_eq!(
        app.get_api_key_error().as_str(),
        api_key_issue,
        "api-key-error must stay shown when applying Ok GGUF with AfterSave::Failed"
    );
    assert_eq!(app.get_save_failure().as_str(), save_error);
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&l2_preserve_path));

    window::clear_save_failure(&app, &state);
    assert!(!window::shared(&state).save_failed);
    assert_eq!(app.get_api_key_error().as_str(), api_key_issue);

    let l2_clear_path = PathBuf::from("C:/m/l2-clear.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: l2_clear_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "l2-clear.gguf", "gguf-name must update on AfterSave::NotSaving");
    assert!(
        app.get_api_key_error().is_empty(),
        "without preserve, refresh_form recomputes field issues and clears the backend-only api-key-error"
    );
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&l2_clear_path));

    // Applying a held Ok GGUF with AfterSave::Failed clears stale GGUF-affected field issues (context-error) while keeping api-key-error and save-failure.
    let context_issue = "Context exceeds model limit";
    window::show_field_issues(
        &app,
        &[
            Issue { field: Field::ContextSize, message: Msg::capture(|| context_issue.to_owned()) },
            Issue { field: Field::ApiKey, message: Msg::capture(|| api_key_issue.to_owned()) },
        ],
    );
    assert_eq!(app.get_context_error().as_str(), context_issue);
    assert_eq!(app.get_api_key_error().as_str(), api_key_issue);
    window::show_save_failure(&app, &state, Msg::capture(|| (save_error).to_owned()));

    let m3_path = PathBuf::from("C:/m/m3-recompute.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: m3_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::Failed,
    );
    assert!(app.get_context_error().is_empty(), "context-error must be recomputed and cleared on AfterSave::Failed");
    assert_eq!(app.get_api_key_error().as_str(), api_key_issue, "api-key-error must stay shown on AfterSave::Failed");
    assert_eq!(app.get_save_failure().as_str(), save_error, "save-failure must keep the Save error on AfterSave::Failed");
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&m3_path));

    // Re-applying the same GGUF path already in shared.gguf and shared.saved with AfterSave::Failed keeps backend Field::ContextSize errors (whereas a different path recomputes and clears context-error).
    let n2_path = PathBuf::from("C:/m/n2-same.gguf");
    {
        let mut guard = window::shared(&state);
        guard.gguf = Some(n2_path.clone());
        guard.saved = Some(Draft { gguf: Some(n2_path.clone()), ..Draft::default() });
    }
    window::show_field_issues(&app, &[Issue { field: Field::ContextSize, message: Msg::capture(|| context_issue.to_owned()) }]);
    assert_eq!(app.get_context_error().as_str(), context_issue);
    window::show_save_failure(&app, &state, Msg::capture(|| (save_error).to_owned()));

    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: n2_path.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::Failed,
    );
    assert_eq!(
        app.get_context_error().as_str(),
        context_issue,
        "context-error must stay shown when re-applying the same path already in shared.gguf and shared.saved"
    );
    assert_eq!(app.get_save_failure().as_str(), save_error, "save-failure must keep the Save error on AfterSave::Failed");
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&n2_path));

    // While save_failed is true with latest_pick = Some(path_b), an older NotSaving path_a is dropped while preserving save-failure, and NotSaving path_b clears save-failure, save_failed, and latest_pick.
    window::show_save_failure(&app, &state, Msg::capture(|| (save_error).to_owned()));
    {
        let guard = window::shared(&state);
        assert!(guard.save_failed, "show_save_failure must set save_failed to true");
        assert_eq!(guard.latest_pick, LatestPick::None, "show_save_failure must clear latest_pick");
    }
    let path_a = PathBuf::from("C:/m/n3-old.gguf");
    let path_b = PathBuf::from("C:/m/n3-new.gguf");
    window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));

    // The user picked path_b after path_a, so path_a's late result is superseded and dropped:
    // no form change, and save-failure, save_failed and latest_pick stay as they were.
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_a.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(
        app.get_save_failure().as_str(),
        save_error,
        "older NotSaving path_a must not clear save-failure while latest_pick is path_b"
    );
    assert_eq!(app.get_gguf_name().as_str(), "n2-same.gguf", "a superseded path_a must not change the form");
    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf.as_ref(), Some(&n2_path), "a superseded path_a must not change shared.gguf");
        assert!(guard.save_failed, "save_failed must remain true after older path_a");
        assert_eq!(guard.latest_pick, LatestPick::Path(path_b.clone()), "latest_pick must remain path_b after older path_a");
    }

    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert!(
        app.get_save_failure().is_empty(),
        "NotSaving for latest_pick path_b must clear save-failure"
    );
    assert_eq!(app.get_gguf_name().as_str(), "n3-new.gguf", "gguf-name must update to path_b");
    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf.as_ref(), Some(&path_b), "shared.gguf must update to path_b");
        assert!(!guard.save_failed, "save_failed must be cleared after latest_pick path_b");
        assert_eq!(guard.latest_pick, LatestPick::None, "latest_pick must be consumed after path_b");
    }

    // UI-side download gate blocks manual GGUF picks immediately on click,
    // records early Cancel before the engine attaches a token, and restores on clear.
    window::set_latest_pick(&state, LatestPick::Path(PathBuf::from("C:/m/before-download.gguf")));
    assert!(
        window::pick_gguf_allowed(&app, &state),
        "pick_gguf_allowed must be true before any download begins"
    );

    assert!(
        window::try_begin_download(&app, &state),
        "try_begin_download must succeed when idle"
    );
    assert!(app.get_downloading(), "downloading must be true immediately after try_begin_download");
    {
        let guard = window::shared(&state);
        assert!(guard.download_request.is_active(), "download_request must be active after try_begin_download");
        assert_eq!(guard.latest_pick, LatestPick::Download, "try_begin_download marks a pending download so older inspections are dropped");
    }
    assert!(
        !window::pick_gguf_allowed(&app, &state),
        "pick_gguf_allowed must be false while a download is requested"
    );
    assert!(
        !window::try_begin_download(&app, &state),
        "a second try_begin_download while active must return false"
    );

    // While latest_pick is Download, an Ok result for an older path
    // with AfterSave::NotSaving is dropped; resolve_download_pick turns Download into
    // Path(target), a result for target applies and consumes it, and if the user
    // picked a file before resolve_download_pick runs, the conversion does nothing.
    let older_path = PathBuf::from("C:/m/before-download.gguf");
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: older_path, result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "n3-new.gguf", "older Ok GGUF must be dropped while latest_pick is Download");
    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf.as_ref(), Some(&path_b), "shared.gguf must stay unchanged while latest_pick is Download");
        assert_eq!(guard.latest_pick, LatestPick::Download, "latest_pick must remain Download after dropping older result");
    }

    let download_target = PathBuf::from("C:/m/default-downloaded.gguf");
    window::resolve_download_pick(&state, download_target.clone());
    assert_eq!(
        window::shared(&state).latest_pick,
        LatestPick::Downloaded(download_target.clone()),
        "resolve_download_pick must turn LatestPick::Download into LatestPick::Downloaded(target)"
    );

    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: download_target.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: None },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "default-downloaded.gguf", "result for resolved download target must update the form");
    {
        let guard = window::shared(&state);
        assert_eq!(guard.gguf.as_ref(), Some(&download_target), "shared.gguf must update to resolved download target");
        assert_eq!(guard.latest_pick, LatestPick::None, "applying resolved download target must consume latest_pick");
    }

    window::cancel_download_ui(&state);
    assert_eq!(
        window::shared(&state).download_request,
        DownloadRequest::Cancelling,
        "cancel_download_ui before a token is attached must record DownloadRequest::Cancelling"
    );

    window::clear_download_ui(&app, &state);
    assert!(!app.get_downloading(), "downloading must be false after clear_download_ui");
    assert_eq!(
        window::shared(&state).download_request,
        DownloadRequest::Idle,
        "download_request must be Idle after clear_download_ui"
    );
    assert!(
        window::pick_gguf_allowed(&app, &state),
        "pick_gguf_allowed must be true again after clear_download_ui"
    );

    let user_pick = PathBuf::from("C:/m/user-picked-after.gguf");
    window::set_latest_pick(&state, LatestPick::Path(user_pick.clone()));
    window::resolve_download_pick(&state, PathBuf::from("C:/m/late-download-target.gguf"));
    assert_eq!(
        window::shared(&state).latest_pick,
        LatestPick::Path(user_pick),
        "resolve_download_pick must do nothing when latest_pick is already Path(p)"
    );

    // Pick A, a Save fails while A is still inspecting, pick A
    // again. The first inspection's result is for the older pick: it must not
    // be taken for the new one and must not clear the Save failure.
    let same = PathBuf::from("C:/m/same.gguf");
    window::shared(&state).save_cancel = None;
    window::set_latest_pick(&state, LatestPick::Path(same.clone()));
    let first = window::current_pick(&state);
    window::show_save_failure(&app, &state, Msg::capture(|| ("Save failed").to_owned()));
    window::set_latest_pick(&state, LatestPick::Path(same.clone()));
    let second = window::current_pick(&state);
    assert_ne!(first, second, "a new pick of the same file is a new pick");
    window::apply_or_hold_gguf(&app, &state, HeldGguf { path: same.clone(), result: Ok((sample_header(), TEST_STAMP)), pick: Some(first) }, AfterSave::NotSaving);
    assert_eq!(app.get_save_failure(), "Save failed", "an older pick's result must not clear the Save failure");
    assert_eq!(window::shared(&state).latest_pick, LatestPick::Path(same.clone()), "the new pick is still pending");
    window::apply_or_hold_gguf(&app, &state, HeldGguf { path: same, result: Ok((sample_header(), TEST_STAMP)), pick: Some(second) }, AfterSave::NotSaving);
    assert_eq!(app.get_save_failure(), "", "the new pick's result answers the failure");
    assert_eq!(window::shared(&state).latest_pick, LatestPick::None);

    // A failed Save clears the pending pick, but a pick that a newer action
    // (here a download) replaced stays dropped.
    let older = PathBuf::from("C:/m/older-than-download.gguf");
    let older_pick = window::set_latest_pick(&state, LatestPick::Path(older.clone()));
    assert!(window::try_begin_download(&app, &state));
    window::show_save_failure(&app, &state, Msg::capture(|| ("Save failed again").to_owned()));
    let name_before = app.get_gguf_name();
    window::apply_or_hold_gguf(&app, &state, HeldGguf { path: older, result: Ok((sample_header(), TEST_STAMP)), pick: Some(older_pick) }, AfterSave::NotSaving);
    assert_eq!(app.get_gguf_name(), name_before, "a superseded pick must not fill the form");
    assert_eq!(app.get_save_failure(), "Save failed again");
    window::clear_download_ui(&app, &state);

    // A failed Save keeps a pending pick's id, and Discard then drops that pick.
    window::shared(&state).form_loaded = true;
    window::clear_save_failure(&app, &state);
    let r3_pending = PathBuf::from("C:/m/r3-pending.gguf");
    let r3_pick_id = window::set_latest_pick(&state, LatestPick::Path(r3_pending.clone()));
    window::show_save_failure(&app, &state, Msg::capture(|| ("Save failed").to_owned()));
    {
        let guard = window::shared(&state);
        assert_eq!(guard.latest_pick, LatestPick::Path(r3_pending.clone()));
        assert_eq!(guard.latest_pick_id, r3_pick_id);
        assert!(!guard.pick_after_failure);
    }
    assert!(window::discard(&app, &state));
    {
        let guard = window::shared(&state);
        assert_eq!(guard.latest_pick, LatestPick::None);
        assert_ne!(guard.latest_pick_id, r3_pick_id);
    }
    let name_after_discard = app.get_gguf_name();
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: r3_pending, result: Ok((sample_header(), TEST_STAMP)), pick: Some(r3_pick_id) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name(), name_after_discard, "a pick dropped by Discard must not apply");
}
