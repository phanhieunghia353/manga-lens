//! Keyboard navigation and modal focus-isolation tests: the window works from the
//! keyboard, and what lies behind the first-run guide or the consent dialog is out of reach.
//!
//! The Slint testing backend drives a real `AppWindow` with key events. The control that
//! has the focus is found from its focus ring (`FocusRing`, drawn 3 px outside the
//! control), so these tests cover the controls that draw one.
#![expect(clippy::unwrap_used, clippy::expect_used, reason = "test harness: a broken fixture must abort the test at once")]

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use manga_lens_ui::{AppWindow, Choice};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, SharedString, VecModel};

const NAV_WIDTH: f32 = 212.0;
const ITEM_HEIGHT: f32 = 48.0;
/// Enough presses to go round every focus cycle of the window twice.
const PRESSES: usize = 80;

thread_local! {
    /// The testing backend is set once per thread; a test may open several windows.
    static BACKEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn window() -> AppWindow {
    if !BACKEND.get() {
        i_slint_backend_testing::init_no_event_loop();
        BACKEND.set(true);
    }
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::LogicalSize::new(960.0, 640.0));
    app.show().unwrap();
    app
}

fn press(app: &AppWindow, key: impl Into<SharedString> + Clone) {
    app.window().dispatch_event(WindowEvent::KeyPressed { text: key.clone().into() });
    app.window().dispatch_event(WindowEvent::KeyReleased { text: key.into() });
}

/// A control's place: its top-left corner in whole logical pixels (this layout has no
/// fractions; rounding drops float noise).
type Place = String;

/// The top-left corner of the control that has the focus, from its ring.
fn focused(app: &AppWindow) -> Option<Place> {
    let ring = ElementHandle::find_by_element_type_name(app, "FocusRing").next()?;
    let at = ring.absolute_position();
    Some(corner(LogicalPosition::new(at.x + 3.0, at.y + 3.0)))
}

fn corner(at: LogicalPosition) -> Place {
    format!("{:.0},{:.0}", at.x, at.y)
}

fn place(element: &ElementHandle) -> Place {
    corner(element.absolute_position())
}

/// Every control position the focus reaches while Tab (or Shift+Tab) is pressed.
fn cycle(app: &AppWindow, key: Key) -> Vec<Place> {
    let mut seen = Vec::new();
    for _ in 0..PRESSES {
        press(app, key);
        if let Some(at) = focused(app)
            && !seen.contains(&at)
        {
            seen.push(at);
        }
    }
    seen
}

/// Presses Tab until the focus is on `target`; false when it never gets there.
fn tab_to(app: &AppWindow, target: &Place) -> bool {
    (0..PRESSES).any(|_| {
        press(app, Key::Tab);
        focused(app).as_ref() == Some(target)
    })
}

/// Elements with this role, in tree order, open popups included.
fn by_role(app: &AppWindow, role: AccessibleRole) -> Vec<ElementHandle> {
    ElementQuery::from_root(app).match_accessible_role(role).find_all()
}

fn nav_items(app: &AppWindow) -> Vec<ElementHandle> {
    let items: Vec<_> = by_role(app, AccessibleRole::Tab).into_iter().filter(|item| item.absolute_position().x < NAV_WIDTH).collect();
    assert_eq!(items.len(), 4, "the sidebar has four pages");
    items
}

/// The page each sidebar item opens, top to bottom (app.slint).
const PAGES: [i32; 4] = [0, 1, 3, 2];

// ---- The sidebar ----

#[test]
fn every_sidebar_item_is_a_tab_stop_both_ways() {
    let app = window();
    let items: Vec<_> = nav_items(&app).iter().map(place).collect();
    let forward = cycle(&app, Key::Tab);
    let backward = cycle(&app, Key::Backtab);
    for item in &items {
        assert!(forward.contains(item), "Tab reaches the sidebar item at {item:?}: {forward:?}");
        assert!(backward.contains(item), "Shift+Tab reaches the sidebar item at {item:?}: {backward:?}");
    }
}

#[test]
fn enter_and_space_open_the_page_of_the_focused_sidebar_item() {
    for (index, page) in PAGES.into_iter().enumerate() {
        for key in [SharedString::from(Key::Return), SharedString::from(" ")] {
            let app = window();
            app.set_page(i32::from(page == 0));
            let target = place(&nav_items(&app)[index]);
            assert!(tab_to(&app, &target), "the sidebar item {index} takes the focus");
            press(&app, key.clone());
            assert_eq!(app.get_page(), page, "item {index} opens page {page}");
            assert_eq!(focused(&app), Some(target), "the activated item keeps the focus");
        }
    }
}

#[test]
fn the_sidebar_tells_assistive_technology_which_page_is_open() {
    let app = window();
    for page in PAGES {
        app.set_page(page);
        for (index, item) in nav_items(&app).iter().enumerate() {
            assert_eq!(item.accessible_item_selected(), Some(PAGES[index] == page), "page {page}, item {index}");
        }
    }
}

// ---- The drop-down list ----

const OCR_OPTIONS: usize = 10;
/// Options 2 and 9 are turned off.
const OFF: [usize; 2] = [2, 9];

fn with_ocr_options(app: &AppWindow) -> ElementHandle {
    let options: Vec<Choice> = (0..OCR_OPTIONS)
        .map(|index| Choice { title: format!("OCR-{index}").into(), caption: SharedString::default(), enabled: !OFF.contains(&index) })
        .collect();
    app.set_ocr_options(ModelRc::new(VecModel::from(options)));
    let mut ocr = app.get_ocr();
    ocr.choice = 0;
    app.set_ocr(ocr);
    app.set_page(0);
    by_role(app, AccessibleRole::Combobox)
        .into_iter()
        .find(|select| select.accessible_value().as_deref() == Some("OCR-0"))
        .expect("the OCR drop-down shows its options")
}

fn open_from_keyboard(app: &AppWindow, select: &ElementHandle) {
    assert!(tab_to(app, &place(select)), "the OCR drop-down takes the focus");
    press(app, Key::DownArrow);
    assert_eq!(select.accessible_expanded(), Some(true), "the list is open");
}

#[test]
fn arrows_skip_options_that_are_off_and_enter_chooses() {
    let app = window();
    let select = with_ocr_options(&app);
    open_from_keyboard(&app, &select);
    press(&app, Key::DownArrow); // 1
    press(&app, Key::DownArrow); // 2 is off: 3
    press(&app, Key::Return);
    assert_eq!(app.get_ocr().choice, 3);
    assert_eq!(select.accessible_expanded(), Some(false), "Enter closes the list");
    assert_eq!(focused(&app), Some(place(&select)), "the focus is back on the drop-down");
}

#[test]
fn escape_closes_without_a_change_and_space_chooses() {
    let app = window();
    let select = with_ocr_options(&app);
    open_from_keyboard(&app, &select);
    press(&app, Key::DownArrow);
    press(&app, Key::Escape);
    assert_eq!(app.get_ocr().choice, 0, "Escape changes nothing");
    assert_eq!(select.accessible_expanded(), Some(false));
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, " ");
    assert_eq!(app.get_ocr().choice, 1, "Space chooses");
}

#[test]
fn home_and_end_go_to_the_first_and_last_options_that_are_on() {
    let app = window();
    let select = with_ocr_options(&app);
    open_from_keyboard(&app, &select);
    press(&app, Key::End);
    press(&app, Key::Return);
    assert_eq!(app.get_ocr().choice, 8, "9 is off: 8 is the last one on");
    press(&app, Key::DownArrow);
    press(&app, Key::Home);
    press(&app, Key::UpArrow); // already first: stays
    press(&app, Key::Return);
    assert_eq!(app.get_ocr().choice, 0);
}

#[test]
fn a_list_opened_with_the_mouse_takes_keys_too() {
    let app = window();
    let select = with_ocr_options(&app);
    select.mock_single_click(PointerEventButton::Left);
    assert_eq!(select.accessible_expanded(), Some(true), "a click opens the list");
    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(app.get_ocr().choice, 1);
}

#[test]
fn the_list_shows_at_most_six_options_and_keeps_the_pointed_one_in_view() {
    let app = window();
    let select = with_ocr_options(&app);
    open_from_keyboard(&app, &select);
    let list = by_role(&app, AccessibleRole::List).into_iter().next().expect("the open list is a list for assistive technology");
    let height = list.size().height;
    assert!(height <= 6.0 * ITEM_HEIGHT + 16.0, "at most six rows high: {height}");
    press(&app, Key::End);
    let top = list.absolute_position().y;
    // Rows out of view may not be in the tree: look for the pointed one by its label.
    let last_on = by_role(&app, AccessibleRole::ListItem)
        .into_iter()
        .find(|row| row.accessible_label().as_deref() == Some("OCR-8"))
        .expect("the pointed row (OCR-8, the last one on) is in the tree");
    let y = last_on.absolute_position().y - top;
    assert!(y >= 0.0 && y + ITEM_HEIGHT <= height + 0.5, "the pointed row is in view: y {y}, list height {height}");
}

#[test]
fn opening_an_overlay_closes_the_list_and_keys_change_nothing_behind() {
    for overlay in ["guide", "consent"] {
        let app = window();
        let select = with_ocr_options(&app);
        open_from_keyboard(&app, &select);
        let list = by_role(&app, AccessibleRole::List).into_iter().next().expect("the open list");
        match overlay {
            "guide" => app.set_guide_open(true),
            _ => app.set_consent_open(true),
        }
        // `changed` handlers run on the next frame, as in the running app.
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
        assert_eq!(select.accessible_expanded(), Some(false), "{overlay}: the list closes");
        // The popup itself is gone, not only reported closed: the list it held no longer exists.
        // (A query from the root skips the hidden drop-down, so hold the list from when it opened.)
        assert!(!list.is_valid(), "{overlay}: the popup is still open behind the overlay");
        press(&app, Key::DownArrow);
        press(&app, Key::Return);
        assert_eq!(app.get_ocr().choice, 0, "{overlay}: nothing behind changes");
    }
}

// ---- Nothing behind an overlay takes the focus ----

#[test]
fn tab_never_reaches_a_control_behind_the_guide() {
    let app = window();
    let behind: Vec<_> = cycle(&app, Key::Tab).into_iter().chain(nav_items(&app).iter().map(place)).collect();
    for step in 0..4 {
        let app = window();
        app.set_guide_open(true);
        app.set_guide_step(step);
        for key in [Key::Tab, Key::Backtab] {
            let reached = cycle(&app, key);
            assert!(!reached.is_empty(), "guide step {step}: the focus reaches the guide's own controls");
            for at in reached {
                assert!(!behind.contains(&at), "guide step {step}: the focus went behind the guide to {at:?}");
            }
        }
        for _ in 0..PRESSES {
            press(&app, Key::Tab);
            press(&app, " ");
        }
        assert_eq!(app.get_page(), 0, "guide step {step}: no sidebar item was activated");
    }
}

#[test]
fn tab_never_reaches_a_control_behind_the_consent_dialog() {
    let app = window();
    let behind: Vec<_> = cycle(&app, Key::Tab).into_iter().chain(nav_items(&app).iter().map(place)).collect();
    let app = window();
    app.set_consent_host("api.example.com".into());
    app.set_consent_open(true);
    let reached = cycle(&app, Key::Tab);
    assert!(!reached.is_empty(), "the focus reaches the dialog's own controls");
    for at in reached {
        assert!(!behind.contains(&at), "the focus went behind the consent dialog to {at:?}");
    }
}

// ---- A long consent address can be read in full ----

#[test]
fn the_consent_dialog_gives_assistive_technology_the_full_address() {
    let app = window();
    let url = format!("https://api.example.com/v1/{}/chat/completions", "segment/".repeat(30));
    app.set_consent_host("api.example.com".into());
    app.set_consent_url(url.clone().into());
    app.set_consent_open(true);
    let wanted = url.clone();
    let holder = ElementQuery::from_root(&app)
        .match_predicate(move |element| [element.accessible_label(), element.accessible_description()].into_iter().flatten().any(|text| text.contains(wanted.as_str())))
        .find_first();
    assert!(holder.is_some(), "the dialog's label or description holds the whole address");
}

// ---- The slint.dev link ----

#[test]
fn the_slint_link_on_the_system_page_is_a_tab_stop() {
    let app = window();
    app.set_page(2);
    // Slint 1.19 has no link role: the link is a button.
    let link = by_role(&app, AccessibleRole::Button)
        .into_iter()
        .find(|element| element.accessible_label().is_some_and(|label| label.contains("slint.dev")))
        .expect("a focusable element labelled with slint.dev");
    assert!(tab_to(&app, &place(&link)), "Tab reaches the slint.dev link");
}

// ---- Guide cancel button, focus fallback on state change, NavItem click focus ----

#[test]
fn guide_step_1_local_has_cancel_button_only_while_saving() {
    // In guide step 1 (Local, translator_mode == 0), `saving = true` must expose a
    // focusable Cancel button whose Enter triggers `cancel-save`, while `saving = false`
    // must not trigger `cancel-save` from any Tab stop.
    let probe = window();
    probe.set_guide_open(true);
    probe.set_guide_step(1);
    probe.set_translator_mode(0);
    probe.set_saving(true);
    let saving_stops = cycle(&probe, Key::Tab);

    let mut cancel_stops = Vec::new();
    for target in &saving_stops {
        let app = window();
        app.set_guide_open(true);
        app.set_guide_step(1);
        app.set_translator_mode(0);
        app.set_saving(true);
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter = std::rc::Rc::clone(&calls);
        app.on_cancel_save(move || counter.set(counter.get() + 1));
        assert!(tab_to(&app, target), "Tab reaches {target:?}");
        let is_button = by_role(&app, AccessibleRole::Button).iter().any(|button| place(button) == *target);
        press(&app, Key::Return);
        if calls.get() > 0 && is_button {
            cancel_stops.push(target.clone());
        }
    }
    assert_eq!(
        cancel_stops.len(),
        1,
        "guide step 1 (Local, saving) must have one focusable button that triggers cancel-save"
    );

    let probe_idle = window();
    probe_idle.set_guide_open(true);
    probe_idle.set_guide_step(1);
    probe_idle.set_translator_mode(0);
    probe_idle.set_saving(false);
    let idle_stops = cycle(&probe_idle, Key::Tab);

    let mut idle_calls = 0usize;
    for target in &idle_stops {
        let app = window();
        app.set_guide_open(true);
        app.set_guide_step(1);
        app.set_translator_mode(0);
        app.set_saving(false);
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter = std::rc::Rc::clone(&calls);
        app.on_cancel_save(move || counter.set(counter.get() + 1));
        assert!(tab_to(&app, target), "Tab reaches {target:?}");
        press(&app, Key::Return);
        idle_calls += calls.get();
    }
    assert_eq!(idle_calls, 0, "guide step 1 (Local, not saving) must not trigger cancel-save");
}

#[test]
fn guide_step_1_moves_focus_to_cancel_when_saving_starts() {
    // When `saving` switches from false to true on guide step 1 (Local),
    // the previously focused control disappears and focus must move to the Cancel button.
    let app = window();
    app.set_guide_open(true);
    app.set_guide_step(1);
    app.set_translator_mode(0);
    app.set_saving(false);
    assert!(focused(&app).is_some(), "guide step 1 starts with a focused control");

    let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let counter = std::rc::Rc::clone(&calls);
    app.on_cancel_save(move || counter.set(counter.get() + 1));

    app.set_saving(true);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    let after = focused(&app).expect("focus must move to the Cancel button instead of being lost");
    assert!(
        by_role(&app, AccessibleRole::Button).iter().any(|button| place(button) == after),
        "the focused control after saving starts must be a button"
    );
    press(&app, Key::Return);
    assert_eq!(calls.get(), 1, "Enter on the focused button after saving starts must call cancel-save");
}

#[test]
fn guide_step_2_keeps_focus_when_pairing_finishes() {
    // When `paired_browsers` changes from 0 to 1 while a step-2 control
    // has focus, the control disappears and `focus-step-fallback()` must move focus to
    // the step's fallback control instead of leaving `focused()` as None.
    let app = window();
    app.set_guide_open(true);
    app.set_guide_step(2);
    app.set_paired_browsers(0);
    press(&app, Key::Tab);
    assert!(focused(&app).is_some(), "Tab reaches a control in guide step 2");

    app.set_paired_browsers(1);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    assert!(focused(&app).is_some(), "focus must not be lost when paired_browsers becomes 1");
}

#[test]
fn clicking_a_sidebar_item_moves_focus_to_that_item() {
    // Clicking a NavItem must also move keyboard focus to that NavItem so a
    // subsequent Enter activates the clicked item rather than the previously focused one.
    let app = window();
    let items = nav_items(&app);
    let browser = &items[1];
    let system = &items[3];
    assert!(tab_to(&app, &place(system)), "Tab reaches the fourth sidebar item");

    browser.mock_single_click(PointerEventButton::Left);
    assert_eq!(focused(&app), Some(place(browser)), "clicking a sidebar item moves focus to it");

    press(&app, Key::Return);
    assert_eq!(app.get_page(), PAGES[1], "Enter after clicking Trình duyệt keeps page 1");
}

// ---- Key repeat ignored on activation, focus fallback when model finishes ----

#[test]
fn repeated_return_does_not_cancel_saving_in_guide() {
    // In guide step 1 (Local, translator_mode == 0, saving == true), a repeated
    // Return key event (`WindowEvent::KeyPressRepeated`) on the Cancel button must not
    // trigger `cancel-save`, whereas a fresh KeyPressed/KeyReleased Return must trigger
    // it once.
    let probe = window();
    probe.set_guide_open(true);
    probe.set_guide_step(1);
    probe.set_translator_mode(0);
    probe.set_saving(true);
    let saving_stops = cycle(&probe, Key::Tab);

    let cancel_target = saving_stops
        .into_iter()
        .find(|target| {
            let app = window();
            app.set_guide_open(true);
            app.set_guide_step(1);
            app.set_translator_mode(0);
            app.set_saving(true);
            let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let counter = std::rc::Rc::clone(&calls);
            app.on_cancel_save(move || counter.set(counter.get() + 1));
            assert!(tab_to(&app, target), "Tab reaches {target:?}");
            let is_button = by_role(&app, AccessibleRole::Button).iter().any(|button| place(button) == *target);
            press(&app, Key::Return);
            calls.get() > 0 && is_button
        })
        .expect("guide step 1 (Local, saving) must have a focusable Cancel button");

    let app = window();
    app.set_guide_open(true);
    app.set_guide_step(1);
    app.set_translator_mode(0);
    app.set_saving(true);
    let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let counter = std::rc::Rc::clone(&calls);
    app.on_cancel_save(move || counter.set(counter.get() + 1));
    assert!(tab_to(&app, &cancel_target), "Tab reaches the Cancel button");

    app.window().dispatch_event(WindowEvent::KeyPressRepeated { text: Key::Return.into() });
    assert_eq!(calls.get(), 0, "repeated Return must not trigger cancel-save");

    press(&app, Key::Return);
    assert_eq!(calls.get(), 1, "a fresh Return press must trigger cancel-save once");
}

#[test]
fn repeated_enter_or_space_does_not_activate_sidebar_item() {
    // When focus is on the Trình duyệt sidebar item (`NavItem`) and `page` is 0,
    // `WindowEvent::KeyPressRepeated` for Return or Space must not activate the item.
    let app = window();
    app.set_page(0);
    let browser = place(&nav_items(&app)[1]);
    assert!(tab_to(&app, &browser), "Tab reaches the Trình duyệt sidebar item");

    app.window().dispatch_event(WindowEvent::KeyPressRepeated { text: Key::Return.into() });
    assert_eq!(app.get_page(), 0, "repeated Return must not switch pages");

    app.window().dispatch_event(WindowEvent::KeyPressRepeated { text: " ".into() });
    assert_eq!(app.get_page(), 0, "repeated Space must not switch pages");
}

#[test]
fn guide_step_1_moves_focus_to_primary_when_model_finishes() {
    // In guide step 1 (Local, `guide_model_done == false`, `saving == false`),
    // after Tabbing to a control, setting `gguf_name` and `guide_model_done = true`
    // must keep focus non-empty (moving it to the primary "Tiếp" button via
    // `focus-step-fallback()`) so pressing Enter advances `guide_step` to 2.
    let app = window();
    app.set_guide_open(true);
    app.set_guide_step(1);
    app.set_translator_mode(0);
    app.set_guide_model_done(false);
    app.set_saving(false);

    press(&app, Key::Tab);
    assert!(focused(&app).is_some(), "Tab reaches a control in guide step 1");

    app.set_gguf_name("model.gguf".into());
    app.set_guide_model_done(true);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));

    assert!(focused(&app).is_some(), "focus must move to the primary button instead of being lost");
    press(&app, Key::Return);
    assert_eq!(app.get_guide_step(), 2, "Enter on the focused primary button advances guide_step to 2");
}

// ---- Closing consent returns focus to the current page's sidebar item ----

#[test]
fn closing_consent_returns_focus_to_the_current_sidebar_item() {
    // When the first-run guide is closed and `consent_open` transitions from true to
    // false, focus must move to the NavItem of the current `page` (matching `PAGES` order).
    for (index, page) in PAGES.into_iter().enumerate() {
        let app = window();
        app.set_guide_open(false);
        app.set_page(page);
        let expected = place(&nav_items(&app)[index]);

        app.set_consent_host("api.example.com".into());
        app.set_consent_open(true);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
        assert!(focused(&app).is_some(), "page {page}: opening consent focuses the Cancel button");

        app.set_consent_open(false);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
        assert_eq!(
            focused(&app),
            Some(expected),
            "page {page}: closing consent returns focus to the current page's sidebar item"
        );
    }
}
