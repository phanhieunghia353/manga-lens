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

fn scroll(window: &MinimalSoftwareWindow, delta_y: f32) {
    window.dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 300.0),
        delta_x: 0.0,
        delta_y,
    });
    slint::platform::update_timers_and_animations();
}

/// A row: its name and which device it holds.
type Check = (&'static str, fn(&AppWindow) -> i32);

fn verify_row(app: &AppWindow, window: &MinimalSoftwareWindow, auto_label: &str, name: &str, y: f32, get_device: fn(&AppWindow) -> i32) {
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

fn verify_label_set(app: &AppWindow, window: &MinimalSoftwareWindow, auto_label: &str) {
    populate(app, auto_label);
    window.set_size(LogicalSize::new(820.0, 600.0));
    slint::platform::update_timers_and_animations();

    for _ in 0..8 {
        scroll(window, 240.0);
    }

    let checks: [Check; 4] = [
        ("translator", |a| a.get_translator().device),
        ("detector", |a| a.get_detector().device),
        ("ocr", |a| a.get_ocr().device),
        ("restorer", AppWindow::get_restorer_device),
    ];
    let mut verified = [false; 4];

    for _ in 0..15 {
        let mut y = 96.0_f32;
        while y <= 592.0 {
            for (idx, (name, get_device)) in checks.iter().enumerate() {
                if verified[idx] {
                    continue;
                }
                reset_devices(app);
                click(window, 780.0, y);
                if get_device(app) == 2 {
                    verify_row(app, window, auto_label, name, y, *get_device);
                    verified[idx] = true;
                }
            }
            if verified.iter().all(|done| *done) {
                return;
            }
            y += 8.0;
        }
        scroll(window, -160.0);
    }

    let missing: Vec<&str> = checks
        .iter()
        .zip(verified)
        .filter_map(|((name, _), done)| (!done).then_some(*name))
        .collect();
    panic!("failed to locate and verify device rows {missing:?} at 820x600 for '{auto_label}'");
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
