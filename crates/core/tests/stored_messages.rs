//! Stored error messages carry every language when created via public paths,
//! so rendering the same error value under `render_in(Lang::En, ...)` and
//! `render_in(Lang::Vi, ...)` produces the respective language regardless of the
//! language active when the error was constructed.

use manga_lens_core::contracts;
use manga_lens_core::gguf;
use manga_lens_core::i18n::{self, Lang};

#[test]
fn contract_error_carries_both_languages() {
    i18n::set(Lang::Vi);
    let input = serde_json::json!({
        "regions": [
            { "id": "a", "box": [10, 10, 100, 50] },
            { "id": "a", "box": [20, 20, 100, 50] }
        ]
    });
    let err = contracts::detections(&input).unwrap_err();

    assert_eq!(
        i18n::render_in(Lang::En, || err.to_string()),
        "Detector: duplicate or invalid region ID.",
    );
    assert_eq!(
        i18n::render_in(Lang::Vi, || err.to_string()),
        "Detector: mã vùng trùng hoặc không hợp lệ.",
    );
}

#[test]
fn gguf_invalid_error_carries_both_languages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.gguf");
    std::fs::write(&path, []).unwrap();

    i18n::set(Lang::Vi);
    let err = gguf::inspect(&path).unwrap_err();

    let en = i18n::render_in(Lang::En, || err.to_string());
    let vi = i18n::render_in(Lang::Vi, || err.to_string());
    assert!(en.contains("empty or oversized file"), "unexpected En: {en}");
    assert!(vi.contains("file rỗng hoặc quá lớn"), "unexpected Vi: {vi}");
}
