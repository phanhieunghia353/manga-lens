//! Default OCR model, `Ocr::supports_gpu`, and `Field::OcrDevice` validation.

use std::path::Path;

use manga_lens_core::api_config::{ApiDraft, Mode};
use manga_lens_core::i18n::{self, Lang};
use manga_lens_core::settings::{
    self, Detector, Device, Draft, Field, Ocr, SCHEMA_VERSION, Settings, Stage, TranslatorOptions,
};

#[test]
fn first_run_default_ocr_is_nar_r16_on_auto_with_other_defaults_unchanged() {
    let draft = Draft::default();
    assert_eq!(draft.ocr, Stage { model: Ocr::NarR16, device: Device::Auto });
    assert_eq!(draft.mode, Mode::Local);
    assert_eq!(draft.api, ApiDraft::default());
    assert_eq!(draft.gguf, None);
    assert_eq!(draft.translator, TranslatorOptions::default());
    assert_eq!(draft.detector, Stage { model: Detector::PpOcrV6Small, device: Device::Auto });
    assert!(draft.restoration);
}

#[test]
fn saved_ocr_choice_is_preserved_across_draft_and_json_parse() {
    let make_settings = |ocr: Stage<Ocr>| Settings {
        schema_version: SCHEMA_VERSION,
        translator: None,
        detector: Stage { model: Detector::PpOcrV6Small, device: Device::Auto },
        ocr,
        restoration: true,
        restorer_device: Device::Auto,
    };

    let manga_auto = Stage { model: Ocr::MangaOcr, device: Device::Auto };
    assert_eq!(make_settings(manga_auto).draft().ocr, manga_auto);

    let valid_stages = [
        Stage { model: Ocr::MangaOcr, device: Device::Auto },
        Stage { model: Ocr::MangaOcr, device: Device::Cpu },
        Stage { model: Ocr::CharSpotSmall, device: Device::Auto },
        Stage { model: Ocr::CharSpotSmall, device: Device::Cpu },
        Stage { model: Ocr::CharSpotSmall, device: Device::Gpu },
        Stage { model: Ocr::NarR16, device: Device::Auto },
        Stage { model: Ocr::NarR16, device: Device::Cpu },
        Stage { model: Ocr::NarR16, device: Device::Gpu },
    ];

    for stage in valid_stages {
        let original = make_settings(stage);
        let bytes = settings::encode(&original).expect("encoding valid settings succeeds");
        let parsed = settings::parse(&bytes, Path::new("settings.json"))
            .expect("parsing valid settings succeeds");
        assert_eq!(parsed.ocr, stage);
        assert_eq!(parsed.draft().ocr, stage);
    }
}

#[test]
fn ocr_supports_gpu_is_false_only_for_manga_ocr() {
    const { assert!(!Ocr::MangaOcr.supports_gpu()) };
    const { assert!(Ocr::CharSpotSmall.supports_gpu()) };
    const { assert!(Ocr::NarR16.supports_gpu()) };
}

#[test]
fn manga_ocr_on_gpu_reports_ocr_device_issue_independently_in_both_modes_and_languages() {
    let models = [Ocr::NarR16, Ocr::CharSpotSmall, Ocr::MangaOcr];
    let devices = [Device::Auto, Device::Cpu, Device::Gpu];

    for mode in [Mode::Local, Mode::Api] {
        for model in models {
            for device in devices {
                let mut draft = Draft { mode, ..Draft::default() };
                draft.ocr = Stage { model, device };
                let ocr_issues: Vec<_> = draft
                    .issues()
                    .into_iter()
                    .filter(|issue| issue.field == Field::OcrDevice)
                    .collect();

                if model == Ocr::MangaOcr && device == Device::Gpu {
                    assert_eq!(ocr_issues.len(), 1, "mode={mode:?}");
                    let issue = ocr_issues.first().expect("checked len == 1");
                    i18n::render_in(Lang::Vi, || {
                        assert_eq!(
                            issue.message.get(),
                            "Manga OCR chỉ chạy CPU. Chọn Tự động/CPU hoặc dùng NAR R16 cho GPU."
                        );
                    });
                    i18n::render_in(Lang::En, || {
                        assert_eq!(
                            issue.message.get(),
                            "Manga OCR runs on the CPU only. Choose Automatic or CPU, or use NAR R16 for the GPU."
                        );
                    });
                } else {
                    assert!(ocr_issues.is_empty(), "mode={mode:?}, model={model:?}, device={device:?}");
                }
            }
        }
    }

    let both_wrong = Draft {
        detector: Stage { model: Detector::Ctd, device: Device::Gpu },
        ocr: Stage { model: Ocr::MangaOcr, device: Device::Gpu },
        ..Draft::default()
    };
    let issues = both_wrong.issues();
    assert_eq!(
        issues.iter().filter(|issue| issue.field == Field::DetectorDevice).count(),
        1
    );
    assert_eq!(
        issues.iter().filter(|issue| issue.field == Field::OcrDevice).count(),
        1
    );
}
