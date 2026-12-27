//! Save must lock every draft-editing control on the Model page and in Guide
//! step 1, both for pointer events and for controls that already held keyboard
//! focus when Save started.
//!
//! Uses a single `#[test]` because `slint::platform::set_platform` can only be
//! called once per process and `AppWindow` / `MinimalSoftwareWindow` are
//! thread-local.

use std::cell::Cell;
use std::rc::Rc;

use manga_lens_ui::{AppWindow, Choice, Segment, StageSetting, Tone};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PlatformError, SharedString, VecModel};

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[derive(Clone, Default)]
struct Counters {
    draft_changed: Rc<Cell<usize>>,
    pick_gguf: Rc<Cell<usize>>,
    download_default: Rc<Cell<usize>>,
}

impl Counters {
    fn reset(&self) {
        self.draft_changed.set(0);
        self.pick_gguf.set(0);
        self.download_default.set(0);
    }
}

fn text(value: &str) -> SharedString {
    SharedString::from(value)
}

fn list<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn devices() -> ModelRc<Segment> {
    list(vec![
        Segment { label: text("Tự động"), enabled: true },
        Segment { label: text("CPU"), enabled: true },
        Segment { label: text("GPU"), enabled: true },
    ])
}

fn stage(choice: i32, device: i32) -> StageSetting {
    StageSetting {
        choice,
        device,
        actual: SharedString::default(),
        tone: Tone::Normal,
    }
}

fn populate_catalogs(app: &AppWindow) {
    app.set_api_providers(list(vec![
        Choice { title: text("OpenAI"), caption: SharedString::default(), enabled: true },
        Choice { title: text("OpenRouter"), caption: SharedString::default(), enabled: true },
        Choice { title: text("DeepSeek"), caption: SharedString::default(), enabled: true },
        Choice { title: text("Ollama (trên máy)"), caption: SharedString::default(), enabled: true },
        Choice { title: text("LM Studio (trên máy)"), caption: SharedString::default(), enabled: true },
        Choice { title: text("Tự nhập"), caption: SharedString::default(), enabled: true },
    ]));
    app.set_detector_options(list(vec![
        Choice { title: text("PP-OCRv6 small"), caption: text("Default"), enabled: true },
        Choice { title: text("CTD"), caption: text("CPU only"), enabled: true },
    ]));
    app.set_ocr_options(list(vec![
        Choice { title: text("Manga OCR"), caption: text("Default"), enabled: true },
        Choice { title: text("CharSpot small"), caption: text("Fast"), enabled: true },
        Choice { title: text("NAR R16"), caption: text("Accurate"), enabled: true },
    ]));
    app.set_translator_devices(devices());
    app.set_detector_devices(devices());
    app.set_ocr_devices(devices());
    app.set_restorer_devices(devices());
}

fn click(window: &MinimalSoftwareWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerExited);
    slint::platform::update_timers_and_animations();
}

fn press_key(window: &MinimalSoftwareWindow, key: SharedString) {
    window.dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text: key });
    slint::platform::update_timers_and_animations();
}

fn close_popups(window: &MinimalSoftwareWindow) {
    press_key(window, Key::Escape.into());
    // (5, 1395) is empty space at the bottom of the left sidebar (inert in both
    // normal pages and the full-window guide overlay) and closes any PopupWindow.
    click(window, 5.0, 1395.0);
}

fn scan_grid(
    window: &MinimalSoftwareWindow,
    x_start: f32,
    x_end: f32,
    y_start: f32,
    y_end: f32,
    mut reset: impl FnMut(),
    mut probe: impl FnMut(f32, f32) -> bool,
) {
    let mut y = y_start;
    while y <= y_end {
        let mut x = x_start;
        while x <= x_end {
            reset();
            close_popups(window);
            if probe(x, y) {
                return;
            }
            x += 16.0;
        }
        y += 8.0;
    }
}

fn find_point(
    window: &MinimalSoftwareWindow,
    (x_start, x_end): (f32, f32),
    (y_start, y_end): (f32, f32),
    name: &str,
    reset: impl FnMut(),
    mut probe: impl FnMut(f32, f32) -> bool,
) -> (f32, f32) {
    let mut found = None;
    scan_grid(window, x_start, x_end, y_start, y_end, reset, |x, y| {
        if probe(x, y) {
            found = Some((x, y));
            return true;
        }
        false
    });
    found.unwrap_or_else(|| panic!("failed to locate control '{name}' in control pass"))
}

fn reset_local_baseline(app: &AppWindow, counters: &Counters) {
    app.set_saving(false);
    app.set_page(0);
    app.set_guide_open(false);
    app.set_consent_open(false);
    app.set_downloading(false);
    app.set_api_unavailable(SharedString::default());
    app.set_translator_mode(0);
    app.set_gguf_name(text("model.gguf"));
    app.set_advanced_open(true);
    app.set_translator(stage(0, 0));
    app.set_detector(stage(0, 0));
    app.set_ocr(stage(0, 0));
    app.set_restoration(true);
    app.set_restorer_device(0);
    app.set_context_size(text("4096"));
    app.set_max_tokens(text("1024"));
    app.set_temperature(text("0.2"));
    slint::platform::update_timers_and_animations();
    counters.reset();
}

struct LocalPoints {
    mode_api: (f32, f32),
    gguf_picker: (f32, f32),
    translator_cpu: (f32, f32),
    detector_select: (f32, f32),
    detector_popup_row1: (f32, f32),
    detector_cpu: (f32, f32),
    ocr_select: (f32, f32),
    ocr_popup_row1: (f32, f32),
    ocr_cpu: (f32, f32),
    restoration_switch: (f32, f32),
    restorer_cpu: (f32, f32),
    advanced_toggle: (f32, f32),
    adv_context: (f32, f32),
    adv_max_tokens: (f32, f32),
    adv_temperature: (f32, f32),
}

fn locate_local_points(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    counters: &Counters,
) -> LocalPoints {
    let reset = || reset_local_baseline(app, counters);

    // Single top-to-bottom click pass to locate all 7 direct-click controls.
    let mut mode_api = None;
    let mut gguf_picker = None;
    let mut translator_cpu = None;
    let mut detector_cpu = None;
    let mut ocr_cpu = None;
    let mut restoration_switch = None;
    let mut restorer_cpu = None;

    scan_grid(window, 210.0, 990.0, 96.0, 440.0, reset, |x, y| {
        click(window, x, y);
        if mode_api.is_none() && app.get_translator_mode() == 1 {
            assert!(counters.draft_changed.get() > 0, "Cách dịch Segmented control pass");
            mode_api = Some((x, y));
        } else if gguf_picker.is_none() && counters.pick_gguf.get() > 0 {
            gguf_picker = Some((x, y));
        } else if translator_cpu.is_none() && app.get_translator().device == 1 {
            assert!(counters.draft_changed.get() > 0, "Translator device control pass");
            translator_cpu = Some((x, y));
        } else if detector_cpu.is_none() && app.get_detector().device == 1 {
            assert!(counters.draft_changed.get() > 0, "Detector device control pass");
            detector_cpu = Some((x, y));
        } else if ocr_cpu.is_none() && app.get_ocr().device == 1 {
            assert!(counters.draft_changed.get() > 0, "OCR device control pass");
            ocr_cpu = Some((x, y));
        } else if restoration_switch.is_none() && !app.get_restoration() {
            assert!(counters.draft_changed.get() > 0, "Restoration Switch control pass");
            restoration_switch = Some((x, y));
        } else if restorer_cpu.is_none() && app.get_restorer_device() == 1 {
            assert!(counters.draft_changed.get() > 0, "Restoration device control pass");
            restorer_cpu = Some((x, y));
        }
        mode_api.is_some()
            && gguf_picker.is_some()
            && translator_cpu.is_some()
            && detector_cpu.is_some()
            && ocr_cpu.is_some()
            && restoration_switch.is_some()
            && restorer_cpu.is_some()
    });

    let mode_api = mode_api.expect("failed to locate Cách dịch Segmented");
    let gguf_picker = gguf_picker.expect("failed to locate GGUF FilePicker");
    let translator_cpu = translator_cpu.expect("failed to locate Translator device Segmented");
    let detector_cpu = detector_cpu.expect("failed to locate Detector device Segmented");
    let ocr_cpu = ocr_cpu.expect("failed to locate OCR device Segmented");
    let restoration_switch = restoration_switch.expect("failed to locate Restoration Switch");
    let restorer_cpu = restorer_cpu.expect("failed to locate Restoration device Segmented");

    // "Nâng cao" disclosure button stays enabled while saving (toggles `advanced-open`
    // without editing any Save field) and is used to prove the Model page layout does
    // not shift when `saving = true`.
    let advanced_toggle = find_point(
        window,
        (210.0, 990.0),
        (restoration_switch.1 + 8.0, restoration_switch.1 + 120.0),
        "Nâng cao disclosure Button",
        reset,
        |x, y| {
            click(window, x, y);
            !app.get_advanced_open()
        },
    );

    // Detector Select is on the same row as Detector device Segmented (to its left).
    let detector_select = find_point(
        window,
        (210.0, detector_cpu.0 - 16.0),
        (detector_cpu.1 - 8.0, detector_cpu.1 + 8.0),
        "Detector Select",
        reset,
        |x, y| {
            click(window, x, y);
            click(window, x, y + 100.0);
            app.get_detector().choice == 1
        },
    );
    let detector_popup_row1 = find_point(
        window,
        (detector_select.0, (detector_select.0 + 280.0).min(990.0)),
        (detector_select.1 + 40.0, detector_select.1 + 152.0),
        "Detector Select popup row 1",
        reset,
        |x, y| {
            click(window, detector_select.0, detector_select.1);
            click(window, x, y);
            app.get_detector().choice == 1
        },
    );

    // OCR Select is on the same row as OCR device Segmented (to its left).
    let ocr_select = find_point(
        window,
        (210.0, ocr_cpu.0 - 16.0),
        (ocr_cpu.1 - 8.0, ocr_cpu.1 + 8.0),
        "OCR Select",
        reset,
        |x, y| {
            click(window, x, y);
            click(window, x, y + 100.0);
            app.get_ocr().choice == 1
        },
    );
    let ocr_popup_row1 = find_point(
        window,
        (ocr_select.0, (ocr_select.0 + 280.0).min(990.0)),
        (ocr_select.1 + 40.0, ocr_select.1 + 152.0),
        "OCR Select popup row 1",
        reset,
        |x, y| {
            click(window, ocr_select.0, ocr_select.1);
            click(window, x, y);
            app.get_ocr().choice == 1
        },
    );

    // Single pass below Restoration Switch to locate all 3 Advanced NumberFields.
    let mut adv_context = None;
    let mut adv_max_tokens = None;
    let mut adv_temperature = None;
    scan_grid(
        window,
        210.0,
        990.0,
        restoration_switch.1 + 48.0,
        restoration_switch.1 + 200.0,
        reset,
        |x, y| {
            click(window, x, y);
            press_key(window, text("9"));
            if adv_context.is_none() && app.get_context_size() != "4096" {
                assert!(counters.draft_changed.get() > 0, "Advanced context-size control pass");
                adv_context = Some((x, y));
            } else if adv_max_tokens.is_none() && app.get_max_tokens() != "1024" {
                adv_max_tokens = Some((x, y));
            } else if adv_temperature.is_none() && app.get_temperature() != "0.2" {
                adv_temperature = Some((x, y));
            }
            adv_context.is_some() && adv_max_tokens.is_some() && adv_temperature.is_some()
        },
    );

    let adv_context = adv_context.expect("failed to locate Advanced context-size NumberField");
    let adv_max_tokens =
        adv_max_tokens.expect("failed to locate Advanced max-tokens NumberField");
    let adv_temperature =
        adv_temperature.expect("failed to locate Advanced temperature NumberField");

    reset_local_baseline(app, counters);

    LocalPoints {
        mode_api,
        gguf_picker,
        translator_cpu,
        detector_select,
        detector_popup_row1,
        detector_cpu,
        ocr_select,
        ocr_popup_row1,
        ocr_cpu,
        restoration_switch,
        restorer_cpu,
        advanced_toggle,
        adv_context,
        adv_max_tokens,
        adv_temperature,
    }
}

fn scenario_1_pointer_model_page(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    counters: &Counters,
    pts: &LocalPoints,
) {
    // Part A: Local mode with GGUF chosen.
    reset_local_baseline(app, counters);
    close_popups(window);
    app.set_saving(true);
    slint::platform::update_timers_and_animations();

    assert!(
        !app.get_save_lock_reason().is_empty(),
        "save-lock-reason must be non-empty while saving on Model page"
    );

    // Prove the Model page layout did not shift when `saving = true`: the
    // "Nâng cao" disclosure button stays enabled while saving and must toggle
    // at its pre-save coordinates, then toggle back.
    click(window, pts.advanced_toggle.0, pts.advanced_toggle.1);
    assert!(
        !app.get_advanced_open(),
        "Nâng cao disclosure Button must toggle at pre-save coordinates while saving"
    );
    click(window, pts.advanced_toggle.0, pts.advanced_toggle.1);
    assert!(
        app.get_advanced_open(),
        "Nâng cao disclosure Button must toggle back to open while saving"
    );

    click(window, pts.translator_cpu.0, pts.translator_cpu.1);
    assert_eq!(
        app.get_translator().device,
        0,
        "Translator device Segmented must ignore clicks while saving"
    );

    click(window, pts.detector_select.0, pts.detector_select.1);
    click(window, pts.detector_popup_row1.0, pts.detector_popup_row1.1);
    assert_eq!(
        app.get_detector().choice,
        0,
        "Detector Select must ignore clicks while saving"
    );

    click(window, pts.detector_cpu.0, pts.detector_cpu.1);
    assert_eq!(
        app.get_detector().device,
        0,
        "Detector device Segmented must ignore clicks while saving"
    );

    click(window, pts.ocr_select.0, pts.ocr_select.1);
    click(window, pts.ocr_popup_row1.0, pts.ocr_popup_row1.1);
    assert_eq!(
        app.get_ocr().choice,
        0,
        "OCR Select must ignore clicks while saving"
    );

    click(window, pts.ocr_cpu.0, pts.ocr_cpu.1);
    assert_eq!(
        app.get_ocr().device,
        0,
        "OCR device Segmented must ignore clicks while saving"
    );

    click(window, pts.restoration_switch.0, pts.restoration_switch.1);
    assert!(
        app.get_restoration(),
        "Restoration Switch must ignore clicks while saving"
    );

    click(window, pts.restorer_cpu.0, pts.restorer_cpu.1);
    assert_eq!(
        app.get_restorer_device(),
        0,
        "Restoration device Segmented must ignore clicks while saving"
    );

    click(window, pts.gguf_picker.0, pts.gguf_picker.1);
    assert_eq!(
        counters.pick_gguf.get(),
        0,
        "GGUF FilePicker must not fire pick-gguf while saving"
    );

    click(window, pts.mode_api.0, pts.mode_api.1);
    assert_eq!(
        app.get_translator_mode(),
        0,
        "Cách dịch Segmented must ignore clicks while saving"
    );

    assert_eq!(
        counters.draft_changed.get(),
        0,
        "draft-changed must not fire for any pointer event while saving"
    );

    // With restoration off its device has no effect, so it cannot be chosen.
    reset_local_baseline(app, counters);
    app.set_restoration(false);
    slint::platform::update_timers_and_animations();
    click(window, pts.restorer_cpu.0, pts.restorer_cpu.1);
    assert_eq!(app.get_restorer_device(), 0, "Restoration device must ignore clicks while restoration is off");
    assert_eq!(counters.draft_changed.get(), 0);

    // Part B: No GGUF chosen ("Tải model mặc định" and "Chọn file GGUF có sẵn…").
    let reset_no_gguf = || {
        reset_local_baseline(app, counters);
        app.set_gguf_name(SharedString::default());
        slint::platform::update_timers_and_animations();
    };

    let mut pick_btn = None;
    let mut download_btn = None;
    scan_grid(
        window,
        210.0,
        990.0,
        pts.gguf_picker.1 - 16.0,
        pts.gguf_picker.1 + 64.0,
        reset_no_gguf,
        |x, y| {
            click(window, x, y);
            if pick_btn.is_none() && counters.pick_gguf.get() > 0 {
                pick_btn = Some((x, y));
            } else if download_btn.is_none() && counters.download_default.get() > 0 {
                download_btn = Some((x, y));
            }
            pick_btn.is_some() && download_btn.is_some()
        },
    );
    let pick_btn = pick_btn.expect("failed to locate Chọn file GGUF có sẵn… Button");
    let download_btn = download_btn.expect("failed to locate Tải model mặc định Button");

    reset_no_gguf();
    close_popups(window);
    app.set_saving(true);
    slint::platform::update_timers_and_animations();

    click(window, download_btn.0, download_btn.1);
    assert_eq!(
        counters.download_default.get(),
        0,
        "Tải model mặc định Button must not fire download-default while saving"
    );

    click(window, pick_btn.0, pick_btn.1);
    assert_eq!(
        counters.pick_gguf.get(),
        0,
        "Chọn file GGUF có sẵn… Button must not fire pick-gguf while saving"
    );
}

fn scenario_2_focused_controls_when_saving_starts(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    counters: &Counters,
    pts: &LocalPoints,
) {
    // (a) Detector device Segmented focused before Save starts.
    reset_local_baseline(app, counters);
    close_popups(window);
    click(window, pts.detector_cpu.0, pts.detector_cpu.1);
    assert_eq!(app.get_detector().device, 1, "Detector device click focus");
    press_key(window, Key::RightArrow.into());
    assert_eq!(
        app.get_detector().device,
        2,
        "Detector device Segmented control pass with RightArrow"
    );
    app.set_detector(stage(0, 0));
    counters.reset();
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    press_key(window, Key::RightArrow.into());
    press_key(window, Key::LeftArrow.into());
    press_key(window, text(" "));
    press_key(window, Key::Return.into());
    assert_eq!(
        app.get_detector().device,
        0,
        "Focused Detector device Segmented must ignore keys after saving starts"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "Focused Detector device Segmented must not fire draft-changed while saving"
    );

    // (b) Restoration Switch focused before Save starts.
    reset_local_baseline(app, counters);
    close_popups(window);
    click(window, pts.restoration_switch.0, pts.restoration_switch.1);
    assert!(!app.get_restoration(), "Restoration Switch click focus");
    press_key(window, text(" "));
    assert!(
        app.get_restoration(),
        "Restoration Switch control pass with Space"
    );
    counters.reset();
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    press_key(window, text(" "));
    press_key(window, Key::Return.into());
    assert!(
        app.get_restoration(),
        "Focused Restoration Switch must ignore keys after saving starts"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "Focused Restoration Switch must not fire draft-changed while saving"
    );

    // (c) Detector Select focused with popup opened by keyboard before Save starts.
    reset_local_baseline(app, counters);
    close_popups(window);
    click(window, pts.detector_select.0, pts.detector_select.1);
    // Close popup with Escape so Select keeps focus without changing choice.
    press_key(window, Key::Escape.into());
    assert_eq!(app.get_detector().choice, 0);
    // Control pass: open popup with DownArrow and click row 1.
    press_key(window, Key::DownArrow.into());
    click(window, pts.detector_popup_row1.0, pts.detector_popup_row1.1);
    assert_eq!(
        app.get_detector().choice,
        1,
        "Detector Select keyboard-opened popup control pass"
    );
    // Reset choice, re-open popup with DownArrow, then start saving while popup is open.
    app.set_detector(stage(0, 0));
    counters.reset();
    press_key(window, Key::DownArrow.into());
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    press_key(window, Key::DownArrow.into());
    press_key(window, Key::Return.into());
    click(window, pts.detector_popup_row1.0, pts.detector_popup_row1.1);
    assert_eq!(
        app.get_detector().choice,
        0,
        "Detector Select with open popup must close and ignore input when saving starts"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "Detector Select must not fire draft-changed while saving"
    );

    // (d), (e), (f) Three Advanced NumberFields focused before Save starts.
    let adv_fields = [
        (
            "context-size NumberField",
            pts.adv_context,
            "4096",
            AppWindow::get_context_size as fn(&AppWindow) -> SharedString,
        ),
        (
            "max-tokens NumberField",
            pts.adv_max_tokens,
            "1024",
            AppWindow::get_max_tokens as fn(&AppWindow) -> SharedString,
        ),
        (
            "temperature NumberField",
            pts.adv_temperature,
            "0.2",
            AppWindow::get_temperature as fn(&AppWindow) -> SharedString,
        ),
    ];

    for (name, pos, baseline, getter) in adv_fields {
        reset_local_baseline(app, counters);
        close_popups(window);
        click(window, pos.0, pos.1);
        press_key(window, text("9"));
        assert_ne!(
            getter(app).as_str(),
            baseline,
            "{name} control pass with digit '9'"
        );

        reset_local_baseline(app, counters);
        close_popups(window);
        click(window, pos.0, pos.1);
        counters.reset();
        app.set_saving(true);
        slint::platform::update_timers_and_animations();
        press_key(window, text("9"));
        press_key(window, Key::Backspace.into());
        assert_eq!(
            getter(app).as_str(),
            baseline,
            "Focused {name} must ignore typing and Backspace after saving starts"
        );
        assert_eq!(
            counters.draft_changed.get(),
            0,
            "Focused {name} must not fire draft-changed while saving"
        );
    }
}

fn reset_api_baseline(app: &AppWindow, counters: &Counters, guide_open: bool) {
    app.set_saving(false);
    app.set_page(0);
    app.set_guide_open(guide_open);
    app.set_guide_step(1);
    app.set_consent_open(false);
    app.set_downloading(false);
    app.set_api_unavailable(SharedString::default());
    app.set_translator_mode(1);
    app.set_api_provider(5);
    app.set_api_key_saved(true);
    app.set_api_key_matches(true);
    app.set_api_loopback(false);
    app.set_api_url(text("https://api.openai.com/v1/chat/completions"));
    app.set_api_model(text("gpt-4o-mini"));
    app.set_api_cap(text("1000"));
    app.set_api_max_tokens(text("8192"));
    app.set_api_key_text(SharedString::default());
    app.set_api_key_intent(0);
    slint::platform::update_timers_and_animations();
    counters.reset();
}

fn run_api_surface(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    counters: &Counters,
    guide_open: bool,
    surface: &str,
) {
    let reset = || reset_api_baseline(app, counters, guide_open);

    // Single pass to locate URL and Model LineEdits.
    let mut url_pos = None;
    let mut model_pos = None;
    scan_grid(window, 210.0, 990.0, 140.0, 500.0, reset, |x, y| {
        click(window, x, y);
        press_key(window, text("a"));
        if url_pos.is_none()
            && app.get_api_url() != "https://api.openai.com/v1/chat/completions"
        {
            url_pos = Some((x, y));
        } else if model_pos.is_none() && app.get_api_model() != "gpt-4o-mini" {
            model_pos = Some((x, y));
        }
        url_pos.is_some() && model_pos.is_some()
    });
    let url_pos = url_pos.expect("failed to locate API URL LineEdit");
    let model_pos = model_pos.expect("failed to locate API Model LineEdit");

    // Single pass below Model LineEdit to locate "Thay key" and "Xóa key" buttons.
    let mut thay_key_pos = None;
    let mut xoa_key_pos = None;
    scan_grid(
        window,
        210.0,
        990.0,
        model_pos.1 + 40.0,
        model_pos.1 + 180.0,
        reset,
        |x, y| {
            click(window, x, y);
            if thay_key_pos.is_none() && app.get_api_key_intent() == 1 {
                thay_key_pos = Some((x, y));
            } else if xoa_key_pos.is_none() && app.get_api_key_intent() == 2 {
                xoa_key_pos = Some((x, y));
            }
            thay_key_pos.is_some() && xoa_key_pos.is_some()
        },
    );
    let thay_key_pos = thay_key_pos.expect("failed to locate Thay key Button");
    let xoa_key_pos = xoa_key_pos.expect("failed to locate Xóa key Button");

    // Locate ApiKeyLineEdit (visible when api_key_intent == 1, around the key row).
    let reset_key_edit = || {
        reset_api_baseline(app, counters, guide_open);
        app.set_api_key_intent(1);
        slint::platform::update_timers_and_animations();
    };
    let key_edit_pos = find_point(
        window,
        (210.0, 990.0),
        (thay_key_pos.1 - 16.0, thay_key_pos.1 + 88.0),
        "ApiKeyLineEdit",
        reset_key_edit,
        |x, y| {
            click(window, x, y);
            press_key(window, text("k"));
            !app.get_api_key_text().is_empty()
        },
    );

    // Check focused URL LineEdit while saving starts.
    reset_api_baseline(app, counters, guide_open);
    close_popups(window);
    click(window, url_pos.0, url_pos.1);
    counters.reset();
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    assert!(
        !app.get_save_lock_reason().is_empty(),
        "save-lock-reason must be non-empty while saving ({surface})"
    );
    press_key(window, text("x"));
    press_key(window, Key::Backspace.into());
    assert_eq!(
        app.get_api_url().as_str(),
        "https://api.openai.com/v1/chat/completions",
        "Focused API URL field must not edit while saving ({surface})"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "API URL must not fire draft-changed while saving ({surface})"
    );

    // Check focused Model LineEdit while saving starts.
    reset_api_baseline(app, counters, guide_open);
    close_popups(window);
    click(window, model_pos.0, model_pos.1);
    counters.reset();
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    press_key(window, text("x"));
    press_key(window, Key::Backspace.into());
    assert_eq!(
        app.get_api_model().as_str(),
        "gpt-4o-mini",
        "Focused API Model field must not edit while saving ({surface})"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "API Model must not fire draft-changed while saving ({surface})"
    );

    // Check focused ApiKeyLineEdit while saving starts.
    reset_key_edit();
    close_popups(window);
    click(window, key_edit_pos.0, key_edit_pos.1);
    counters.reset();
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    press_key(window, text("s"));
    press_key(window, Key::Backspace.into());
    assert_eq!(
        app.get_api_key_text().as_str(),
        "",
        "Focused ApiKeyLineEdit must not edit while saving ({surface})"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "ApiKeyLineEdit must not fire draft-changed while saving ({surface})"
    );

    // Check "Thay key" and "Xóa key" buttons while saving.
    // Note: in `ApiFields`, the "Nhà cung cấp" row swaps `Select` (32px) for
    // `Caption` (~19px left-column height) when `saving = true`, shifting the
    // rows below it up by ~13px. Because `scan_grid` scans top-to-bottom in
    // 8px steps, `thay_key_pos.1` and `xoa_key_pos.1` are within 8px of the
    // top of each 32px `Button` and therefore still land inside the button
    // after the ~13px upward shift.
    // In Guide step 1 (`translator-mode == 1`), no control inside the
    // `ScrollView` stays enabled while `saving = true`, so layout stability is
    // proven via the Model page's "Nâng cao" check in scenario 1.
    reset_api_baseline(app, counters, guide_open);
    close_popups(window);
    app.set_saving(true);
    slint::platform::update_timers_and_animations();
    click(window, thay_key_pos.0, thay_key_pos.1);
    assert_eq!(
        app.get_api_key_intent(),
        0,
        "Thay key Button must do nothing while saving ({surface})"
    );
    click(window, xoa_key_pos.0, xoa_key_pos.1);
    assert_eq!(
        app.get_api_key_intent(),
        0,
        "Xóa key Button must do nothing while saving ({surface})"
    );
    assert_eq!(
        counters.draft_changed.get(),
        0,
        "Key buttons must not fire draft-changed while saving ({surface})"
    );
}

fn scenario_3_api_mode_and_guide_step1(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    counters: &Counters,
) {
    run_api_surface(app, window, counters, false, "Model page");
    run_api_surface(app, window, counters, true, "Guide step 1");
}

#[test]
fn save_locks_model_page_and_guide() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));
    populate_catalogs(&app);

    let counters = Counters::default();
    let draft_counter = counters.draft_changed.clone();
    app.on_draft_changed(move || {
        draft_counter.set(draft_counter.get() + 1);
    });
    let pick_counter = counters.pick_gguf.clone();
    app.on_pick_gguf(move || {
        pick_counter.set(pick_counter.get() + 1);
    });
    let download_counter = counters.download_default.clone();
    app.on_download_default(move || {
        download_counter.set(download_counter.get() + 1);
    });

    let pts = locate_local_points(&app, &window, &counters);
    scenario_1_pointer_model_page(&app, &window, &counters, &pts);
    scenario_2_focused_controls_when_saving_starts(&app, &window, &counters, &pts);
    scenario_3_api_mode_and_guide_step1(&app, &window, &counters);
}
