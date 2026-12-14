//! The interface language is process-wide, so this check runs in its own test
//! binary: switching it next to the other tests would change their messages.

use manga_lens_core::i18n;
use manga_lens_core::preferences::PreferencesError;
use manga_lens_core::text::{self, Text};

#[test]
fn messages_follow_the_interface_language() {
    let restart = Text::StoppedUnexpectedlyClickRestart { name: "OCR".to_owned() };

    i18n::set(i18n::Lang::Vi);
    assert_eq!(text::say(&Text::Cancelled), "Đã hủy.");
    assert_eq!(text::say(&restart), "OCR dừng đột ngột. Bấm Khởi động lại.");
    assert_eq!(i18n::decimal_separator(), ',');
    assert_eq!(PreferencesError::SameLanguage.to_string(), "Ngôn ngữ dịch sang phải khác ngôn ngữ của truyện.");

    i18n::set(i18n::Lang::En);
    assert_eq!(text::say(&Text::Cancelled), "Cancelled.");
    assert_eq!(text::say(&restart), "OCR stopped unexpectedly. Click Restart.");
    assert_eq!(i18n::decimal_separator(), '.');
    assert_eq!(PreferencesError::SameLanguage.to_string(), "The translation must be into another language than the comic's.");
    i18n::set(i18n::Lang::Vi);
}
