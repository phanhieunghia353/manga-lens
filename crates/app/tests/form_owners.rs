//! Window single-owner invariants for the GGUF
//! lines, stage captions, Discard, consent holds, download line, recovery action,
//! and interface language relabeling.
//!
//! Uses a single `#[test]`
//! because `slint::platform::set_platform` can only be called once per process.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use manga_lens_app::window::{
    self, AfterSave, Captions, DownloadLine, HeldGguf, LatestPick, Recovery, SaveRow, Shared,
    SharedState,
};
use manga_lens_core::i18n::Msg;
use manga_lens_core::gguf;
use manga_lens_core::i18n;
use manga_lens_core::paths::Layout;
use manga_lens_core::preferences::{self, Preferences};
use manga_lens_core::save::StepState as CoreStep;
use manga_lens_core::settings::Draft;
use manga_lens_ui::{AppWindow, StageSetting, Tone};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, PlatformError};
use tokio_util::sync::CancellationToken;

/// Size and times of the fixture file (any value: no saved GGUF shares its path).
const TEST_STAMP: gguf::Stamp = gguf::Stamp { bytes: 1, modified_ns: None, created_ns: None };

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn header(name: &str, quantization: Option<&'static str>, bytes: u64) -> gguf::Header {
    gguf::Header {
        architecture: "qwen3".to_owned(),
        name: name.to_owned(),
        context_length: 8192,
        template_sha256: "0".repeat(64),
        tensors: 100,
        quantization,
        bytes,
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "a Slint platform can be set once per process, so every window case shares one test")]
fn window_form_owners_and_discard_invariants() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));

    let path_a = PathBuf::from("C:/m/model-a.gguf");
    let path_b = PathBuf::from("C:/m/model-b.gguf");
    let header_a = header("Model A Header", Some("Q4_K_M"), 4_000_000_000);
    let header_b = header("Model B Distinctive", Some("Q5_K_M"), 3_200_000_000);

    let state: SharedState = Arc::new(Mutex::new(Shared {
        saved: Some(Draft { gguf: Some(path_a.clone()), ..Draft::default() }),
        ..Shared::default()
    }));
    i18n::set(i18n::Lang::Vi);

    // Before any show_saved, discard returns false and changes nothing.
    let pre_pick = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    assert!(!window::discard(&app, &state), "discard must return false before show_saved");
    assert_eq!(window::shared(&state).latest_pick, LatestPick::Path(path_b.clone()));
    assert_eq!(window::shared(&state).latest_pick_id, pre_pick);
    assert!(window::shared(&state).gguf.is_none());
    assert_eq!(app.get_gguf_name().as_str(), "");

    // (a) Saved A; pick + apply B -> B with B's detail; discard -> A with empty detail;
    // then pick + apply A -> A with A's detail; discard -> A keeps A's detail.
    window::show_saved(&app, &state);
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert!(app.get_gguf_detail().is_empty());

    let pick_b = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(pick_b) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "model-b.gguf");
    assert!(app.get_gguf_detail().contains("Model B Distinctive"));

    assert!(window::discard(&app, &state));
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert!(app.get_gguf_detail().is_empty());

    let pick_a = window::set_latest_pick(&state, LatestPick::Path(path_a.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_a.clone(), result: Ok((header_a.clone(), TEST_STAMP)), pick: Some(pick_a) },
        AfterSave::NotSaving,
    );
    assert!(app.get_gguf_detail().contains("Model A Header"));

    assert!(window::discard(&app, &state));
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert!(app.get_gguf_detail().contains("Model A Header"));

    // (b) Pick B, discard, then apply B with that old pick id -> dropped, still A.
    let old_pick_b = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    assert!(window::discard(&app, &state));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(old_pick_b) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&path_a));

    // Pick B (pending), show_save_failure, discard, then B result with its id -> dropped.
    let pending_b = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::show_save_failure(&app, &state, Msg::capture(|| "x".to_owned()));
    assert!(window::discard(&app, &state));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(pending_b) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "model-a.gguf");
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&path_a));

    // (c)/(j)/(k) Captions: show_running + CTD/GPU alarm + Auto restore + Discard + other stages survive refresh.
    let captions_1 = Captions {
        translator: Msg::capture(|| "TR-RUN".to_owned()).into(),
        detector: Msg::capture(|| "RUN-DET".to_owned()).into(),
        ocr: Msg::capture(|| "OCR-RUN".to_owned()).into(),
        restoration: Msg::capture(|| "REST-RUN".to_owned()).into(),
    };
    window::show_running(&app, &state, &captions_1);
    assert_eq!(app.get_detector().actual.as_str(), "RUN-DET");

    // CTD is choice 1; GPU is device 2. CTD has no GPU support.
    app.set_detector(StageSetting { choice: 1, device: 2, ..app.get_detector() });
    window::refresh(&app, &state);
    assert!(!app.get_detector().actual.is_empty());
    assert_ne!(app.get_detector().actual.as_str(), "RUN-DET");
    assert_eq!(app.get_detector().tone, Tone::Alarm);

    let captions_2 = Captions {
        detector: Msg::capture(|| "RUN-DET-2".to_owned()).into(),
        ..captions_1
    };
    window::show_running(&app, &state, &captions_2);
    assert_eq!(app.get_detector().tone, Tone::Alarm);
    assert_ne!(app.get_detector().actual.as_str(), "RUN-DET-2");

    // Device back to Auto (0) -> stored caption returns.
    app.set_detector(StageSetting { device: 0, ..app.get_detector() });
    window::refresh(&app, &state);
    assert_eq!(app.get_detector().actual.as_str(), "RUN-DET-2");
    assert_eq!(app.get_detector().tone, Tone::Normal);

    // From alarm state, discard + refresh -> stored caption returns.
    app.set_detector(StageSetting { choice: 1, device: 2, ..app.get_detector() });
    window::refresh(&app, &state);
    assert_eq!(app.get_detector().tone, Tone::Alarm);
    assert!(window::discard(&app, &state));
    window::refresh(&app, &state);
    assert_eq!(app.get_detector().actual.as_str(), "RUN-DET-2");
    assert_eq!(app.get_detector().tone, Tone::Normal);
    assert_eq!(app.get_translator().actual.as_str(), "TR-RUN");
    assert_eq!(app.get_ocr().actual.as_str(), "OCR-RUN");
    assert_eq!(app.get_restoration_actual().as_str(), "REST-RUN");

    // (d) Discard is refused with no change while save_cancel or consent_url is set.
    let pick_d = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::shared(&state).save_cancel = Some(CancellationToken::new());
    let snap_name = app.get_gguf_name();
    let snap_detail = app.get_gguf_detail();
    let snap_gguf = window::shared(&state).gguf.clone();
    assert!(!window::discard(&app, &state));
    assert_eq!(app.get_gguf_name(), snap_name);
    assert_eq!(app.get_gguf_detail(), snap_detail);
    assert_eq!(window::shared(&state).gguf, snap_gguf);
    assert_eq!(window::shared(&state).latest_pick_id, pick_d);
    window::shared(&state).save_cancel = None;

    window::shared(&state).consent_url = Some("https://api.example.com/v1/chat/completions".to_owned());
    assert!(!window::discard(&app, &state));
    assert_eq!(app.get_gguf_name(), snap_name);
    assert_eq!(app.get_gguf_detail(), snap_detail);
    assert_eq!(window::shared(&state).gguf, snap_gguf);
    assert_eq!(window::shared(&state).latest_pick_id, pick_d);
    window::shared(&state).consent_url = None;
    assert!(window::discard(&app, &state));

    // (e) Finished download pick survives Discard and still lands.
    assert!(window::try_begin_download(&app, &state));
    let dl_target = PathBuf::from("C:/m/downloaded-e.gguf");
    window::resolve_download_pick(&state, dl_target.clone());
    assert_eq!(window::shared(&state).latest_pick, LatestPick::Downloaded(dl_target.clone()));
    assert!(window::discard(&app, &state));
    assert_eq!(window::shared(&state).latest_pick, LatestPick::Downloaded(dl_target.clone()));
    let dl_pick = window::current_pick(&state);
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: dl_target.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(dl_pick) },
        AfterSave::NotSaving,
    );
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&dl_target));
    assert_eq!(app.get_gguf_name().as_str(), "downloaded-e.gguf");
    window::clear_download_ui(&app, &state);

    // (f) Discard twice produces the exact same form.
    assert!(window::discard(&app, &state));
    let f_name = app.get_gguf_name();
    let f_detail = app.get_gguf_detail();
    let f_det = app.get_detector();
    assert!(window::discard(&app, &state));
    assert_eq!(app.get_gguf_name(), f_name);
    assert_eq!(app.get_gguf_detail(), f_detail);
    assert_eq!(app.get_detector(), f_det);

    // (g) Failed Save rows cleared by Discard; non-Save failure keeps save-failed false.
    window::show_save_failure(&app, &state, Msg::capture(|| "Save failed g".to_owned()));
    window::show_steps(&app, &state, &[(SaveRow::Check, Some(CoreStep::Failed(Msg::capture(|| "boom".to_owned()))))]);
    assert!(app.get_save_failed());
    assert!(window::discard(&app, &state));
    assert!(!app.get_save_failed());
    assert_eq!(window::shared(&state).save_rows.len(), 0);
    window::show_non_save_failure(&app, &state, Msg::capture(|| "bad file".to_owned()));
    assert!(!app.get_save_failed());

    // (h) Consent holds GGUF result; release_form applies it when unblocked, keeps held when save_cancel is set.
    let path_h1 = PathBuf::from("C:/m/consent-h1.gguf");
    let pick_h1 = window::set_latest_pick(&state, LatestPick::Path(path_h1.clone()));
    window::shared(&state).consent_url = Some("https://api.example.com/v1/chat/completions".to_owned());
    let before_h = app.get_gguf_name();
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_h1.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(pick_h1) },
        AfterSave::NotSaving,
    );
    assert!(window::shared(&state).held_gguf.is_some());
    assert_eq!(app.get_gguf_name(), before_h);
    window::shared(&state).consent_url = None;
    window::release_form(&app, &state);
    assert!(window::shared(&state).held_gguf.is_none());
    assert_eq!(app.get_gguf_name().as_str(), "consent-h1.gguf");
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&path_h1));

    let path_h2 = PathBuf::from("C:/m/consent-h2.gguf");
    let pick_h2 = window::set_latest_pick(&state, LatestPick::Path(path_h2.clone()));
    window::shared(&state).consent_url = Some("https://api.example.com/v1/chat/completions".to_owned());
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_h2.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(pick_h2) },
        AfterSave::NotSaving,
    );
    window::shared(&state).consent_url = None;
    window::shared(&state).save_cancel = Some(CancellationToken::new());
    window::release_form(&app, &state);
    assert!(window::shared(&state).held_gguf.is_some());
    window::shared(&state).save_cancel = None;
    window::release_form(&app, &state);
    assert!(window::shared(&state).held_gguf.is_none());
    assert_eq!(window::shared(&state).gguf.as_ref(), Some(&path_h2));

    // (l) Language: GGUF detail and download line follow i18n.
    let path_l = PathBuf::from("C:/m/lang-l.gguf");
    let pick_l = window::set_latest_pick(&state, LatestPick::Path(path_l.clone()));
    let header_l = header("Lang Model", Some("Q4_K_M"), 5_680_522_464);
    i18n::set(i18n::Lang::Vi);
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_l, result: Ok((header_l, TEST_STAMP)), pick: Some(pick_l) },
        AfterSave::NotSaving,
    );
    assert!(app.get_gguf_detail().contains("5,68 GB"));
    i18n::set(i18n::Lang::En);
    window::show_gguf(&app, &state);
    assert!(app.get_gguf_detail().contains("5.68 GB"));

    window::shared(&state).download_line = Some(DownloadLine::Progress {
        name: "Qwen3.5-9B".to_owned(),
        done: 2_100_000_000,
        total: 5_680_522_464,
    });
    i18n::set(i18n::Lang::Vi);
    window::show_download(&app, &state);
    let dl_vi = app.get_download_text();
    assert!(dl_vi.contains("2,1 / 5,7 GB"), "{dl_vi}");
    i18n::set(i18n::Lang::En);
    window::show_download(&app, &state);
    let dl_en = app.get_download_text();
    assert!(dl_en.contains("2.1 / 5.7 GB"), "{dl_en}");
    assert_ne!(dl_vi, dl_en);

    // Recovery
    window::alarm(&app, Msg::capture(|| "m".to_owned()), Recovery::Retry);
    assert_eq!(app.get_recovery_action(), 1);
    window::alarm(&app, Msg::capture(|| "m".to_owned()), Recovery::Restart);
    assert_eq!(app.get_recovery_action(), 2);
    window::alarm(&app, Msg::capture(|| "m".to_owned()), Recovery::None);
    assert_eq!(app.get_recovery_action(), 0);

    // Clearing inspected and refreshing clears gguf-detail.
    assert!(!app.get_gguf_detail().is_empty());
    window::shared(&state).inspected = None;
    window::refresh(&app, &state);
    assert!(app.get_gguf_detail().is_empty());

    // Re-inspecting the form's own GGUF keeps edited token limits; picking C resets them.
    window::show_saved(&app, &state);
    let pick_b_f5 = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(pick_b_f5) },
        AfterSave::NotSaving,
    );
    assert_ne!(app.get_context_size().as_str(), "");
    assert_ne!(app.get_max_tokens().as_str(), "");
    assert_ne!(app.get_context_size().as_str(), "1234");
    assert_ne!(app.get_max_tokens().as_str(), "321");

    app.set_context_size(slint::SharedString::from("1234"));
    app.set_max_tokens(slint::SharedString::from("321"));

    let pick_b_again = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b.clone(), result: Ok((header_b.clone(), TEST_STAMP)), pick: Some(pick_b_again) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_context_size().as_str(), "1234");
    assert_eq!(app.get_max_tokens().as_str(), "321");

    let path_c = PathBuf::from("C:/m/model-c.gguf");
    let header_c = header("Model C", Some("Q4_K_M"), 2_000_000_000);
    let pick_c = window::set_latest_pick(&state, LatestPick::Path(path_c.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_c.clone(), result: Ok((header_c.clone(), TEST_STAMP)), pick: Some(pick_c) },
        AfterSave::NotSaving,
    );
    assert_ne!(app.get_context_size().as_str(), "1234");
    assert_ne!(app.get_max_tokens().as_str(), "321");
    assert_ne!(app.get_context_size().as_str(), "");
    assert_ne!(app.get_max_tokens().as_str(), "");

    // A pick made BEFORE a Save failure must not clear that failure when its result lands;
    // a NEW pick made AFTER the failure clears save-failure when its result lands.
    window::show_saved(&app, &state);
    let id = window::set_latest_pick(&state, LatestPick::Path(path_b.clone()));
    window::show_save_failure(&app, &state, Msg::capture(|| "Save failed (prior pick)".to_owned()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_b, result: Ok((header_b, TEST_STAMP)), pick: Some(id) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "model-b.gguf");
    assert_eq!(app.get_save_failure().as_str(), "Save failed (prior pick)");
    assert!(window::shared(&state).save_failed);
    assert!(app.get_save_failed());

    let id_c = window::set_latest_pick(&state, LatestPick::Path(path_c.clone()));
    window::apply_or_hold_gguf(
        &app,
        &state,
        HeldGguf { path: path_c, result: Ok((header_c, TEST_STAMP)), pick: Some(id_c) },
        AfterSave::NotSaving,
    );
    assert_eq!(app.get_gguf_name().as_str(), "model-c.gguf");
    assert_eq!(app.get_save_failure().as_str(), "");
    assert!(!window::shared(&state).save_failed);
    assert!(!app.get_save_failed());

    // window::relabel redraws the download line in the active interface language.
    let temp = tempfile::tempdir().unwrap();
    let layout = Layout::new(temp.path().to_path_buf());
    let revision = window::shared(&state).shown_preferences.revision + 1;
    let snapshot = preferences::Shared { preferences: Preferences::default(), revision, ..preferences::Shared::default() };
    window::shared(&state).download_line = Some(DownloadLine::Progress {
        name: "Qwen3.5-9B".to_owned(),
        done: 2_100_000_000,
        total: 5_680_522_464,
    });
    i18n::set(i18n::Lang::Vi);
    window::show_download(&app, &state);
    let relabel_dl_vi = app.get_download_text();
    assert!(relabel_dl_vi.contains("2,1 / 5,7 GB"), "{relabel_dl_vi}");
    // relabel redraws kept messages in the new language.
    window::show_last_error(&app, &state, Msg::capture(|| match i18n::current() { i18n::Lang::Vi => "Lỗi cuối", i18n::Lang::En => "Last error" }.to_owned()));
    window::show_log_note(&app, Msg::capture(|| match i18n::current() { i18n::Lang::Vi => "Ghi chú log", i18n::Lang::En => "Log note" }.to_owned()));
    assert_eq!(app.get_last_error().as_str(), "Lỗi cuối");
    assert_eq!(app.get_log_note().as_str(), "Ghi chú log");
    i18n::set(i18n::Lang::En);
    window::relabel(&app, &layout, &state, snapshot);
    let relabel_dl_en = app.get_download_text();
    assert!(relabel_dl_en.contains("2.1 / 5.7 GB"), "{relabel_dl_en}");
    assert_ne!(relabel_dl_vi, relabel_dl_en);
    assert_eq!(app.get_last_error().as_str(), "Last error");
    assert_eq!(app.get_log_note().as_str(), "Log note");

    i18n::set(i18n::Lang::Vi);
}
