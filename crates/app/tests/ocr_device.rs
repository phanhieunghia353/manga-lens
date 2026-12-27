//! OCR catalog order, CPU notes, and window device/alarm behavior.
//!
//! Uses a single `#[test]` for everything that touches the window or `i18n::set`,
//! because `i_slint_backend_testing::init_no_event_loop()` can only be called
//! once per process and `i18n::set` is process-wide.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use manga_lens_app::view;
use manga_lens_app::window::{self, Captions, Shared, SharedState};
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_core::paths::Layout;
use manga_lens_core::settings::{Draft, Field, Ocr};
use manga_lens_ui::{AppWindow, StageSetting, Tone};
use slint::{ComponentHandle, Model};

#[test]
fn ocr_catalog_order_starts_with_nar_r16() {
    assert_eq!(view::OCRS, [Ocr::NarR16, Ocr::CharSpotSmall, Ocr::MangaOcr]);
}

#[test]
fn ocr_catalog_captions_cpu_notes_and_window_device_alarm() {
    i_slint_backend_testing::init_no_event_loop();

    let app = AppWindow::new().expect("window creates");
    app.show().expect("window shows");

    let temp = tempfile::tempdir().expect("tempdir creates");
    let layout = Layout::new(temp.path().to_path_buf());

    // 1. OCR catalog titles, default prefix, and non-commercial notes in Vietnamese.
    i18n::set(Lang::Vi);
    window::init(&app, &layout, "test");
    let vi_options: Vec<_> = app.get_ocr_options().iter().collect();
    let vi_titles: Vec<&str> = vi_options.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(vi_titles, ["NAR R16", "CharSpot small", "Manga OCR"]);

    let [nar_vi, charspot_vi, manga_vi] = vi_options.as_slice() else {
        panic!("expected 3 OCR options");
    };
    assert!(nar_vi.caption.starts_with("Mặc định."), "{}", nar_vi.caption);
    assert!(!charspot_vi.caption.starts_with("Mặc định."), "{}", charspot_vi.caption);
    assert!(!manga_vi.caption.starts_with("Mặc định."), "{}", manga_vi.caption);
    assert!(nar_vi.caption.contains("phi thương mại"), "{}", nar_vi.caption);
    assert!(charspot_vi.caption.contains("phi thương mại"), "{}", charspot_vi.caption);

    assert_eq!(view::ocr_cpu_note(Ocr::MangaOcr), ("Manga OCR chỉ chạy CPU".to_owned(), false));
    assert_eq!(view::ocr_cpu_note(Ocr::NarR16), ("không có GPU dùng được".to_owned(), true));
    assert_eq!(view::ocr_cpu_note(Ocr::CharSpotSmall), ("không có GPU dùng được".to_owned(), true));

    // 2. OCR catalog captions and CPU note in English.
    i18n::set(Lang::En);
    window::init(&app, &layout, "test");
    let en_options: Vec<_> = app.get_ocr_options().iter().collect();
    let en_titles: Vec<&str> = en_options.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(en_titles, ["NAR R16", "CharSpot small", "Manga OCR"]);

    let [nar_en, charspot_en, manga_en] = en_options.as_slice() else {
        panic!("expected 3 OCR options");
    };
    assert!(nar_en.caption.starts_with("Default."), "{}", nar_en.caption);
    assert!(!charspot_en.caption.starts_with("Default."), "{}", charspot_en.caption);
    assert!(!manga_en.caption.starts_with("Default."), "{}", manga_en.caption);
    assert!(nar_en.caption.contains("non-commercial"), "{}", nar_en.caption);
    assert!(charspot_en.caption.contains("non-commercial"), "{}", charspot_en.caption);

    assert_eq!(
        view::ocr_cpu_note(Ocr::MangaOcr),
        ("Manga OCR runs on the CPU only".to_owned(), false)
    );

    // 3. Window device segments, GPU alarm on Manga OCR, show_running preservation, and clearing.
    i18n::set(Lang::Vi);
    window::init(&app, &layout, "test");

    let saved_draft = Draft {
        gguf: Some(PathBuf::from("C:/models/translator.gguf")),
        ..Draft::default()
    };
    let state: SharedState = Arc::new(Mutex::new(Shared {
        saved: Some(saved_draft),
        ..Shared::default()
    }));
    window::show_saved(&app, &state);

    let initial_captions = Captions {
        detector: Msg::capture(|| "Detector running".to_owned()).into(),
        ocr: Msg::capture(|| "OCR running initial".to_owned()).into(),
        ..Captions::default()
    };
    window::show_running(&app, &state, &initial_captions);

    // Other two models enable all three device segments.
    for choice in [0, 1] {
        app.set_ocr(StageSetting { choice, device: 0, ..app.get_ocr() });
        window::refresh(&app, &state);
        let devices: Vec<_> = app.get_ocr_devices().iter().collect();
        let enabled: Vec<bool> = devices.iter().map(|seg| seg.enabled).collect();
        assert_eq!(enabled, [true, true, true], "choice={choice}");
    }

    // Manga OCR (choice 2) disables the GPU segment (row 2) while keeping Automatic and CPU enabled.
    app.set_ocr(StageSetting { choice: 2, device: 0, ..app.get_ocr() });
    window::refresh(&app, &state);
    let manga_devices: Vec<_> = app.get_ocr_devices().iter().collect();
    let manga_enabled: Vec<bool> = manga_devices.iter().map(|seg| seg.enabled).collect();
    assert_eq!(manga_enabled, [true, true, false]);

    // Selecting GPU (device 2) with Manga OCR shows the alarm on the OCR row, blocks Save,
    // and leaves the detector row untouched.
    app.set_ocr(StageSetting { choice: 2, device: 2, ..app.get_ocr() });
    window::refresh(&app, &state);

    let expected_vi = "Manga OCR chỉ chạy CPU. Chọn Tự động/CPU hoặc dùng NAR R16 cho GPU.";
    assert_eq!(app.get_ocr().actual.as_str(), expected_vi);
    assert_eq!(app.get_ocr().tone, Tone::Alarm);
    assert!(!app.get_save_blocked().is_empty());
    assert_eq!(app.get_detector().actual.as_str(), "Detector running");
    assert_eq!(app.get_detector().tone, Tone::Normal);

    // Check view::message(&issues, Field::OcrDevice) in English as well.
    let (_, issues) = window::draft(&app, &state);
    i18n::set(Lang::En);
    assert_eq!(
        view::message(&issues, Field::OcrDevice),
        "Manga OCR runs on the CPU only. Choose Automatic or CPU, or use NAR R16 for the GPU."
    );
    i18n::set(Lang::Vi);

    // Calling show_running while the alarm is active keeps the alarm.
    let updated_captions = Captions {
        detector: Msg::capture(|| "Detector running".to_owned()).into(),
        ocr: Msg::capture(|| "OCR running on GPU".to_owned()).into(),
        ..Captions::default()
    };
    window::show_running(&app, &state, &updated_captions);
    assert_eq!(app.get_ocr().actual.as_str(), expected_vi);
    assert_eq!(app.get_ocr().tone, Tone::Alarm);

    // Going back to NAR (choice 0) clears the alarm and restores the running caption.
    app.set_ocr(StageSetting { choice: 0, ..app.get_ocr() });
    window::refresh(&app, &state);
    assert_eq!(app.get_ocr().tone, Tone::Normal);
    assert_eq!(app.get_ocr().actual.as_str(), "OCR running on GPU");
    assert!(app.get_save_blocked().is_empty());
}
