//! Save step error wrapping and Save bar visibility at minimum window size.
//!
//! Uses `i_slint_backend_testing::init_no_event_loop()`
//! so real fonts measure text layout.
#![expect(clippy::expect_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use manga_lens_app::window::{self, SaveRow, Shared, SharedState};
use manga_lens_core::i18n::Msg;
use manga_lens_core::save::StepState as CoreStep;
use manga_lens_ui::AppWindow;
use slint::ComponentHandle;

const MIN_WIDTH: f32 = 820.0;
const MIN_HEIGHT: f32 = 600.0;

fn find_text_element(app: &AppWindow, exact_text: &str) -> ElementHandle {
    let target = exact_text.to_owned();
    ElementQuery::from_root(app)
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(move |el| el.accessible_label().as_deref() == Some(target.as_str()))
        .find_first()
        .expect("expected Text element to be present in tree")
}

fn find_discard_button(app: &AppWindow) -> ElementHandle {
    ElementQuery::from_root(app)
        .match_accessible_role(AccessibleRole::Button)
        // The testing backend may pick the English bundle from the system language.
        .match_predicate(|el| matches!(el.accessible_label().as_deref(), Some("Bỏ thay đổi" | "Discard changes")))
        .find_first()
        .expect("expected Bỏ thay đổi button in Save bar")
}

fn assert_inside_window(el: &ElementHandle, label: &str) {
    let pos = el.absolute_position();
    let size = el.size();
    assert!(size.width > 0.0 && size.height > 0.0, "{label}: empty size {size:?}");
    assert!(pos.x >= -0.5, "{label}: x out of left bound: {}", pos.x);
    assert!(pos.y >= -0.5, "{label}: y out of top bound: {}", pos.y);
    assert!(pos.x + size.width <= MIN_WIDTH + 0.5, "{label}: right edge {} exceeds {MIN_WIDTH}", pos.x + size.width);
    assert!(pos.y + size.height <= MIN_HEIGHT + 0.5, "{label}: bottom edge {} exceeds {MIN_HEIGHT}", pos.y + size.height);
}

#[test]
fn long_save_step_detail_wraps_and_keeps_discard_button_inside_minimum_window() {
    i_slint_backend_testing::init_no_event_loop();

    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::LogicalSize::new(MIN_WIDTH, MIN_HEIGHT));
    app.set_guide_open(false);
    app.set_page(0);
    app.show().unwrap();

    let state: SharedState = Arc::new(Mutex::new(Shared::default()));
    app.set_changes(1);
    window::show_save_failure(&app, &state, Msg::capture(|| ("Lưu cấu hình thất bại.").to_owned()));

    let sentence = format!("Lỗi nạp model: {}", "không đủ bộ nhớ đệm cho lớp mạng ".repeat(12));
    assert!(sentence.chars().count() >= 400);
    window::show_steps(&app, &state, &[(SaveRow::Check, Some(CoreStep::Failed(Msg::capture(|| sentence.clone()))))]);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));

    let label_el = find_text_element(&app, &SaveRow::Check.label());
    let detail_el = find_text_element(&app, &sentence);
    assert!(
        detail_el.size().height >= label_el.size().height * 3.0,
        "400-char detail height {} should be at least 3 lines (label height {})",
        detail_el.size().height,
        label_el.size().height,
    );
    let detail_right = detail_el.absolute_position().x + detail_el.size().width;
    assert!(detail_right <= MIN_WIDTH + 0.5, "detail right edge {detail_right} exceeds {MIN_WIDTH}");

    let discard_btn = find_discard_button(&app);
    assert_inside_window(&discard_btn, "Bỏ thay đổi (400-char sentence)");

    // 2,000-character detail containing one unbroken 300-character path (char-wrap).
    let long_path = format!(r"C:\{}\model.gguf", "a".repeat(300));
    let long_detail = format!("{} {long_path} {}", "chi tiết lỗi ".repeat(65), "phần sau ".repeat(110));
    assert!(long_detail.chars().count() >= 2000);
    window::show_steps(&app, &state, &[(SaveRow::Check, Some(CoreStep::Failed(Msg::capture(|| long_detail.clone()))))]);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));

    let long_detail_el = find_text_element(&app, &long_detail);
    let long_right = long_detail_el.absolute_position().x + long_detail_el.size().width;
    assert!(long_right <= MIN_WIDTH + 0.5, "2000-char detail right edge {long_right} exceeds {MIN_WIDTH}");

    let discard_btn_after = find_discard_button(&app);
    assert_inside_window(&discard_btn_after, "Bỏ thay đổi (2000-char path)");
}
