//! Device controls on the Model page must fit at the minimum window width (820px).
//!
//! Uses a single `#[test]` because `slint::platform::set_platform` can only be
//! called once per process and `AppWindow` / `MinimalSoftwareWindow` are
//! thread-local.

use std::rc::Rc;

use manga_lens_ui::{AppWindow, Choice, Segment, StageSetting, Tone};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, PlatformError, SharedString, VecModel};

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn text(value: &str) -> SharedString {
    SharedString::from(value)
}

fn list<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn devices(auto_label: &str) -> ModelRc<Segment> {
    list(vec![
        Segment { label: text(auto_label), enabled: true },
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

fn populate(app: &AppWindow, auto_label: &str) {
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
    app.set_translator_devices(devices(auto_label));
    app.set_detector_devices(devices(auto_label));
    app.set_ocr_devices(devices(auto_label));
    app.set_restorer_devices(devices(auto_label));
}

fn reset_devices(app: &AppWindow) {
    app.set_saving(false);
    app.set_page(0);
    app.set_guide_open(false);
    app.set_consent_open(false);
    app.set_downloading(false);
    app.set_translator_mode(0);
    app.set_gguf_name(text("model.gguf"));
    app.set_translator(stage(0, 0));
    app.set_detector(stage(0, 0));
    app.set_ocr(stage(0, 0));
    app.set_restoration(true);
    app.set_restorer_device(0);
    slint::platform::update_timers_and_animations();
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

/// A row: its name, where it is, and which device it holds.
type Check = (&'static str, f32, fn(&AppWindow) -> i32);

struct RowYs {
    translator: f32,
    detector: f32,
    ocr: f32,
    restorer: f32,
}

fn scan_rows(app: &AppWindow, window: &MinimalSoftwareWindow, max_y: f32) -> Option<RowYs> {
    let mut translator = None;
    let mut detector = None;
    let mut ocr = None;
    let mut restorer = None;
    let mut y = 96.0_f32;
    while y <= max_y {
        reset_devices(app);
        click(window, 780.0, y);
        if translator.is_none() && app.get_translator().device == 2 {
            translator = Some(y);
        } else if detector.is_none() && app.get_detector().device == 2 {
            detector = Some(y);
        } else if ocr.is_none() && app.get_ocr().device == 2 {
            ocr = Some(y);
        } else if restorer.is_none() && app.get_restorer_device() == 2 {
            restorer = Some(y);
        }
        if let (Some(t), Some(d), Some(o), Some(r)) = (translator, detector, ocr, restorer) {
            return Some(RowYs { translator: t, detector: d, ocr: o, restorer: r });
        }
        y += 8.0;
    }
    None
}

fn verify_label_set(app: &AppWindow, window: &MinimalSoftwareWindow, auto_label: &str) {
    populate(app, auto_label);
    window.set_size(LogicalSize::new(820.0, 600.0));
    slint::platform::update_timers_and_animations();

    let rows = match scan_rows(app, window, 592.0) {
        Some(rows) => rows,
        None => {
            window.set_size(LogicalSize::new(820.0, 1400.0));
            slint::platform::update_timers_and_animations();
            scan_rows(app, window, 1392.0).unwrap_or_else(|| {
                panic!("failed to locate all 4 device rows at width 820 for '{auto_label}'")
            })
        }
    };

    let checks: [Check; 4] = [
        ("translator", rows.translator, |a| a.get_translator().device),
        ("detector", rows.detector, |a| a.get_detector().device),
        ("ocr", rows.ocr, |a| a.get_ocr().device),
        ("restorer", rows.restorer, AppWindow::get_restorer_device),
    ];

    for (name, y, get_device) in checks {
        reset_devices(app);
        click(window, 780.0, y);
        assert_eq!(get_device(app), 2, "{auto_label} {name} at x=780, y={y} must choose GPU (2)");

        for outside_x in [804.0, 812.0] {
            reset_devices(app);
            click(window, outside_x, y);
            assert_eq!(
                get_device(app),
                0,
                "{auto_label} {name} at x={outside_x}, y={y} must change nothing"
            );
        }
    }
}

#[test]
fn device_gpu_segments_fit_within_820px_window() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();

    verify_label_set(&app, &window, "Tự động");
    verify_label_set(&app, &window, "Automatic");
}
