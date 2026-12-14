//! Tests for `manga_lens_core::i18n`: `Lang`, `render_in`, `Msg::capture`,
//! `Msg::get`, `Msg::in_lang`, `Msg::en`, and `Msg::empty`/`is_empty`.

use std::fmt;
use std::sync::Mutex;

use manga_lens_core::i18n::{self, Lang, Msg};

/// Serialises tests that mutate the process-wide `i18n::set` language.
static LANG_LOCK: Mutex<()> = Mutex::new(());

struct InnerError;

impl fmt::Display for InnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match i18n::current() {
            Lang::Vi => "Lỗi trong",
            Lang::En => "Inner error",
        };
        f.write_str(text)
    }
}

struct OuterError(InnerError);

impl fmt::Display for OuterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outer = match i18n::current() {
            Lang::Vi => "Lỗi ngoài",
            Lang::En => "Outer error",
        };
        write!(f, "{outer}: {}", self.0)
    }
}

#[test]
fn lang_all_has_vi_and_en() {
    assert_eq!(Lang::ALL, [Lang::Vi, Lang::En]);
}

#[test]
fn render_in_restores_on_return_and_nested() {
    let _guard = LANG_LOCK.lock().unwrap();
    i18n::set(Lang::Vi);
    assert_eq!(i18n::current(), Lang::Vi);

    let outer = i18n::render_in(Lang::En, || {
        assert_eq!(i18n::current(), Lang::En);
        let inner = i18n::render_in(Lang::Vi, || {
            assert_eq!(i18n::current(), Lang::Vi);
            match i18n::current() { Lang::Vi => "Xin chào", Lang::En => "Hello" }.to_owned()
        });
        assert_eq!(inner, "Xin chào");
        assert_eq!(i18n::current(), Lang::En);
        match i18n::current() { Lang::Vi => "Xin chào", Lang::En => "Hello" }.to_owned()
    });

    assert_eq!(outer, "Hello");
    assert_eq!(i18n::current(), Lang::Vi);
}

#[test]
fn render_in_restores_after_caught_panic() {
    let _guard = LANG_LOCK.lock().unwrap();
    i18n::set(Lang::Vi);

    let result = std::panic::catch_unwind(|| {
        i18n::render_in(Lang::En, || {
            assert_eq!(i18n::current(), Lang::En);
            panic!("boom");
        });
    });

    assert!(result.is_err());
    assert_eq!(i18n::current(), Lang::Vi);

    // Nested panic inside outer render_in restores outer override.
    i18n::render_in(Lang::En, || {
        let inner = std::panic::catch_unwind(|| {
            i18n::render_in(Lang::Vi, || {
                assert_eq!(i18n::current(), Lang::Vi);
                panic!("inner boom");
            });
        });
        assert!(inner.is_err());
        assert_eq!(i18n::current(), Lang::En);
    });
    assert_eq!(i18n::current(), Lang::Vi);
}

#[test]
fn render_in_does_not_affect_other_threads() {
    let _guard = LANG_LOCK.lock().unwrap();
    i18n::set(Lang::Vi);

    i18n::render_in(Lang::En, || {
        assert_eq!(i18n::current(), Lang::En);
        let handle = std::thread::spawn(|| (i18n::current(), match i18n::current() { Lang::Vi => "Việt", Lang::En => "Eng" }.to_owned()));
        let (thread_lang, thread_text) = handle.join().unwrap();
        assert_eq!(thread_lang, Lang::Vi);
        assert_eq!(thread_text, "Việt");
        assert_eq!(i18n::current(), Lang::En);
    });

    assert_eq!(i18n::current(), Lang::Vi);
}

#[test]
fn msg_capture_nested_display_get_en_and_empty() {
    let _guard = LANG_LOCK.lock().unwrap();
    i18n::set(Lang::Vi);

    let err = OuterError(InnerError);
    let msg = Msg::capture(|| err.to_string());

    assert_eq!(msg.in_lang(Lang::Vi), "Lỗi ngoài: Lỗi trong");
    assert_eq!(msg.in_lang(Lang::En), "Outer error: Inner error");
    assert_eq!(msg.en(), "Outer error: Inner error");
    assert_eq!(msg.get(), "Lỗi ngoài: Lỗi trong");
    assert!(!msg.is_empty());

    i18n::set(Lang::En);
    assert_eq!(msg.get(), "Outer error: Inner error");

    i18n::render_in(Lang::Vi, || {
        assert_eq!(msg.get(), "Lỗi ngoài: Lỗi trong");
    });
    assert_eq!(msg.get(), "Outer error: Inner error");

    i18n::set(Lang::Vi);
    assert_eq!(msg.en(), "Outer error: Inner error");

    let empty = Msg::empty();
    assert!(empty.is_empty());
    assert_eq!(empty, Msg::default());
    assert_eq!(empty.in_lang(Lang::Vi), "");
    assert_eq!(empty.in_lang(Lang::En), "");
    assert_eq!(empty.get(), "");
    assert_eq!(empty.en(), "");
}

#[test]
fn msg_text_holds_every_language() {
    let message = i18n::render_in(Lang::Vi, || Msg::text(&manga_lens_core::text::Text::Cancelled));
    assert_eq!(message.in_lang(Lang::En), "Cancelled.");
    assert_eq!(message.in_lang(Lang::Vi), "Đã hủy.");
    assert_eq!(i18n::render_in(Lang::En, || message.to_string()), "Cancelled.");
}
