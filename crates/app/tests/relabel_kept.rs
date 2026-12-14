//! Window relabeling invariants for kept UI state: switching
//! `i18n::set` and calling `window::relabel` redraws stage captions, the API
//! translator chip, in-flight and finished API check state, token usage, and
//! failed-Save field errors without losing or resurrecting state.
//!
//! Uses a single `#[test]` because `slint::platform::set_platform` can only be
//! called once per process.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use manga_lens_app::view;
use manga_lens_app::window::{self, Captions, Shared, SharedState};
use manga_lens_core::api_budget::Usage;
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_core::paths::Layout;
use manga_lens_core::preferences::{self, Preferences};
use manga_lens_core::settings::{Field, Issue};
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

fn sample_usage() -> Usage {
    Usage { used: 1234, held: 56, estimated: true }
}

#[test]
#[expect(clippy::too_many_lines, reason = "a Slint platform can be set once per process, so every step shares one test")]
fn relabel_redraws_kept_window_state_without_losing_or_resurrecting_state() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));

    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    let temp = tempfile::tempdir().unwrap();
    let layout = Layout::new(temp.path().to_path_buf());
    window::init(&app, &layout, "test");

    i18n::set(Lang::Vi);

    // Captions
    let captions = Captions {
        translator: two_lang("Bộ dịch VI", "Translator EN"),
        translator_caution: false,
        detector: two_lang("Bộ tìm chữ VI", "Detector EN"),
        detector_caution: false,
        ocr: two_lang("Bộ OCR VI", "OCR EN"),
        ocr_caution: false,
        restoration: two_lang("Phục hồi nền VI", "Restoration EN"),
    };
    window::show_running(&app, &state, &captions);

    assert_eq!(
        app.get_translator().actual.as_str(),
        "Bộ dịch VI",
        "translator caption must initially render in Vietnamese"
    );
    assert_eq!(
        app.get_detector().actual.as_str(),
        "Bộ tìm chữ VI",
        "detector caption must initially render in Vietnamese"
    );
    assert_eq!(
        app.get_ocr().actual.as_str(),
        "Bộ OCR VI",
        "OCR caption must initially render in Vietnamese"
    );
    assert_eq!(
        app.get_restoration_actual().as_str(),
        "Phục hồi nền VI",
        "restoration caption must initially render in Vietnamese"
    );

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));

    assert_eq!(
        app.get_translator().actual.as_str(),
        "Translator EN",
        "relabel must redraw translator caption in English"
    );
    assert_eq!(
        app.get_detector().actual.as_str(),
        "Detector EN",
        "relabel must redraw detector caption in English"
    );
    assert_eq!(
        app.get_ocr().actual.as_str(),
        "OCR EN",
        "relabel must redraw OCR caption in English"
    );
    assert_eq!(
        app.get_restoration_actual().as_str(),
        "Restoration EN",
        "relabel must redraw restoration caption in English"
    );

    // API translator chip
    i18n::set(Lang::Vi);
    window::show_api_translator_chip(&app, Some(&captions.translator));
    let translator_idx = view::strip_index(WorkerId::Translator);
    assert!(app.get_api_running(), "show_api_translator_chip must set api_running true");
    assert_eq!(
        app.get_stages().row_data(translator_idx).unwrap().name.as_str(),
        "Bộ dịch VI",
        "translator stage row must show the Vietnamese API translator caption"
    );

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert!(
        app.get_api_running(),
        "relabel must keep api_running true when API translator chip is active"
    );
    assert_eq!(
        app.get_stages().row_data(translator_idx).unwrap().name.as_str(),
        "Translator EN",
        "relabel must redraw the translator stage row with the English translator caption"
    );

    // Connection check in flight
    let token = CancellationToken::new();
    window::shared(&state).api_check = Some(token.clone());
    window::show_api_check(&app, 1, Msg::empty());

    i18n::set(Lang::Vi);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert!(
        !token.is_cancelled(),
        "relabel must not cancel an in-flight connection check token"
    );
    assert!(
        window::shared(&state).api_check.is_some(),
        "relabel must keep api_check as Some while a check is in flight"
    );
    assert_eq!(
        app.get_api_check_state(),
        1,
        "relabel must keep api_check_state at 1 (checking)"
    );

    // Finished check result
    i18n::set(Lang::Vi);
    window::show_api_check(&app, 2, two_lang("Kết nối thành công", "Connection succeeded"));
    assert_eq!(
        app.get_api_check_state(),
        2,
        "show_api_check must set api_check_state to 2"
    );
    assert_eq!(
        app.get_api_check_message().as_str(),
        "Kết nối thành công",
        "show_api_check must render the Vietnamese check message"
    );

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert_eq!(
        app.get_api_check_state(),
        2,
        "relabel must preserve api_check_state 2"
    );
    assert_eq!(
        app.get_api_check_message().as_str(),
        "Connection succeeded",
        "relabel must redraw the finished check message in English"
    );

    // Token usage
    i18n::set(Lang::Vi);
    let expected_usage_vi = view::api_usage(sample_usage()).0;
    i18n::set(Lang::En);
    let expected_usage_en = view::api_usage(sample_usage()).0;
    assert_ne!(
        expected_usage_vi, expected_usage_en,
        "Vietnamese and English api_usage strings must differ so relabel is not vacuous"
    );

    i18n::set(Lang::Vi);
    window::show_api_usage(&app, sample_usage());
    assert_eq!(
        app.get_api_usage().as_str(),
        expected_usage_vi,
        "show_api_usage must render the Vietnamese usage line"
    );

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert_eq!(
        app.get_api_usage().as_str(),
        expected_usage_en,
        "relabel must redraw api_usage in English"
    );

    // Failed Save field errors
    i18n::set(Lang::Vi);
    window::show_save_issues(
        &app,
        vec![Issue {
            field: Field::ApiCap,
            message: two_lang("Giới hạn ngày không hợp lệ", "Invalid daily cap"),
        }],
    );
    assert_eq!(
        app.get_api_cap_error().as_str(),
        "Giới hạn ngày không hợp lệ",
        "show_save_issues must display the Vietnamese ApiCap error"
    );

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert_eq!(
        app.get_api_cap_error().as_str(),
        "Invalid daily cap",
        "relabel to English must redraw ApiCap error without wiping it"
    );

    i18n::set(Lang::Vi);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert_eq!(
        app.get_api_cap_error().as_str(),
        "Giới hạn ngày không hợp lệ",
        "relabel back to Vietnamese must redraw the Vietnamese ApiCap error"
    );

    window::refresh(&app, &state);
    assert_eq!(
        app.get_api_cap_error().as_str(),
        "",
        "window::refresh (form edit) must clear the failed-Save ApiCap error"
    );

    i18n::set(Lang::En);
    window::relabel(&app, &layout, &state, make_snapshot(&state));
    assert_eq!(
        app.get_api_cap_error().as_str(),
        "",
        "relabel after window::refresh must not bring back the cleared ApiCap error"
    );
}
