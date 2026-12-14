//! Window language-switch and Save-claim/held-header invariants.
//!
//! Uses a single `#[test]` because `slint::platform::set_platform` can only be
//! called once per process.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use manga_lens_app::view;
use manga_lens_app::window::{self, Captions, Shared, SharedState};
use manga_lens_core::gguf::{Gguf, Header, Stamp};
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_core::paths::Layout;
use manga_lens_core::preferences::{self, Preferences};
use manga_lens_core::settings::{Draft, Field, Issue};
use manga_lens_core::workers::WorkerId;
use manga_lens_ui::AppWindow;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, Model, PlatformError};
use tokio_util::sync::CancellationToken;

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn two_lang(vi: &'static str, en: &'static str) -> Msg {
    Msg::capture(move || match i18n::current() {
        Lang::Vi => vi.to_owned(),
        Lang::En => en.to_owned(),
    })
}

fn make_snapshot(state: &SharedState) -> preferences::Shared {
    let revision = window::shared(state).shown_preferences.revision + 1;
    preferences::Shared {
        preferences: Preferences::default(),
        revision,
        ..preferences::Shared::default()
    }
}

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
#[expect(clippy::too_many_lines, reason = "a Slint platform can be set once per process, so every step shares one test")]
fn window_language_and_save_invariants() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));

    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    let temp = tempfile::tempdir().unwrap();
    let layout = Layout::new(temp.path().to_path_buf());
    window::init(&app, &layout, "test");

    let translator_idx = view::strip_index(WorkerId::Translator);

    // Record the default English translate-stage name before any chip is shown.
    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    let generic_stage_en = app
        .get_stages()
        .row_data(translator_idx)
        .unwrap()
        .name
        .to_string();

    // API translator chip keeps its own caption across show_running(Captions::reloading()) and relabel.
    i18n::set(Lang::Vi);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    let chip_caption = two_lang("Máy chủ dịch VI", "API translator EN");
    window::show_api_translator_chip(&app, Some(&chip_caption));
    window::show_running(&app, &state, &Captions::reloading());

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));

    assert!(
        app.get_api_running(),
        "api_running must stay true after show_running(reloading) and relabel"
    );
    let stage_name = app
        .get_stages()
        .row_data(translator_idx)
        .unwrap()
        .name
        .to_string();
    assert_eq!(
        stage_name, "API translator EN",
        "translator stage row must show the English chip caption after relabel"
    );
    assert!(!stage_name.is_empty(), "translator stage row name must not be empty");
    assert_ne!(
        stage_name, generic_stage_en,
        "translator stage row name must not revert to the generic stage name while chip is active"
    );

    window::show_api_translator_chip(&app, None);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert!(
        !app.get_api_running(),
        "api_running must be false after clearing the chip and relabeling"
    );
    assert_eq!(
        app.get_stages().row_data(translator_idx).unwrap().name.as_str(),
        generic_stage_en.as_str(),
        "clearing the chip and relabeling must restore the generic English translate-stage name"
    );

    // claim_save clears kept Save field errors so relabel does not resurrect them.
    window::show_save_issues(
        &app,
        vec![Issue {
            field: Field::ApiCap,
            message: two_lang("Lỗi trần token VI", "Token cap error EN"),
        }],
    );
    assert_eq!(
        app.get_api_cap_error().as_str(),
        "Token cap error EN",
        "show_save_issues must display the ApiCap issue"
    );

    window::claim_save(&app, &state, CancellationToken::new());
    assert!(
        window::shared(&state).save_cancel.is_some(),
        "claim_save must set shared.save_cancel"
    );
    assert!(
        app.get_api_cap_error().is_empty(),
        "claim_save must clear api_cap_error"
    );

    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert!(
        app.get_api_cap_error().is_empty(),
        "relabel after claim_save must not bring the old api_cap_error back"
    );
    window::shared(&state).save_cancel = None;

    // Saved GGUF header held while a Save owns the form is applied on release_form only if still valid.
    let path_a = PathBuf::from("C:/m/model-a.gguf");
    let path_b = PathBuf::from("C:/m/model-b.gguf");
    let gguf_a = sample_gguf(path_a.clone(), sample_stamp(4_000_000_000, 10_000));
    let gguf_b = sample_gguf(path_b.clone(), sample_stamp(3_200_000_000, 30_000));
    let header_a = sample_header("Model A Saved", 4_000_000_000);

    // Held while save_cancel is Some, then applied on release_form.
    {
        let mut guard = window::shared(&state);
        guard.form_loaded = true;
        guard.stale_gguf = false;
        guard.saved = Some(Draft { gguf: Some(path_a.clone()), ..Draft::default() });
        guard.gguf = Some(path_a.clone());
        guard.saved_gguf = Some(gguf_a.clone());
        guard.saved_header = None;
        guard.save_cancel = Some(CancellationToken::new());
    }
    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());
    assert!(
        window::shared(&state).saved_header.is_none(),
        "saved_header must stay None while Save holds the form"
    );

    window::shared(&state).save_cancel = None;
    window::release_form(&app, &state);
    {
        let guard = window::shared(&state);
        let applied = guard.saved_header.as_ref();
        assert!(
            applied.is_some(),
            "release_form must apply the held saved_header when saved_gguf is unchanged and not stale"
        );
        let applied = applied.unwrap();
        assert_eq!(applied.path, gguf_a.path, "applied saved_header must have the same path");
        assert_eq!(applied.stamp, gguf_a.stamp, "applied saved_header must have the same stamp");
    }

    // Held, then saved_gguf changes to another file before release -> stays None.
    {
        let mut guard = window::shared(&state);
        guard.form_loaded = true;
        guard.stale_gguf = false;
        guard.saved = Some(Draft { gguf: Some(path_a.clone()), ..Draft::default() });
        guard.gguf = Some(path_a.clone());
        guard.saved_gguf = Some(gguf_a.clone());
        guard.saved_header = None;
        guard.save_cancel = Some(CancellationToken::new());
    }
    window::apply_saved_header(&app, &state, gguf_a.clone(), header_a.clone());
    {
        let mut guard = window::shared(&state);
        guard.saved_gguf = Some(gguf_b);
        guard.save_cancel = None;
    }
    window::release_form(&app, &state);
    assert!(
        window::shared(&state).saved_header.is_none(),
        "release_form must not apply held saved_header after saved_gguf changed to another file"
    );

    // Held, then stale_gguf becomes true before release -> stays None.
    {
        let mut guard = window::shared(&state);
        guard.form_loaded = true;
        guard.stale_gguf = false;
        guard.saved = Some(Draft { gguf: Some(path_a.clone()), ..Draft::default() });
        guard.gguf = Some(path_a);
        guard.saved_gguf = Some(gguf_a.clone());
        guard.saved_header = None;
        guard.save_cancel = Some(CancellationToken::new());
    }
    window::apply_saved_header(&app, &state, gguf_a, header_a);
    {
        let mut guard = window::shared(&state);
        guard.stale_gguf = true;
        guard.save_cancel = None;
    }
    window::release_form(&app, &state);
    assert!(
        window::shared(&state).saved_header.is_none(),
        "release_form must not apply held saved_header when stale_gguf is true"
    );
}
