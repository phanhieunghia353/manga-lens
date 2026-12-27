//! Everything a page result depends on: the cache key of a job.
//!
//! The key holds the model files (by hash), the bundled catalog (by hash of
//! every lock), the options, the device each stage actually uses, restoration,
//! the prompt version and the page itself. Ports and paths are left out for
//! local workers. An API address and configuration ID distinguish results
//! obtained from different API configurations.

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::api_config::{ApiConfig, JsonFormat};
use crate::cache::{CacheError, Key};
use crate::fsx;
use crate::language::{Language, SourceLanguage};
use crate::paths::Layout;
use crate::settings::{Detector, Ocr, Settings, Translator};
use crate::translator::PROMPT_VERSION;

/// The bundled lock files that pin every model, runtime and catalog.
pub const LOCKS: [&str; 6] = ["ctd-lock.json", "detector-catalog-lock.json", "ocr-catalog-lock.json", "ocr-lock.json", "restorer-lock.json", "translator-lock.json"];

/// The device a stage really runs on, as its worker reports it ("Tự động" resolved).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Actual {
    Cpu,
    Gpu,
    /// The worker did not report a recognized device (missing, empty, or unknown).
    Unknown,
}

impl Actual {
    /// Normalizes a worker's `execution.device` string:
    /// `cuda`, `dml`, `directml`, `gpu`, `vulkan` (optionally with `:<index>`) → [`Self::Gpu`];
    /// `cpu` → [`Self::Cpu`]; anything else → [`Self::Unknown`].
    #[must_use]
    pub fn parse(device: &str) -> Self {
        let lower = device.trim().to_ascii_lowercase();
        if lower == "cpu" {
            return Self::Cpu;
        }
        let base = match lower.split_once(':') {
            Some((prefix, index)) if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) => prefix,
            Some(_) => return Self::Unknown,
            None => lower.as_str(),
        };
        if matches!(base, "cuda" | "dml" | "directml" | "gpu" | "vulkan") {
            Self::Gpu
        } else {
            Self::Unknown
        }
    }

    /// Normalizes an `execution.device` JSON value (missing or non-string → [`Self::Unknown`]).
    #[must_use]
    pub fn from_json(value: Option<&serde_json::Value>) -> Self {
        value.and_then(serde_json::Value::as_str).map_or(Self::Unknown, Self::parse)
    }
}

/// What the running workers report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Running {
    pub detector: Actual,
    pub ocr: Actual,
    /// Present only when background restoration is on.
    pub restorer: Option<Actual>,
    /// Actual llama-server device, present only when that worker runs.
    pub translator: Option<Actual>,
}

/// sha256 over every bundled lock file, read once at startup.
///
/// # Errors
/// A lock file is missing or larger than 1 MiB.
pub fn bundle_revision(layout: &Layout) -> Result<String, CacheError> {
    let mut hash = Sha256::new();
    for name in LOCKS {
        let path = layout.lock(name);
        let bytes = fsx::read_limited(&path, 1024 * 1024)?
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, format!("missing {}", path.display())))?;
        hash.update(name.as_bytes());
        hash.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        hash.update(&bytes);
    }
    Ok(hex::encode(hash.finalize()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Identity<'a> {
    prompt: &'static str,
    bundle: &'a str,
    translator: TranslatorIdentity<'a>,
    detector: (Detector, Actual),
    ocr: (Ocr, Actual),
    /// `None`: restoration is off.
    restorer: Option<Actual>,
    page: &'a Page<'a>,
}

#[derive(Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum TranslatorIdentity<'a> {
    Local {
        gguf_sha256: &'a str,
        context_size: u32,
        max_tokens: u32,
        temperature: f64,
        device: Actual,
    },
    Api {
        url: &'a str,
        config_id: &'a str,
        model: &'a str,
        max_tokens: u32,
        temperature: Option<f64>,
        format: JsonFormat,
    },
}

/// The page part of the key. The image is hashed from its decoded bytes, so
/// where it came from (img, canvas, CSS background) does not matter.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<'a> {
    pub image_sha256: &'a str,
    pub source: SourceLanguage,
    pub target: Language,
}

/// The cache key of a page translated by the managed llama worker.
///
/// # Errors
/// Serialization failure only.
pub fn key(bundle: &str, settings: &Settings, running: Running, page: &Page<'_>, translator: &Translator, device: Actual) -> Result<Key, CacheError> {
    let options = translator.options;
    key_with_translator(bundle, settings, running, page, TranslatorIdentity::Local {
        gguf_sha256: &translator.gguf.sha256,
        context_size: options.context_size,
        max_tokens: options.max_tokens,
        temperature: options.temperature,
        device,
    })
}

/// The cache key of a page translated by the API connection.
pub(crate) fn key_with_api(bundle: &str, settings: &Settings, running: Running, page: &Page<'_>, api: &ApiConfig) -> Result<Key, CacheError> {
    key_with_translator(bundle, settings, running, page, TranslatorIdentity::Api {
        url: &api.url,
        config_id: &api.config_id,
        model: &api.model,
        max_tokens: api.max_tokens,
        temperature: api.temperature,
        format: api.format,
    })
}

fn key_with_translator(bundle: &str, settings: &Settings, running: Running, page: &Page<'_>, translator: TranslatorIdentity<'_>) -> Result<Key, CacheError> {
    Key::new(&Identity {
        prompt: PROMPT_VERSION,
        bundle,
        translator,
        detector: (settings.detector.model, running.detector),
        ocr: (settings.ocr.model, running.ocr),
        restorer: running.restorer,
        page,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::tests::layout;
    use crate::settings::tests::sample;
    use std::path::Path;

    const RUNNING: Running = Running { detector: Actual::Cpu, ocr: Actual::Gpu, restorer: None, translator: Some(Actual::Gpu) };

    fn local_key(bundle: &str, settings: &Settings, running: Running, page: &Page<'_>) -> Result<Key, CacheError> {
        key(bundle, settings, running, page, settings.translator.as_ref().unwrap(), running.translator.unwrap())
    }

    #[test]
    fn local_translator_identity_keeps_its_json_and_field_order() {
        let identity = TranslatorIdentity::Local {
            gguf_sha256: "abcd",
            context_size: 4096,
            max_tokens: 2048,
            temperature: 0.25,
            device: Actual::Gpu,
        };
        let expected = r#"{"ggufSha256":"abcd","contextSize":4096,"maxTokens":2048,"temperature":0.25,"device":"gpu"}"#;
        assert_eq!(serde_json::to_value(&identity).unwrap(), serde_json::from_str::<serde_json::Value>(expected).unwrap());
        assert_eq!(serde_json::to_string(&identity).unwrap(), expected);
    }

    #[test]
    fn api_fields_change_the_key_and_keep_it_distinct_from_local() {
        let (_folder, layout) = layout();
        let settings = sample(&layout.root().join("m.gguf"));
        let page = Page { image_sha256: "ab", source: SourceLanguage::Auto, target: Language::En };
        let local = local_key("bundle", &settings, RUNNING, &page).unwrap();
        let api = ApiConfig {
            url: "https://api.example.com/v1/chat/completions".into(),
            config_id: "0123456789abcdef0123456789abcdef".into(),
            model: "provider/model".into(),
            max_tokens: 2048,
            temperature: None,
            format: JsonFormat::JsonSchema,
            daily_cap: None,
        };
        let api_key = |config: &ApiConfig| key_with_api("bundle", &settings, RUNNING, &page, config).unwrap();
        let base = api_key(&api);
        assert_ne!(base, local);
        for modified in [
            ApiConfig { url: "https://api.example.com/other/v1/chat/completions".into(), ..api.clone() },
            ApiConfig { config_id: "fedcba9876543210fedcba9876543210".into(), ..api.clone() },
            ApiConfig { model: "provider/other".into(), ..api.clone() },
            ApiConfig { max_tokens: 1024, ..api.clone() },
            ApiConfig { temperature: Some(0.25), ..api.clone() },
            ApiConfig { format: JsonFormat::Text, ..api.clone() },
        ] {
            let changed = api_key(&modified);
            assert_ne!(changed, base);
            assert_ne!(changed, local);
        }
        assert_eq!(api_key(&ApiConfig { daily_cap: Some(1000), ..api }), base);
    }

    #[test]
    fn every_result_input_changes_the_key_and_nothing_else_does() {
        let (_folder, layout) = layout();
        let settings = sample(&layout.root().join("m.gguf"));
        let page = Page { image_sha256: "ab", source: SourceLanguage::Auto, target: Language::Vi };
        let base = local_key("bundle", &settings, RUNNING, &page).unwrap();

        let mut moved = settings.clone();
        moved.translator.as_mut().unwrap().gguf.path = layout.root().join("elsewhere/m.gguf");
        moved.ocr.device = crate::settings::Device::Auto;
        moved.restorer_device = crate::settings::Device::Gpu;
        assert_eq!(local_key("bundle", &moved, RUNNING, &page).unwrap(), base, "path and chosen device do not matter, the actual one does");

        let mut warmer = settings.clone();
        warmer.translator.as_mut().unwrap().options.temperature = 0.3;
        let changed = [
            local_key("other", &settings, RUNNING, &page),
            local_key("bundle", &settings, Running { ocr: Actual::Cpu, ..RUNNING }, &page),
            local_key("bundle", &settings, Running { translator: Some(Actual::Cpu), ..RUNNING }, &page),
            local_key("bundle", &settings, Running { restorer: Some(Actual::Cpu), ..RUNNING }, &page),
            local_key("bundle", &warmer, RUNNING, &page),
            local_key("bundle", &settings, RUNNING, &Page { target: Language::En, ..page }),
            local_key("bundle", &settings, RUNNING, &Page { image_sha256: "cd", ..page }),
        ];
        for (index, other) in changed.into_iter().enumerate() {
            assert_ne!(other.unwrap(), base, "change {index}");
        }
    }

    #[test]
    fn bundle_revision_covers_every_lock() {
        let (_folder, layout) = layout();
        let reader = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reader");
        for name in LOCKS {
            std::fs::copy(reader.join(name), layout.lock(name)).unwrap();
        }
        let before = bundle_revision(&layout).unwrap();
        let path = layout.lock("detector-catalog-lock.json");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();
        assert_ne!(bundle_revision(&layout).unwrap(), before);
        std::fs::remove_file(&path).unwrap();
        assert!(bundle_revision(&layout).is_err());
    }
}
