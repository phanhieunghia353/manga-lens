//! A single mouse click must act on every control. Each widget lays a FocusScope
//! (keys) over its TouchArea (mouse); with Slint's default `focus-on-click` the
//! scope took the first press to gain focus and the click never reached the
//! TouchArea, so every button needed two clicks. The clicks below go through a
//! real Slint window (software renderer) as pointer events, the way the mouse
//! does, and each one lands on a control that does not have focus yet.
//!
//! This file sits in the UI crate because `slint!` emits generated code, which
//! the workspace restriction lints would reject in crates/app (see Cargo.toml).

use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PlatformError};

slint::slint! {
    // The same language edition as the app (build.rs).
    #[edition = "1.19"]
    import { Button, FilePicker, Segmented, Select, Switch } from "../ui/widgets.slint";

    export component Probe inherits Window {
        width: 400px;
        height: 400px;
        in-out property <int> button-clicks;
        in-out property <int> picker-clicks;
        in-out property <int> segment: 0;
        in-out property <bool> on: false;
        in-out property <int> choice: 0;

        Button { x: 10px; y: 10px; width: 120px; height: 32px; text: "Lưu"; clicked => { root.button-clicks += 1; } }
        FilePicker { x: 10px; y: 60px; width: 200px; height: 32px; file-name: "model.gguf"; label: "GGUF"; clicked => { root.picker-clicks += 1; } }
        Segmented {
            x: 10px; y: 110px; width: 240px; height: 32px;
            options: [{ label: "Tự động", enabled: true }, { label: "CPU", enabled: true }, { label: "GPU", enabled: true }];
            selected: root.segment;
            changed-to(index) => { root.segment = index; }
        }
        Switch { x: 10px; y: 160px; checked: root.on; toggled(value) => { root.on = value; } }
        Select {
            x: 10px; y: 210px; width: 200px; height: 32px;
            options: [{ title: "Một", caption: "", enabled: true }, { title: "Hai", caption: "", enabled: true }];
            selected: root.choice;
            changed-to(index) => { root.choice = index; }
        }
    }
}

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn click(window: &MinimalSoftwareWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
    window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    window.dispatch_event(WindowEvent::PointerExited);
}

#[test]
fn one_click_acts_on_every_control() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
    let probe = Probe::new().unwrap();
    probe.show().unwrap();
    // A popup is placed inside the window, so the window needs its real size.
    window.set_size(slint::PhysicalSize::new(400, 400));

    click(&window, 70.0, 26.0);
    assert_eq!(probe.get_button_clicks(), 1, "Button");

    click(&window, 110.0, 76.0);
    assert_eq!(probe.get_picker_clicks(), 1, "FilePicker");

    // The middle of three equal segments across 240 px.
    click(&window, 130.0, 126.0);
    assert_eq!(probe.get_segment(), 1, "Segmented");

    click(&window, 28.0, 176.0);
    assert!(probe.get_on(), "Switch");

    // Back to the button, which lost focus to the others: still one click.
    click(&window, 70.0, 26.0);
    assert_eq!(probe.get_button_clicks(), 2, "Button after focus moved");

    // One click opens the list, one click on the second row picks it. The popup
    // starts 4 px under the 32 px field and has 4 px padding over 48 px rows.
    click(&window, 110.0, 226.0);
    click(&window, 110.0, 210.0 + 32.0 + 4.0 + 4.0 + 48.0 + 24.0);
    assert_eq!(probe.get_choice(), 1, "Select");
}
