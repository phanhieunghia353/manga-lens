//! `.runtime/settings.json`: the single source of the user's model and runtime
//! choices (schema version 1).
//!
//! The desktop window edits a [`Draft`]. Only the Save transaction
//! ([`crate::save`]) turns a draft into [`Settings`] and writes them. The files
//! the Python workers read are projections of these settings
//! ([`crate::projection`]), regenerated on every start and every Save.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::api_config::{API_MAX_TOKENS, ApiConfigError, ApiDraft, KeyIntent, Mode, valid_model};
use crate::api_key::{ApiUrl, UrlError};
use crate::fsx;
use crate::gguf::Gguf;
use crate::paths::Layout;

pub const SCHEMA_VERSION: u32 = 1;
/// The file holds a handful of fields and one path; anything larger is not ours.
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Auto,
    Cpu,
    Gpu,
}

impl Device {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
        }
    }
}

/// Text detectors of `reader/detector-catalog-lock.json` (plus the bundled CTD).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Detector {
    #[serde(rename = "ppocrv6-small")]
    PpOcrV6Small,
    #[serde(rename = "ctd")]
    Ctd,
}

impl Detector {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::PpOcrV6Small => "ppocrv6-small",
            Self::Ctd => "ctd",
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::PpOcrV6Small => "PP-OCRv6 small",
            Self::Ctd => "CTD",
        }
    }

    /// CTD runs through the CPU backend of `OpenCV` only.
    #[must_use]
    pub const fn supports_gpu(self) -> bool {
        matches!(self, Self::PpOcrV6Small)
    }
}

/// OCR models: Manga OCR (bundled snapshot) and `reader/ocr-catalog-lock.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ocr {
    #[serde(rename = "manga-ocr")]
    MangaOcr,
    #[serde(rename = "charspot-small")]
    CharSpotSmall,
    #[serde(rename = "nar-r16")]
    NarR16,
}

impl Ocr {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::MangaOcr => "manga-ocr",
            Self::CharSpotSmall => "charspot-small",
            Self::NarR16 => "nar-r16",
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MangaOcr => "Manga OCR",
            Self::CharSpotSmall => "CharSpot Small",
            Self::NarR16 => "NAR Small R16",
        }
    }

    /// Manga OCR runs through `PyTorch`, and the bundled one is the CPU build.
    #[must_use]
    pub const fn supports_gpu(self) -> bool {
        !matches!(self, Self::MangaOcr)
    }
}

/// A model choice for one pipeline stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage<M> {
    pub model: M,
    pub device: Device,
}

/// llama-server options that do not depend on which GGUF is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TranslatorOptions {
    pub device: Device,
    pub context_size: u32,
    pub max_tokens: u32,
    pub temperature: f64,
}

pub const CONTEXT_RANGE: std::ops::RangeInclusive<u32> = 2048..=16384;
pub const MAX_TOKENS_RANGE: std::ops::RangeInclusive<u32> = 256..=4096;
pub const TEMPERATURE_RANGE: std::ops::RangeInclusive<f64> = 0.0..=2.0;

impl Default for TranslatorOptions {
    fn default() -> Self {
        Self { device: Device::Auto, context_size: 16384, max_tokens: 4096, temperature: 0.2 }
    }
}

impl TranslatorOptions {
    /// Defaults for a model whose GGUF header declares `context_length`: as much
    /// context as the app allows, half of it for output.
    #[must_use]
    pub fn for_model(device: Device, context_length: u32) -> Self {
        let context_size = context_length.clamp(*CONTEXT_RANGE.start(), *CONTEXT_RANGE.end());
        Self { device, context_size, max_tokens: (context_size / 2).min(*MAX_TOKENS_RANGE.end()), ..Self::default() }
    }
}

/// The saved, verified configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Settings {
    pub schema_version: u32,
    /// The saved local translator, if the user has chosen one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translator: Option<Translator>,
    pub detector: Stage<Detector>,
    pub ocr: Stage<Ocr>,
    pub restoration: bool,
    /// Kept while `restoration` is off. Missing before 0.26, when the restorer had only the CPU.
    #[serde(default = "automatic")]
    pub restorer_device: Device,
}

const fn automatic() -> Device {
    Device::Auto
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Translator {
    /// The user's GGUF, which stays where the user keeps it. Its hash and stamp
    /// were taken when it was saved.
    pub gguf: Gguf,
    pub options: TranslatorOptions,
}

/// What the desktop window edits. `gguf` is a path only: hashing and header
/// checks happen when the draft is saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    /// The selected translation mode.
    pub mode: Mode,
    /// The non-secret API form fields.
    pub api: ApiDraft,
    pub gguf: Option<PathBuf>,
    pub translator: TranslatorOptions,
    pub detector: Stage<Detector>,
    pub ocr: Stage<Ocr>,
    pub restoration: bool,
    pub restorer_device: Device,
}

impl Default for Draft {
    /// First run: no GGUF yet, catalog defaults for the image models.
    fn default() -> Self {
        Self {
            mode: Mode::Local,
            api: ApiDraft::default(),
            gguf: None,
            translator: TranslatorOptions::default(),
            detector: Stage { model: Detector::PpOcrV6Small, device: Device::Auto },
            ocr: Stage { model: Ocr::NarR16, device: Device::Auto },
            restoration: true,
            restorer_device: Device::Auto,
        }
    }
}

impl Settings {
    /// Builds a local draft. Use `save::draft_of` when API state is available.
    #[must_use]
    pub fn draft(&self) -> Draft {
        Draft {
            mode: Mode::Local,
            api: ApiDraft::default(),
            gguf: self.translator.as_ref().map(|translator| translator.gguf.path.clone()),
            translator: self.translator.as_ref().map_or_else(TranslatorOptions::default, |translator| translator.options),
            detector: self.detector,
            ocr: self.ocr,
            restoration: self.restoration,
            restorer_device: self.restorer_device,
        }
    }
}

/// One edited field of the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Gguf,
    TranslatorDevice,
    ContextSize,
    MaxTokens,
    Temperature,
    DetectorModel,
    DetectorDevice,
    OcrModel,
    OcrDevice,
    Restoration,
    RestorerDevice,
    /// Translation mode.
    Mode,
    /// Canonical API address.
    ApiUrl,
    /// API model identifier.
    ApiModel,
    /// Intent to replace or forget the key.
    ApiKey,
    /// Daily API token cap.
    ApiCap,
    /// API maximum output tokens.
    ApiMaxTokens,
}

impl Change {
    /// All fields tracked by the Save transaction.
    pub const ALL: [Self; 17] = [
        Self::Gguf,
        Self::TranslatorDevice,
        Self::ContextSize,
        Self::MaxTokens,
        Self::Temperature,
        Self::DetectorModel,
        Self::DetectorDevice,
        Self::OcrModel,
        Self::OcrDevice,
        Self::Restoration,
        Self::RestorerDevice,
        Self::Mode,
        Self::ApiUrl,
        Self::ApiModel,
        Self::ApiKey,
        Self::ApiCap,
        Self::ApiMaxTokens,
    ];

    const fn bit(self) -> u32 {
        match self {
            Self::Gguf => 1,
            Self::TranslatorDevice => 1 << 1,
            Self::ContextSize => 1 << 2,
            Self::MaxTokens => 1 << 3,
            Self::Temperature => 1 << 4,
            Self::DetectorModel => 1 << 5,
            Self::DetectorDevice => 1 << 6,
            Self::OcrModel => 1 << 7,
            Self::OcrDevice => 1 << 8,
            Self::Restoration => 1 << 9,
            Self::Mode => 1 << 10,
            Self::ApiUrl => 1 << 11,
            Self::ApiModel => 1 << 12,
            Self::ApiKey => 1 << 13,
            Self::ApiCap => 1 << 14,
            Self::ApiMaxTokens => 1 << 15,
            Self::RestorerDevice => 1 << 16,
        }
    }

    /// Whether this field differs between two drafts.
    fn differs(self, a: &Draft, b: &Draft) -> bool {
        match self {
            Self::Gguf => a.gguf != b.gguf,
            Self::TranslatorDevice => a.translator.device != b.translator.device,
            Self::ContextSize => a.translator.context_size != b.translator.context_size,
            Self::MaxTokens => a.translator.max_tokens != b.translator.max_tokens,
            // Both values went through the same parser, so exact comparison is right.
            Self::Temperature => a.translator.temperature.to_bits() != b.translator.temperature.to_bits(),
            Self::DetectorModel => a.detector.model != b.detector.model,
            Self::DetectorDevice => a.detector.device != b.detector.device,
            Self::OcrModel => a.ocr.model != b.ocr.model,
            Self::OcrDevice => a.ocr.device != b.ocr.device,
            Self::Restoration => a.restoration != b.restoration,
            Self::RestorerDevice => a.restorer_device != b.restorer_device,
            Self::Mode => a.mode != b.mode,
            Self::ApiUrl if a.api.url == b.api.url => false,
            Self::ApiUrl => match (ApiUrl::parse(&a.api.url), ApiUrl::parse(&b.api.url)) {
                (Ok(a), Ok(b)) => a.as_str() != b.as_str(),
                _ => a.api.url != b.api.url,
            },
            Self::ApiModel => a.api.model != b.api.model,
            Self::ApiKey => b.api.key != KeyIntent::Keep,
            Self::ApiCap => a.api.daily_cap != b.api.daily_cap,
            Self::ApiMaxTokens => a.api.max_tokens != b.api.max_tokens,
        }
    }
}

/// The set of fields a draft changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes(u32);

impl Changes {
    /// On first run, image stages and the chosen translator need setup.
    #[must_use]
    pub fn between(saved: Option<&Draft>, draft: &Draft) -> Self {
        let defaults;
        let baseline = if let Some(saved) = saved {
            saved
        } else {
            defaults = Draft::default();
            &defaults
        };
        Change::ALL
            .into_iter()
            .filter(|change| {
                if saved.is_some() {
                    return change.differs(baseline, draft);
                }
                match change {
                    Change::Mode | Change::ApiUrl | Change::ApiModel | Change::ApiKey | Change::ApiCap | Change::ApiMaxTokens => change.differs(baseline, draft),
                    Change::Gguf | Change::TranslatorDevice | Change::ContextSize | Change::MaxTokens | Change::Temperature => draft.mode == Mode::Local,
                    _ => true,
                }
            })
            .fold(Self::default(), Self::with)
    }

    #[must_use]
    pub const fn with(self, change: Change) -> Self {
        Self(self.0 | change.bit())
    }

    #[must_use]
    pub const fn contains(self, change: Change) -> bool {
        self.0 & change.bit() != 0
    }

    /// The number shown on the Save bar ("3 thay đổi").
    #[must_use]
    pub const fn count(self) -> u32 {
        self.0.count_ones()
    }

    fn any(self, changes: &[Change]) -> bool {
        changes.iter().any(|change| self.contains(*change))
    }

    /// Whether the translation stage needs to be verified.
    #[must_use]
    pub fn translator(self) -> bool {
        self.any(&[
            Change::Gguf, Change::TranslatorDevice, Change::ContextSize, Change::MaxTokens, Change::Temperature,
            Change::Mode, Change::ApiUrl, Change::ApiModel, Change::ApiKey, Change::ApiMaxTokens,
        ])
    }

    #[must_use]
    pub fn detector(self) -> bool {
        self.any(&[Change::DetectorModel, Change::DetectorDevice])
    }

    #[must_use]
    pub fn restorer(self) -> bool {
        self.any(&[Change::Restoration, Change::RestorerDevice])
    }

    #[must_use]
    pub fn ocr(self) -> bool {
        self.any(&[Change::OcrModel, Change::OcrDevice])
    }
}

/// A form field that holds an invalid value, for the message under that field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Gguf,
    ContextSize,
    MaxTokens,
    Temperature,
    DetectorDevice,
    OcrDevice,
    /// The selected translation mode.
    Mode,
    /// The API address.
    ApiUrl,
    /// The API model identifier.
    ApiModel,
    /// The API key entry.
    ApiKey,
    /// The daily API token cap.
    ApiCap,
    /// The API maximum output tokens.
    ApiMaxTokens,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub field: Field,
    pub message: Msg,
}

// API form validation returns the same typed field issues as the local form.
impl ApiDraft {
    /// Form problems that can be checked without the saved state.
    #[must_use]
    pub fn issues(&self) -> Vec<Issue> {
        self.issues_for_url(ApiUrl::parse(&self.url).as_ref())
    }

    pub(crate) fn issues_for_url(&self, url: Result<&ApiUrl, &UrlError>) -> Vec<Issue> {
        let mut issues = Vec::new();
        if let Err(error) = url {
            issues.push(Issue { field: Field::ApiUrl, message: Msg::capture(|| error.to_string()) });
        }
        if !valid_model(&self.model) {
            issues.push(Issue { field: Field::ApiModel, message: Msg::capture(|| ApiConfigError::Model.to_string()) });
        }
        if !API_MAX_TOKENS.contains(&self.max_tokens) {
            issues.push(Issue { field: Field::ApiMaxTokens, message: Msg::text(&Text::EnterNumberFrom) });
        }
        if self.daily_cap == Some(0) {
            issues.push(Issue { field: Field::ApiCap, message: Msg::capture(|| ApiConfigError::DailyCap.to_string()) });
        }
        if self.key == KeyIntent::Replace && matches!(url, Ok(ApiUrl::Loopback(_))) {
            issues.push(Issue { field: Field::ApiKey, message: Msg::text(&Text::LocalAddressUsesNoKey) });
        }
        issues
    }
}

impl Draft {
    /// Problems the window can show before Save, without touching any file.
    #[must_use]
    pub fn issues(&self) -> Vec<Issue> {
        let mut issues = match self.mode {
            Mode::Local => self.local_issues(),
            Mode::Api => self.api.issues(),
        };
        issues.extend(self.device_issues());
        issues
    }

    fn local_issues(&self) -> Vec<Issue> {
        let mut issues = Vec::new();
        let mut push = |field, text: Text| issues.push(Issue { field, message: Msg::text(&text) });
        match &self.gguf {
            None => push(Field::Gguf, Text::ChooseGgufFileTranslationModel),
            Some(path) if !path.is_absolute() => push(Field::Gguf, Text::FullPathGgufFileNeeded),
            Some(_) => {}
        }
        let options = &self.translator;
        if !CONTEXT_RANGE.contains(&options.context_size) {
            push(Field::ContextSize, Text::ContextFromTokens);
        }
        if !MAX_TOKENS_RANGE.contains(&options.max_tokens) || options.max_tokens > options.context_size / 2 {
            push(Field::MaxTokens, Text::FromTokensAtMostHalfContext);
        }
        if !TEMPERATURE_RANGE.contains(&options.temperature) {
            push(Field::Temperature, Text::TemperatureFrom);
        }
        issues
    }

    /// GPU chosen for an image model that runs on the CPU only.
    pub(crate) fn device_issues(&self) -> Vec<Issue> {
        let mut issues = Vec::new();
        if self.detector.device == Device::Gpu && !self.detector.model.supports_gpu() {
            issues.push(Issue { field: Field::DetectorDevice, message: Msg::text(&Text::CtdRunsCpuOnlyChooseAutomatic) });
        }
        if self.ocr.device == Device::Gpu && !self.ocr.model.supports_gpu() {
            issues.push(Issue { field: Field::OcrDevice, message: Msg::text(&Text::MangaOcrRunsCpuOnlyChooseAutomatic) });
        }
        issues
    }
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("{}", say(&Text::CouldNotRead { path: arg(&.path), source: arg(&.source) }))]
    Read { path: String, source: std::io::Error },
    #[error("{}", say(&Text::SavedConfigurationBrokenFromAnotherVersion { path: arg(&.path), reason: arg(&.reason) }))]
    Invalid { path: String, reason: Msg },
    #[error("{}", say(&Text::CouldNotWriteConfiguration { e0: arg(&.0) }))]
    Encode(#[from] serde_json::Error),
}

fn invalid(path: &Path, reason: Msg) -> SettingsError {
    SettingsError::Invalid { path: path.display().to_string(), reason }
}

/// Parses and checks saved settings (also used for the Save journal's copies).
///
/// # Errors
/// [`SettingsError::Invalid`] when the bytes are not version-1 settings with valid values.
pub fn parse(bytes: &[u8], path: &Path) -> Result<Settings, SettingsError> {
    let settings: Settings = serde_json::from_slice(fsx::strip_bom(bytes)).map_err(|error| invalid(path, Msg::capture(|| format!("{error}."))))?;
    if settings.schema_version != SCHEMA_VERSION {
        return Err(invalid(path, Msg::capture(|| say(&Text::ConfigurationVersionNotSupported { version: arg(&settings.schema_version) }))));
    }
    if let Some(translator) = &settings.translator {
        translator.gguf.check().map_err(|reason| invalid(path, Msg::text(&reason)))?;
        if translator.options.context_size > translator.gguf.context_length {
            return Err(invalid(path, Msg::capture(|| say(&Text::ContextOverModelSLimitTokens { limit: arg(&translator.gguf.context_length) }))));
        }
    }
    let draft = settings.draft();
    let issues = if settings.translator.is_some() { draft.issues() } else { draft.device_issues() };
    let issue = issues.into_iter().next();
    if let Some(issue) = issue {
        return Err(invalid(path, issue.message));
    }
    Ok(settings)
}

/// The saved settings, or `None` before the first Save.
///
/// # Errors
/// The file cannot be read, or holds invalid settings. It is never rewritten here.
pub fn load(layout: &Layout) -> Result<Option<Settings>, SettingsError> {
    let path = layout.settings();
    let bytes = fsx::read_limited(&path, MAX_BYTES).map_err(|source| SettingsError::Read { path: path.display().to_string(), source })?;
    bytes.map(|bytes| parse(&bytes, &path)).transpose()
}

/// The exact bytes written to `settings.json`.
///
/// # Errors
/// Serialization fails only for a path that is not valid Unicode.
pub fn encode(settings: &Settings) -> Result<Vec<u8>, SettingsError> {
    let mut bytes = serde_json::to_vec_pretty(settings)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gguf::Stamp;

    pub(crate) fn sample(path: &Path) -> Settings {
        Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(Translator {
                gguf: Gguf {
                    path: path.to_path_buf(),
                    sha256: "a".repeat(64),
                    stamp: Stamp { bytes: 4096, modified_ns: Some(1), created_ns: None },
                    context_length: 32768,
                },
                options: TranslatorOptions::default(),
            }),
            detector: Stage { model: Detector::Ctd, device: Device::Cpu },
            ocr: Stage { model: Ocr::CharSpotSmall, device: Device::Gpu },
            restoration: false,
            restorer_device: Device::Auto,
        }
    }

    #[test]
    fn settings_round_trip_through_the_file_format() {
        let folder = tempfile::tempdir().unwrap();
        let settings = sample(&folder.path().join("model.gguf"));
        let bytes = encode(&settings).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("\"model\": \"ctd\"") && text.contains("\"contextSize\": 16384"), "{text}");
        assert_eq!(parse(&bytes, Path::new("settings.json")).unwrap(), settings);
    }

    #[test]
    fn settings_without_a_translator_are_valid() {
        let mut settings = sample(Path::new("unused.gguf"));
        settings.translator = None;
        let path = Path::new("settings.json");
        let bytes = encode(&settings).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap().get("translator").is_none());
        assert_eq!(parse(&bytes, path).unwrap(), settings);
        settings.detector.device = Device::Gpu;
        assert!(parse(&encode(&settings).unwrap(), path).is_err());
    }

    #[test]
    fn unknown_fields_and_invalid_values_are_rejected() {
        let folder = tempfile::tempdir().unwrap();
        let mut value = serde_json::to_value(sample(&folder.path().join("m.gguf"))).unwrap();
        value["extra"] = true.into();
        assert!(parse(value.to_string().as_bytes(), Path::new("s")).is_err());

        let mut gpu_ctd = sample(&folder.path().join("m.gguf"));
        gpu_ctd.detector.device = Device::Gpu;
        let error = parse(&encode(&gpu_ctd).unwrap(), Path::new("s")).unwrap_err().to_string();
        assert!(error.contains("CTD chỉ chạy CPU"), "{error}");

        let mut relative = sample(Path::new("model.gguf"));
        relative.translator.as_mut().unwrap().options.max_tokens = 9000;
        assert!(parse(&encode(&relative).unwrap(), Path::new("s")).is_err());
    }

    #[test]
    fn issues_name_the_field_to_fix() {
        let mut draft = Draft::default();
        draft.translator.context_size = 4096;
        draft.translator.max_tokens = 4096;
        draft.translator.temperature = 2.5;
        let fields: Vec<Field> = draft.issues().into_iter().map(|issue| issue.field).collect();
        assert_eq!(fields, [Field::Gguf, Field::MaxTokens, Field::Temperature]);
    }

    #[test]
    fn changes_count_each_edited_field() {
        let folder = tempfile::tempdir().unwrap();
        let saved = sample(&folder.path().join("m.gguf")).draft();
        let mut draft = saved.clone();
        assert_eq!(Changes::between(Some(&saved), &draft).count(), 0);
        draft.detector.model = Detector::PpOcrV6Small;
        draft.ocr.device = Device::Cpu;
        let changes = Changes::between(Some(&saved), &draft);
        assert_eq!(changes.count(), 2);
        assert!(changes.detector() && changes.ocr() && !changes.translator());
        assert_eq!(Changes::between(None, &draft).count(), 11);

        let mut edited_api = saved.clone();
        edited_api.api.max_tokens = 12000;
        let api_changes = Changes::between(Some(&saved), &edited_api);
        assert_eq!(api_changes, Changes::default().with(Change::ApiMaxTokens));
        assert_eq!(api_changes.count(), 1);
        assert!(api_changes.translator());
    }

    #[test]
    fn model_defaults_follow_the_gguf_context() {
        let small = TranslatorOptions::for_model(Device::Cpu, 4096);
        assert_eq!((small.context_size, small.max_tokens), (4096, 2048));
        let large = TranslatorOptions::for_model(Device::Auto, 131_072);
        assert_eq!((large.context_size, large.max_tokens), (16384, 4096));
    }
}
