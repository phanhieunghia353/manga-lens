//! Window message relabeling invariants: switching `i18n::set` and calling
//! `window::redraw_messages` redraws every kept message (status strip alarm,
//! last error, Save failure, preference errors) in the active language.
//!
//! Uses a single `#[test]` because `slint::platform::set_platform` can only be
//! called once per process.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use manga_lens_app::preferences_writer::PreferenceField;
use manga_lens_app::window::{self, PreferenceError, Recovery, Shared, SharedState};
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_ui::AppWindow;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, PlatformError};

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn redraw_messages_switches_kept_messages_between_vi_and_en() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();

    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));

    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    i18n::set(Lang::Vi);

    window::alarm(&app, Msg::capture(|| match i18n::current() { Lang::Vi => "Lỗi A", Lang::En => "Error A" }.to_owned()), Recovery::None);
    window::show_save_failure(&app, &state, Msg::capture(|| match i18n::current() { Lang::Vi => "Lưu lỗi", Lang::En => "Save failed" }.to_owned()));
    window::show_last_error(&app, &state, Msg::capture(|| match i18n::current() { Lang::Vi => "Lỗi cuối", Lang::En => "Last error" }.to_owned()));
    window::show_key_unreadable(&app, Msg::capture(|| match i18n::current() { Lang::Vi => "Không đọc được key", Lang::En => "Could not read key" }.to_owned()));
    {
        let mut guard = window::shared(&state);
        guard.preference_errors.push(PreferenceError {
            field: PreferenceField::Languages,
            message: Msg::capture(|| match i18n::current() { Lang::Vi => "Không lưu được ngôn ngữ", Lang::En => "Could not save language" }.to_owned()),
            baseline: 0,
        });
    }
    window::show_preference_errors(&app, &state);

    assert_eq!(app.get_headline().as_str(), "Lỗi A");
    assert_eq!(app.get_save_failure().as_str(), "Lưu lỗi");
    assert_eq!(app.get_last_error().as_str(), "Lỗi cuối");
    assert_eq!(app.get_api_key_unreadable().as_str(), "Không đọc được key");
    assert!(app.get_preferences_error().contains("Không lưu được ngôn ngữ"));

    i18n::set(Lang::En);
    window::redraw_messages(&app, &state);

    assert_eq!(app.get_headline().as_str(), "Error A");
    assert_eq!(app.get_save_failure().as_str(), "Save failed");
    assert_eq!(app.get_last_error().as_str(), "Last error");
    assert_eq!(app.get_api_key_unreadable().as_str(), "Could not read key");
    assert!(app.get_preferences_error().contains("Could not save language"));

    i18n::set(Lang::Vi);
    window::redraw_messages(&app, &state);

    assert_eq!(app.get_headline().as_str(), "Lỗi A");
    assert_eq!(app.get_save_failure().as_str(), "Lưu lỗi");
    assert_eq!(app.get_last_error().as_str(), "Lỗi cuối");
    assert_eq!(app.get_api_key_unreadable().as_str(), "Không đọc được key");
    assert!(app.get_preferences_error().contains("Không lưu được ngôn ngữ"));
}
