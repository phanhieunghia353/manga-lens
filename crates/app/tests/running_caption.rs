//! Tests for `running_on`, `lost_gpu_caption`, and `Captions::waiting(bool)`.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::sync::{Mutex, MutexGuard};

use manga_lens_app::view::{lost_gpu_caption, ocr_caption, ocr_cpu_note, running_on, stage_caption};
use manga_lens_app::window::Captions;
use manga_lens_core::i18n::{self, Lang};
use manga_lens_core::settings::{Device, Ocr};
use serde_json::json;

static I18N_LOCK: Mutex<()> = Mutex::new(());

struct LangGuard<'a> {
    _lock: MutexGuard<'a, ()>,
}

impl LangGuard<'_> {
    fn acquire(lang: Lang) -> Self {
        let lock = I18N_LOCK.lock().unwrap();
        i18n::set(lang);
        Self { _lock: lock }
    }
}

impl Drop for LangGuard<'_> {
    fn drop(&mut self) {
        i18n::set(Lang::Vi);
    }
}

#[test]
fn running_on_extracts_backend_or_device_and_feeds_stage_and_ocr_captions() {
    let _guard = LangGuard::acquire(Lang::Vi);

    assert_eq!(running_on(None), "");
    assert_eq!(running_on(Some(&json!({}))), "");
    assert_eq!(running_on(Some(&json!({"backend": "directml"}))), "");

    let directml = json!({"device": "gpu", "backend": "directml"});
    let cuda = json!({"device": "gpu", "backend": "cuda-native"});
    assert_eq!(running_on(Some(&directml)), "directml");
    assert_eq!(running_on(Some(&cuda)), "cuda");
    assert_eq!(running_on(Some(&json!({"device": "cpu"}))), "cpu");
    assert_eq!(running_on(Some(&json!({"device": "gpu"}))), "gpu");
    assert_eq!(running_on(Some(&json!({"device": "cuda:0"}))), "cuda:0");
    assert_eq!(running_on(Some(&json!({"device": "gpu", "backend": "other"}))), "gpu");

    assert_eq!(
        stage_caption(&running_on(Some(&directml)), Device::Auto, &ocr_cpu_note(Ocr::NarR16)),
        ("Đang chạy: GPU (DirectML)".to_owned(), false)
    );
    assert_eq!(
        stage_caption(&running_on(Some(&cuda)), Device::Auto, &ocr_cpu_note(Ocr::NarR16)),
        ("Đang chạy: GPU (CUDA)".to_owned(), false)
    );

    let (text, attention) = ocr_caption(&running_on(Some(&directml)), Device::Auto, Ocr::CharSpotSmall);
    assert!(text.contains("GPU (DirectML)") && text.contains("CPU"), "{text}");
    assert!(!attention);
}

#[test]
fn lost_gpu_caption_renders_in_vietnamese_and_english() {
    let _guard = LangGuard::acquire(Lang::Vi);

    i18n::set(Lang::Vi);
    assert_eq!(
        lost_gpu_caption(),
        ("Đang chạy: CPU (GPU ngừng hoạt động; mở lại app để thử lại)".to_owned(), true)
    );

    i18n::set(Lang::En);
    assert_eq!(
        lost_gpu_caption(),
        ("Running: CPU (the GPU stopped working; reopen the app to try it again)".to_owned(), true)
    );
}

#[test]
fn captions_waiting_matches_reloading_or_idle_translator_text() {
    let _guard = LangGuard::acquire(Lang::Vi);

    assert_eq!(Captions::waiting(true), Captions::reloading());

    let idle = Captions::waiting(false);
    assert_eq!(idle.translator.text.get(), "");
    assert!(!idle.translator.caution);
    for caption in [&idle.detector, &idle.ocr, &idle.restoration] {
        assert_eq!(caption.text.get(), "Nạp sau khi có model dịch");
        assert!(!caption.caution);
    }
}
