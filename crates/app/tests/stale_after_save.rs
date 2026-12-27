//! Pre-fix tests for `manga_lens_app::engine::stale_after_save`.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::path::PathBuf;

use manga_lens_app::engine::stale_after_save;
use manga_lens_core::api_config::{ApiConfig, ApiState, JsonFormat, STATE_VERSION};
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::save::Target;
use manga_lens_core::settings::{Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions};

fn temp_gguf_target() -> (tempfile::TempDir, PathBuf, Target) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("standby.gguf");
    std::fs::write(&path, b"gguf-standby-model").unwrap();
    let stamp = Stamp::of(&path).unwrap();
    let gguf = Gguf {
        path: path.clone(),
        sha256: "0".repeat(64),
        stamp,
        context_length: 8192,
    };
    let target = Target {
        settings: Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(Translator {
                gguf,
                options: TranslatorOptions::for_model(Device::Auto, 8192),
            }),
            detector: Stage { model: Detector::Ctd, device: Device::Cpu },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration: true,
            restorer_device: Device::Auto,
        },
        api: None,
    };
    (dir, path, target)
}

fn empty_local_target() -> Target {
    Target {
        settings: Settings {
            schema_version: SCHEMA_VERSION,
            translator: None,
            detector: Stage { model: Detector::Ctd, device: Device::Cpu },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration: true,
            restorer_device: Device::Auto,
        },
        api: None,
    }
}

fn api_mode_target() -> Target {
    let config_id = "0".repeat(32);
    Target {
        settings: empty_local_target().settings,
        api: Some(ApiState {
            schema_version: STATE_VERSION,
            enabled: true,
            consented_config_id: Some(config_id.clone()),
            connection: ApiConfig {
                url: "https://api.openai.com/v1/chat/completions".into(),
                model: "gpt-4o-mini".into(),
                format: JsonFormat::Text,
                max_tokens: 2048,
                temperature: None,
                daily_cap: None,
                config_id,
            },
        }),
    }
}

#[test]
fn deleted_standby_gguf_is_stale_when_local_not_verified() {
    let (_dir, path, target) = temp_gguf_target();
    std::fs::remove_file(&path).unwrap();
    assert!(stale_after_save(false, &target, false));
}

#[test]
fn modified_standby_gguf_is_stale_when_local_not_verified() {
    let (_dir, path, target) = temp_gguf_target();
    std::fs::write(&path, b"gguf-standby-model-modified-length").unwrap();
    assert!(stale_after_save(false, &target, false));
}

// Control: intact standby GGUF is not stale even when not verified in this Save.
#[test]
fn intact_standby_gguf_is_not_stale() {
    let (_dir, _path, target) = temp_gguf_target();
    assert!(!stale_after_save(false, &target, false));
    assert!(!stale_after_save(true, &target, false));
}

// Control: deleted file is ignored when this Save verified the local translator.
#[test]
fn deleted_gguf_is_not_stale_when_local_was_verified() {
    let (_dir, path, target) = temp_gguf_target();
    std::fs::remove_file(&path).unwrap();
    assert!(!stale_after_save(false, &target, true));
    assert!(!stale_after_save(true, &target, true));
}

// Control: API-mode targets preserve previous_stale.
#[test]
fn api_mode_preserves_previous_stale() {
    let target = api_mode_target();
    assert!(target.api_mode());
    assert!(stale_after_save(true, &target, false));
    assert!(!stale_after_save(false, &target, false));
}

// Control: no local translator and not API mode is never stale.
#[test]
fn no_local_translator_and_not_api_mode_is_not_stale() {
    let target = empty_local_target();
    assert!(!target.api_mode());
    assert!(target.local().is_none());
    assert!(!stale_after_save(false, &target, false));
    assert!(!stale_after_save(true, &target, false));
}
