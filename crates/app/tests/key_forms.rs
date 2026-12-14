//! The Save bar and field errors of the model form for the key and hidden-tab
//! rules, on a real Slint window.
//!
//! One `#[test]`: `slint::platform::set_platform` can be called once per process.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use manga_lens_app::window::{self, Shared, SharedState};
use manga_lens_core::api_config::{ApiDraft, Mode};
use manga_lens_core::settings::Draft;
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

/// A saved HTTPS API configuration made without any local model.
fn saved_https_api() -> Draft {
    Draft {
        mode: Mode::Api,
        api: ApiDraft { url: "https://api.example.com/v1/chat/completions".into(), model: "provider/model".into(), ..ApiDraft::default() },
        ..Draft::default()
    }
}

/// The form as after start-up: the saved draft shown, the HTTPS client up.
fn reset(app: &AppWindow, state: &SharedState, saved: &Draft, key_saved: bool, key_unreadable: &str) {
    window::shared(state).saved = Some(saved.clone());
    window::shared(state).gguf.clone_from(&saved.gguf);
    app.set_api_unavailable("".into());
    app.set_api_key_saved(key_saved);
    app.set_api_key_unreadable(key_unreadable.into());
    window::show_saved(app, state);
    window::refresh(app, state);
}

#[test]
fn key_removal_and_hidden_tab_rules_in_the_save_bar() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    window.set_size(slint::PhysicalSize::new(1000, 1400));
    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    let saved = saved_https_api();

    // "Xóa key" then the Local tab, with no GGUF ever saved: Save works
    // (key-only removal, nothing to load) and says what it does.
    reset(&app, &state, &saved, true, "");
    app.set_api_key_intent(2);
    app.set_translator_mode(0);
    window::refresh(&app, &state);
    assert_eq!(app.get_save_blocked(), "", "a key-only removal from the Local tab needs no GGUF");
    assert_eq!(app.get_save_label(), "Lưu");
    assert!(app.get_changes() > 0);
    // Without "Xóa key" the Local tab still needs a GGUF.
    reset(&app, &state, &saved, true, "");
    app.set_translator_mode(0);
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "", "Local without a GGUF cannot be saved");

    // A key removal keeps every other field error (only the GGUF is not needed)...
    reset(&app, &state, &saved, true, "");
    app.set_api_key_intent(2);
    app.set_translator_mode(0);
    app.set_context_size("".into());
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "", "an emptied field is not dropped by a key removal");
    // ...and is saved on its own, in either tab, as the backend requires.
    reset(&app, &state, &saved, true, "");
    app.set_api_key_intent(2);
    app.set_translator_mode(0);
    app.set_restoration(!app.get_restoration());
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "");
    assert_ne!(app.get_api_mode_error(), "");
    reset(&app, &state, &saved, true, "");
    app.set_api_key_intent(2);
    app.set_api_cap("5000".into());
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "");
    // A key being replaced is an edit of the API tab: the Local tab holds it.
    reset(&app, &state, &saved, true, "");
    app.set_api_key_intent(1);
    app.set_translator_mode(0);
    window::refresh(&app, &state);
    assert_ne!(app.get_api_mode_error(), "");

    // An edit left in the hidden tab holds Save, with the reason under the mode switch.
    reset(&app, &state, &saved, true, "");
    app.set_context_size("4096".into());
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "", "a hidden Local-tab edit must hold an API Save");
    assert_ne!(app.get_api_mode_error(), "");
    // ...but not "Kiểm tra kết nối", which only uses the visible API form.
    assert_eq!(window::check_draft(&app, &state).1, [], "the connection check ignores the hidden tab");
    app.set_max_tokens("abc".into());
    assert_eq!(window::check_draft(&app, &state).1, []);
    // An unparsable field in the hidden tab holds it too.
    reset(&app, &state, &saved, true, "");
    app.set_max_tokens("abc".into());
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "");
    assert_ne!(app.get_api_mode_error(), "");
    // Back as saved: nothing to hold.
    reset(&app, &state, &saved, true, "");
    assert_eq!(app.get_api_mode_error(), "");

    // The HTTPS client is down: API edits are held, removing the key is not.
    reset(&app, &state, &saved, true, "");
    app.set_api_unavailable("Không dựng được kết nối HTTPS.".into());
    app.set_api_cap("5000".into());
    window::refresh(&app, &state);
    assert_ne!(app.get_save_blocked(), "", "an API Save needs the HTTPS client");
    reset(&app, &state, &saved, true, "");
    app.set_api_unavailable("Không dựng được kết nối HTTPS.".into());
    app.set_api_key_intent(2);
    window::refresh(&app, &state);
    assert_eq!(app.get_save_blocked(), "", "removing the key needs no connection");
    assert_eq!(app.get_save_detail(), "Xóa API key đã lưu và tắt chế độ API.", "the API tab says what a removal does");

    // A key file that could not be read is reported as such, not as "enter a key".
    reset(&app, &state, &saved, false, "locked by another program");
    app.set_api_cap("5000".into());
    window::refresh(&app, &state);
    assert_eq!(app.get_api_key_error(), "locked by another program");
    assert_eq!(app.get_save_blocked(), "", "shown, not blocking: Save reads the file again");
    // A local address would remove the saved key, which cannot be read: said before Save.
    reset(&app, &state, &saved, false, "locked by another program");
    app.set_api_url("http://127.0.0.1:11434/v1/chat/completions".into());
    window::refresh(&app, &state);
    assert_eq!(app.get_api_key_error(), "locked by another program");
    reset(&app, &state, &saved, false, "locked by another program");
    app.set_api_key_intent(2);
    window::refresh(&app, &state);
    assert_eq!(app.get_save_blocked(), "", "an unreadable key can still be removed");

    // Before the first Save there is no key to replace: a Local first Save
    // carries no Replace intent (the typed key was cleared with the tab).
    window::shared(&state).saved = None;
    app.set_translator_mode(0);
    app.set_api_key_intent(1);
    assert_eq!(window::draft(&app, &state).0.api.key, manga_lens_core::api_config::KeyIntent::Keep);
}
