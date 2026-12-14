//! Non-secret configuration for a user's translation API.

use crate::text::{Text, arg, say};
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::api_key::{ApiUrl, UrlError};
use crate::{fsx, translator};

/// API configuration filename in the app's runtime directory.
pub const FILE: &str = "api.json";
/// Schema version of the saved API state.
pub const STATE_VERSION: u32 = 1;
/// Default for a new API connection: room for a reasoning model's thinking, and within `DeepSeek`'s 8192 limit.
pub const API_MAX_TOKENS_DEFAULT: u32 = 8192;
/// Editable output token limit range for an API connection.
pub const API_MAX_TOKENS: std::ops::RangeInclusive<u32> = 256..=32768;
const MAX_BYTES: u64 = 64 * 1024;

/// Response format requested from the provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JsonFormat {
    /// Strict JSON schema for the requested regions.
    JsonSchema,
    /// A JSON object with the shape described in the prompt.
    JsonObject,
    /// A plain text response parsed as JSON by the translator.
    Text,
}

impl From<JsonFormat> for translator::Format {
    fn from(format: JsonFormat) -> Self {
        match format {
            JsonFormat::JsonSchema => Self::JsonSchema,
            JsonFormat::JsonObject => Self::JsonObject,
            JsonFormat::Text => Self::Text,
        }
    }
}

/// Saved API settings. The key is stored separately by [`crate::api_key`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ApiConfig {
    /// The canonical, complete chat completions URL.
    pub url: String,
    /// The provider's model identifier.
    pub model: String,
    /// The requested response format.
    pub format: JsonFormat,
    /// Maximum output tokens for one request.
    pub max_tokens: u32,
    /// Sampling temperature, if overridden.
    pub temperature: Option<f64>,
    /// Daily token cap, if set.
    pub daily_cap: Option<u64>,
    /// Opaque cache identity, regenerated whenever the address or key changes.
    pub config_id: String,
}

/// Why the API settings could not be validated, read or written.
#[derive(Debug, Error)]
pub enum ApiConfigError {
    /// The address is invalid.
    #[error(transparent)]
    Url(#[from] UrlError),
    /// The stored address differs from its canonical form.
    #[error("{}", say(&Text::ApiAddressMustSavedCanonicalForm))]
    CanonicalUrl,
    /// The model identifier is invalid.
    #[error("{}", say(&Text::ApiModelNameMustPrintableAscii))]
    Model,
    /// The output token limit is outside the accepted range.
    #[error("{}", say(&Text::MaximumTokensPerRequestMustBetween))]
    MaxTokens,
    /// The sampling temperature is outside the accepted range.
    #[error("{}", say(&Text::TemperatureMustFiniteNumberBetween))]
    Temperature,
    /// A daily cap, when present, must be positive.
    #[error("{}", say(&Text::DailyTokenCapMustAtLeast))]
    DailyCap,
    /// The configuration ID has the wrong length or alphabet.
    #[error("{}", say(&Text::ApiConfigurationIdMustExactlyLowercase))]
    ConfigId,
    /// The saved state uses an unsupported schema version.
    #[error("{}", say(&Text::ApiConfigurationVersionNotSupported))]
    Version,
    /// The file could not be decoded or encoded as the configuration schema.
    #[error("{}", say(&Text::ApiConfigurationFileContainsInvalidJson))]
    Json,
    /// The file could not be read or written, or exceeded the size limit.
    #[error("{}", say(&Text::CouldNotReadWriteApiConfiguration { cause: arg(&.0) }))]
    Io(#[from] std::io::Error),
}

impl ApiConfig {
    /// Validates every field and returns the canonical, typed address.
    ///
    /// # Errors
    /// The setting that fails validation, as an [`ApiConfigError`].
    pub fn check(&self) -> Result<ApiUrl, ApiConfigError> {
        let url = ApiUrl::parse(&self.url)?;
        if url.as_str() != self.url {
            return Err(ApiConfigError::CanonicalUrl);
        }
        if !valid_model(&self.model) {
            return Err(ApiConfigError::Model);
        }
        if !(1..=32768).contains(&self.max_tokens) {
            return Err(ApiConfigError::MaxTokens);
        }
        if self.temperature.is_some_and(|value| !(0.0..=2.0).contains(&value)) {
            return Err(ApiConfigError::Temperature);
        }
        if self.daily_cap == Some(0) {
            return Err(ApiConfigError::DailyCap);
        }
        if !valid_id(&self.config_id) {
            return Err(ApiConfigError::ConfigId);
        }
        Ok(url)
    }
}

/// The model identifier rule shared by stored configuration and the form.
pub(crate) fn valid_model(model: &str) -> bool {
    (1..=200).contains(&model.len()) && model.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The whole content of `api.json`. The key is stored separately.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ApiState {
    /// Version of the file schema.
    pub schema_version: u32,
    /// Whether API mode was selected.
    pub enabled: bool,
    /// The connection ID approved in the app.
    pub consented_config_id: Option<String>,
    /// Non-secret connection settings.
    pub connection: ApiConfig,
}

impl ApiState {
    /// Whether API mode is enabled and consent is for this exact connection.
    #[must_use]
    pub fn consented(&self) -> bool {
        self.enabled && self.consented_config_id.as_deref() == Some(self.connection.config_id.as_str())
    }

    /// Validates the state and returns its canonical typed address.
    ///
    /// # Errors
    /// The schema version, connection or consented ID is invalid.
    pub fn check(&self) -> Result<ApiUrl, ApiConfigError> {
        if self.schema_version != STATE_VERSION {
            return Err(ApiConfigError::Version);
        }
        let url = self.connection.check()?;
        if self.consented_config_id.as_deref().is_some_and(|id| !valid_id(id)) {
            return Err(ApiConfigError::ConfigId);
        }
        Ok(url)
    }
}

/// Loads checked API state, or returns `None` for a missing file.
///
/// # Errors
/// The file could not be read, is larger than 64 KiB, or is invalid.
pub fn load(runtime: &Path) -> Result<Option<ApiState>, ApiConfigError> {
    let Some(bytes) = fsx::read_limited(&runtime.join(FILE), MAX_BYTES)? else { return Ok(None) };
    let state: ApiState = serde_json::from_slice(fsx::strip_bom(&bytes)).map_err(|_| ApiConfigError::Json)?;
    state.check()?;
    Ok(Some(state))
}

/// Encodes checked state for the Save journal to write.
///
/// # Errors
/// The state is invalid or could not be encoded.
pub fn encode(state: &ApiState) -> Result<Vec<u8>, ApiConfigError> {
    state.check()?;
    serde_json::to_vec(state).map_err(|_| ApiConfigError::Json)
}

/// Translation mode selected in the app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Use the local GGUF and llama-server.
    #[default]
    Local,
    /// Use the user's translation API.
    Api,
}

/// A provider preset for filling the address and choosing a response format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Provider {
    /// The `OpenAI` API.
    #[default]
    OpenAi,
    /// The `OpenRouter` gateway.
    OpenRouter,
    /// The `DeepSeek` API.
    DeepSeek,
    /// Local Ollama.
    Ollama,
    /// Local LM Studio.
    LmStudio,
    /// An address entered by the user.
    Custom,
}

impl Provider {
    /// The presets in display order.
    pub const ALL: [Self; 6] = [Self::OpenAi, Self::OpenRouter, Self::DeepSeek, Self::Ollama, Self::LmStudio, Self::Custom];

    /// The name displayed in the preset list.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::OpenAi => "OpenAI".to_owned(),
            Self::OpenRouter => "OpenRouter".to_owned(),
            Self::DeepSeek => "DeepSeek".to_owned(),
            Self::Ollama => "Ollama".to_owned(),
            Self::LmStudio => "LM Studio".to_owned(),
            Self::Custom => say(&Text::Custom),
        }
    }

    /// The exact chat completions address filled by the preset.
    #[must_use]
    pub const fn url(self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("https://api.openai.com/v1/chat/completions"),
            Self::OpenRouter => Some("https://openrouter.ai/api/v1/chat/completions"),
            Self::DeepSeek => Some("https://api.deepseek.com/chat/completions"),
            Self::Ollama => Some("http://127.0.0.1:11434/v1/chat/completions"),
            Self::LmStudio => Some("http://127.0.0.1:1234/v1/chat/completions"),
            Self::Custom => None,
        }
    }

    /// The default response format for a new connection.
    #[must_use]
    pub const fn format(self) -> JsonFormat {
        match self {
            Self::DeepSeek | Self::Ollama => JsonFormat::JsonObject,
            _ => JsonFormat::JsonSchema,
        }
    }

    /// The preset matching the exact canonical address, or Custom.
    #[must_use]
    pub fn of(canonical: &str) -> Self {
        Self::ALL.into_iter().find(|provider| provider.url() == Some(canonical)).unwrap_or(Self::Custom)
    }
}

/// What the user did with the key field. The key itself travels separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyIntent {
    /// Retain the saved key.
    #[default]
    Keep,
    /// Replace the saved key with a separately supplied key.
    Replace,
    /// Delete the saved key.
    Forget,
}

/// Editable API fields. Contains no key material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiDraft {
    /// Preset selected by the user.
    pub provider: Provider,
    /// Address as typed or filled from a preset.
    pub url: String,
    /// Provider model identifier.
    pub model: String,
    /// Maximum output tokens for one request.
    pub max_tokens: u32,
    /// Daily token cap, if set.
    pub daily_cap: Option<u64>,
    /// The requested change to the saved key.
    pub key: KeyIntent,
}

impl Default for ApiDraft {
    fn default() -> Self {
        let provider = Provider::default();
        Self {
            provider,
            url: provider.url().unwrap_or_default().to_owned(),
            model: String::new(),
            max_tokens: API_MAX_TOKENS_DEFAULT,
            daily_cap: None,
            key: KeyIntent::Keep,
        }
    }
}

/// Generates a new lowercase, 32-character ID for a changed address or key.
#[must_use]
pub fn new_config_id() -> String {
    Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Field;
    use serde_json::json;

    fn valid() -> ApiConfig {
        ApiConfig {
            url: "https://api.example.com/v1/x".into(),
            model: "provider/model".into(),
            format: JsonFormat::JsonSchema,
            max_tokens: 2048,
            temperature: Some(0.25),
            daily_cap: None,
            config_id: new_config_id(),
        }
    }

    fn state() -> ApiState {
        let connection = valid();
        ApiState { schema_version: STATE_VERSION, enabled: true, consented_config_id: Some(connection.config_id.clone()), connection }
    }

    #[test]
    fn round_trip_has_the_exact_state_and_connection_fields() {
        let runtime = tempfile::tempdir().unwrap();
        let state = state();
        let config = &state.connection;
        assert_ne!(config.config_id, new_config_id());
        assert_eq!(load(runtime.path()).unwrap(), None);
        let bytes = encode(&state).unwrap();
        fsx::write_atomic(&runtime.path().join(FILE), &bytes).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(saved, json!({
            "schemaVersion": 1,
            "enabled": true,
            "consentedConfigId": config.config_id,
            "connection": {
                "url": config.url,
                "model": "provider/model",
                "format": "json-schema",
                "maxTokens": 2048,
                "temperature": 0.25,
                "dailyCap": null,
                "configId": config.config_id
            }
        }));
        assert_eq!(load(runtime.path()).unwrap(), Some(state));
    }

    #[test]
    fn consent_requires_both_enabled_and_matching_id() {
        let mut state = state();
        let matching = state.connection.config_id.clone();
        let other = if matching == "0".repeat(32) { "1".repeat(32) } else { "0".repeat(32) };
        for enabled in [false, true] {
            for (id, matches) in [(None, false), (Some(other.clone()), false), (Some(matching.clone()), true)] {
                state.enabled = enabled;
                state.consented_config_id = id;
                assert_eq!(state.consented(), enabled && matches);
                assert!(state.check().is_ok());
            }
        }
        state.consented_config_id = Some("G".repeat(32));
        assert!(matches!(state.check(), Err(ApiConfigError::ConfigId)));
        state.schema_version = 2;
        assert!(matches!(state.check(), Err(ApiConfigError::Version)));
    }

    #[test]
    fn preset_addresses_are_canonical_and_classified() {
        assert_eq!(Provider::ALL, [Provider::OpenAi, Provider::OpenRouter, Provider::DeepSeek, Provider::Ollama, Provider::LmStudio, Provider::Custom]);
        for (provider, canonical, loopback, format) in [
            (Provider::OpenAi, "https://api.openai.com/v1/chat/completions", false, JsonFormat::JsonSchema),
            (Provider::OpenRouter, "https://openrouter.ai/api/v1/chat/completions", false, JsonFormat::JsonSchema),
            (Provider::DeepSeek, "https://api.deepseek.com/chat/completions", false, JsonFormat::JsonObject),
            (Provider::Ollama, "http://127.0.0.1:11434/v1/chat/completions", true, JsonFormat::JsonObject),
            (Provider::LmStudio, "http://127.0.0.1:1234/v1/chat/completions", true, JsonFormat::JsonSchema),
        ] {
            assert_eq!(provider.url(), Some(canonical));
            assert_eq!(Provider::of(canonical), provider);
            assert_eq!(provider.format(), format);
            let url = ApiUrl::parse(canonical).unwrap();
            assert_eq!(url.as_str(), canonical);
            assert_eq!(matches!(url, ApiUrl::Loopback(_)), loopback);
            assert_eq!(matches!(url, ApiUrl::Https(_)), !loopback);
        }
        assert_eq!(Provider::of("https://api.openai.com/v1/other"), Provider::Custom);
        assert_eq!(Provider::Custom.url(), None);
        assert_eq!(Provider::Custom.format(), JsonFormat::JsonSchema);
    }

    #[test]
    fn draft_issues_cover_each_api_field() {
        let fields = |draft: &ApiDraft| draft.issues().into_iter().map(|issue| issue.field).collect::<Vec<_>>();
        let draft = ApiDraft { url: "http://api.example.com".into(), model: "with space".into(), daily_cap: Some(0), ..ApiDraft::default() };
        assert_eq!(fields(&draft), [Field::ApiUrl, Field::ApiModel, Field::ApiCap]);
        let draft = ApiDraft { url: Provider::Ollama.url().unwrap().into(), model: "test".into(), key: KeyIntent::Replace, ..ApiDraft::default() };
        assert_eq!(fields(&draft), [Field::ApiKey]);
        let base = ApiDraft { model: "provider/model".into(), ..ApiDraft::default() };
        assert_eq!(base.max_tokens, API_MAX_TOKENS_DEFAULT);
        for valid in [256, 32768] {
            let draft = ApiDraft { max_tokens: valid, ..base.clone() };
            assert!(draft.issues().is_empty(), "{valid}");
        }
        for invalid in [255, 32769] {
            let draft = ApiDraft { max_tokens: invalid, ..base.clone() };
            assert_eq!(fields(&draft), [Field::ApiMaxTokens], "{invalid}");
        }
    }

    #[test]
    fn invalid_fields_are_refused() {
        let mut config = valid();
        config.url = "http://api.example.com/v1/x".into();
        assert!(matches!(config.check(), Err(ApiConfigError::Url(UrlError::Http))));
        config.url = "https://API.example.com/v1/x".into();
        assert!(matches!(config.check(), Err(ApiConfigError::CanonicalUrl)));
        config.url = valid().url;
        for model in [String::new(), "x".repeat(201), "with space".into(), "tab\there".into(), "tiếng".into()] {
            config.model = model;
            assert!(matches!(config.check(), Err(ApiConfigError::Model)));
        }
        config.model = valid().model;
        for max_tokens in [0, 32769] {
            config.max_tokens = max_tokens;
            assert!(matches!(config.check(), Err(ApiConfigError::MaxTokens)));
        }
        config.max_tokens = 32768;
        for temperature in [-0.1, 2.1, f64::NAN, f64::INFINITY] {
            config.temperature = Some(temperature);
            assert!(matches!(config.check(), Err(ApiConfigError::Temperature)));
        }
        config.temperature = None;
        config.daily_cap = Some(0);
        assert!(matches!(config.check(), Err(ApiConfigError::DailyCap)));
        config.daily_cap = Some(1);
        assert!(config.check().is_ok());
        for config_id in ["a".repeat(31), "a".repeat(33), "A".repeat(32), "g".repeat(32)] {
            config.config_id = config_id;
            assert!(matches!(config.check(), Err(ApiConfigError::ConfigId)));
        }
    }

    #[test]
    fn malformed_oversize_and_unknown_fields_are_refused() {
        let runtime = tempfile::tempdir().unwrap();
        let file = runtime.path().join(FILE);
        let mut value = serde_json::to_value(state()).unwrap();
        value["key"] = json!("test-placeholder");
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(load(runtime.path()), Err(ApiConfigError::Json)));
        let fields = value.as_object_mut().unwrap();
        fields.remove("key");
        value["connection"]["key"] = json!("test-placeholder");
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(load(runtime.path()), Err(ApiConfigError::Json)));
        value["connection"].as_object_mut().unwrap().remove("key");
        value["connection"]["format"] = json!("auto");
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(load(runtime.path()), Err(ApiConfigError::Json)));
        std::fs::write(&file, b"{").unwrap();
        assert!(matches!(load(runtime.path()), Err(ApiConfigError::Json)));
        std::fs::write(&file, vec![b' '; 64 * 1024 + 1]).unwrap();
        assert!(matches!(load(runtime.path()), Err(ApiConfigError::Io(_))));
    }

    #[test]
    fn encode_and_load_validate_the_stored_address() {
        let runtime = tempfile::tempdir().unwrap();
        let mut invalid = state();
        invalid.connection.url = "https://API.example.com/v1/x".into();
        assert!(matches!(encode(&invalid), Err(ApiConfigError::CanonicalUrl)));
        std::fs::write(runtime.path().join(FILE), serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(matches!(load(runtime.path()), Err(ApiConfigError::CanonicalUrl)));
    }
}
