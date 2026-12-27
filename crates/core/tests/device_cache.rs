//! A page is never cached under a device the app does not know (`Actual::Unknown`).
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::path::PathBuf;
use std::sync::Arc;

use manga_lens_core::api::{Format, PageRequest};
use manga_lens_core::cache::CACHE_SCHEMA_VERSION;
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::identity::{Actual, Running};
use manga_lens_core::jobs::{Pipeline, TranslatorView};
use manga_lens_core::language::{Language, SourceLanguage};
use manga_lens_core::pipeline::{Active, ActiveTranslator, ImagePipeline, Ports};
use manga_lens_core::settings::{Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions};
use manga_lens_core::workers::{Secret, WorkerClient};

fn pipeline() -> ImagePipeline {
    let client = Arc::new(WorkerClient::new(Secret::new(), Secret::new()).unwrap());
    ImagePipeline::new(client, Ports { detector: 1, ocr: 2, restorer: 3, translator: 4 })
}

fn translator() -> Translator {
    Translator {
        gguf: Gguf { path: PathBuf::from(r"C:\test\model.gguf"), sha256: "0".repeat(64), stamp: Stamp { bytes: 64, modified_ns: None, created_ns: None }, context_length: 4096 },
        options: TranslatorOptions::for_model(Device::Auto, 4096),
    }
}

fn active(running: Running, translator_device: Actual) -> Active {
    Active {
        settings: Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(translator()),
            detector: Stage { model: Detector::PpOcrV6Small, device: Device::Auto },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration: false,
            restorer_device: Device::Auto,
        },
        running,
        bundle: "test-bundle".to_owned(),
        translator: ActiveTranslator::Local { translator: translator(), device: translator_device },
        lost_gpu: Arc::default(),
    }
}

fn request() -> PageRequest {
    PageRequest {
        image: "data:image/png;base64,AA==".to_owned(),
        format: Format::Png,
        width: 1,
        height: 1,
        image_sha256: "a".repeat(64),
        source: SourceLanguage::Known(Language::Ja),
        target: Language::Vi,
        bypass_cache: false,
        translator: TranslatorView::Local,
    }
}

#[test]
fn a_known_device_everywhere_gives_a_cache_key() {
    let running = Running { detector: Actual::Gpu, ocr: Actual::Cpu, restorer: None, translator: Some(Actual::Gpu) };
    assert!(pipeline().cache_key(&Arc::new(active(running, Actual::Gpu)), &request()).is_some());
}

#[test]
fn an_unknown_device_anywhere_gives_no_cache_key() {
    let known = Running { detector: Actual::Gpu, ocr: Actual::Cpu, restorer: None, translator: Some(Actual::Gpu) };
    let cases = [
        ("translator", Running { translator: Some(Actual::Unknown), ..known }, Actual::Unknown),
        ("ocr", Running { ocr: Actual::Unknown, ..known }, Actual::Gpu),
        ("detector", Running { detector: Actual::Unknown, ..known }, Actual::Gpu),
    ];
    for (name, running, translator_device) in cases {
        assert!(pipeline().cache_key(&Arc::new(active(running, translator_device)), &request()).is_none(), "{name}");
    }
}

#[test]
fn the_cache_schema_changed_so_old_entries_with_a_wrong_device_are_dropped() {
    // v10 could hold pages read on the CPU under a GPU key.
    assert_ne!(CACHE_SCHEMA_VERSION, "modules-v10-rust");
}
