//! API v5 request body (`POST /v5/jobs`, opened from its seal by `server.rs`), checked before anything is queued.
//!
//! Validation rules:
//! - Width and height come from the image header, not from the client, so the
//!   40-megapixel limit cannot be bypassed while the workers decode the real image.
//! - The bytes must be the declared format (magic bytes), not just carry its name.
//! - Unknown fields are refused instead of being dropped silently, so a client
//!   built for another API version fails loudly. `context`, `sourceType`,
//!   `pipelineMode` and `operation` are not accepted.
//! - The image is hashed from its decoded bytes for the cache key.
//! - The required translator echoes the view shown at the click. The queue
//!   checks it against its captured configuration before accepting the image.

use crate::text::{Text, arg, say};
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::jobs::{JobInput, TranslatorView};
use crate::language::{Language, SourceLanguage};

/// Body limit: a 20 MiB image grows by a third in base64, plus the JSON around it.
pub const MAX_BODY: usize = 29_000_000;
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_PIXELS: u64 = 40_000_000;
pub const MAX_SIDE: usize = 16_384;

/// Standard alphabet; padding optional, no whitespace.
const BASE64: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Webp,
}

impl Format {
    fn from_mime(subtype: &str) -> Option<Self> {
        match subtype {
            "png" => Some(Self::Png),
            "jpeg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    fn of(bytes: &[u8]) -> Option<Self> {
        match imagesize::image_type(bytes).ok()? {
            imagesize::ImageType::Png => Some(Self::Png),
            imagesize::ImageType::Jpeg => Some(Self::Jpeg),
            imagesize::ImageType::Webp => Some(Self::Webp),
            _ => None,
        }
    }
}

/// A checked page, ready to queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRequest {
    /// The data URL as received; the workers take it as is.
    pub image: String,
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub image_sha256: String,
    pub source: SourceLanguage,
    pub target: Language,
    pub bypass_cache: bool,
    pub translator: TranslatorView,
}

impl JobInput for PageRequest {
    fn translator(&self) -> &TranslatorView {
        &self.translator
    }
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum InputError {
    #[error("{}", say(&Text::InvalidJson))]
    Json,
    #[error("{}", say(&Text::RequestDoesNotMatchAppS { e0: arg(&.0) }))]
    Shape(String),
    #[error("{}", say(&Text::InvalidLanguage))]
    Language,
    #[error("{}", say(&Text::ImageMustPngJpegWebpBase))]
    Encoding,
    #[error("{}", say(&Text::ImageOverMbLimit))]
    TooLarge,
    #[error("{}", say(&Text::ImageContentDoesNotMatchDeclared))]
    Mismatch,
    #[error("{}", say(&Text::CouldNotReadImageSize))]
    Unreadable,
    #[error("{}", say(&Text::ImagesCanAtMostPixelsEach))]
    Side,
    #[error("{}", say(&Text::ImageOverMegapixelLimit))]
    Pixels,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Body {
    image: String,
    source_language: String,
    target_language: String,
    translator: TranslatorEcho,
    #[serde(default)]
    bypass_cache: bool,
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
enum TranslatorEcho {
    Local {},
    Api { host: String },
}

impl From<TranslatorEcho> for TranslatorView {
    fn from(echo: TranslatorEcho) -> Self {
        match echo {
            TranslatorEcho::Local {} => Self::Local,
            TranslatorEcho::Api { host } => Self::Api { host },
        }
    }
}

/// Parses and checks a `POST /v5/jobs` body.
///
/// # Errors
/// The first [`InputError`] found, checked in validation order.
pub fn parse(body: &[u8]) -> Result<PageRequest, InputError> {
    let body: Body = serde_json::from_slice(body).map_err(|error| if error.is_data() { InputError::Shape(error.to_string()) } else { InputError::Json })?;
    let source = match body.source_language.as_str() {
        "auto" => SourceLanguage::Auto,
        code => SourceLanguage::Known(Language::from_code(code).ok_or(InputError::Language)?),
    };
    let target = Language::from_code(&body.target_language).ok_or(InputError::Language)?;

    let rest = body.image.strip_prefix("data:image/").ok_or(InputError::Encoding)?;
    let (subtype, payload) = rest.split_once(";base64,").ok_or(InputError::Encoding)?;
    let format = Format::from_mime(subtype).ok_or(InputError::Encoding)?;
    if payload.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(InputError::TooLarge);
    }
    let bytes = BASE64.decode(payload).map_err(|_| InputError::Encoding)?;
    if bytes.is_empty() {
        return Err(InputError::Encoding);
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(InputError::TooLarge);
    }
    if Format::of(&bytes) != Some(format) {
        return Err(InputError::Mismatch);
    }
    let size = imagesize::blob_size(&bytes).map_err(|_| InputError::Unreadable)?;
    if size.width == 0 || size.height == 0 {
        return Err(InputError::Unreadable);
    }
    if size.width > MAX_SIDE || size.height > MAX_SIDE {
        return Err(InputError::Side);
    }
    let (width, height) = (u32::try_from(size.width).map_err(|_| InputError::Side)?, u32::try_from(size.height).map_err(|_| InputError::Side)?);
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(InputError::Pixels);
    }
    let image_sha256 = hex::encode(Sha256::digest(&bytes));
    Ok(PageRequest { image: body.image, format, width, height, image_sha256, source, target, bypass_cache: body.bypass_cache, translator: body.translator.into() })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// Headers only: enough for every size reader, not a decodable image.
    pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1, 0xFF, 0xD9]);
        bytes
    }

    fn webp(width: u32, height: u32) -> Vec<u8> {
        let bits = (width - 1) | ((height - 1) << 14);
        let mut chunk = vec![0x2F];
        chunk.extend_from_slice(&bits.to_le_bytes());
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&u32::try_from(12 + chunk.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(b"WEBPVP8L");
        bytes.extend_from_slice(&u32::try_from(chunk.len()).unwrap().to_le_bytes());
        bytes.extend(chunk);
        bytes
    }

    pub(crate) fn data_url(mime: &str, bytes: &[u8]) -> String {
        format!("data:image/{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub(crate) fn body(image: &str) -> Value {
        json!({"image": image, "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}})
    }

    fn check(value: &Value) -> Result<PageRequest, InputError> {
        parse(value.to_string().as_bytes())
    }

    #[test]
    fn size_comes_from_the_image_itself() {
        for (mime, bytes, format) in [("png", png(800, 1200), Format::Png), ("jpeg", jpeg(800, 1200), Format::Jpeg), ("webp", webp(800, 1200), Format::Webp)] {
            let page = check(&body(&data_url(mime, &bytes))).unwrap();
            assert_eq!((page.format, page.width, page.height), (format, 800, 1200), "{mime}");
            assert_eq!(page.image_sha256, hex::encode(Sha256::digest(&bytes)));
        }
    }

    #[test]
    fn declared_sizes_and_retired_fields_are_refused() {
        let image = data_url("png", &png(10, 10));
        for field in ["width", "context", "sourceType", "pipelineMode", "operation"] {
            let mut value = body(&image);
            value[field] = json!(1);
            assert!(matches!(check(&value), Err(InputError::Shape(_))), "{field}");
        }
        assert!(matches!(check(&json!({"image": image})), Err(InputError::Shape(_))));
        assert_eq!(parse(b"{not json"), Err(InputError::Json));
    }

    #[test]
    fn translator_echo_refuses_fields_other_than_mode_and_api_host() {
        let mut input = body(&data_url("png", &png(10, 10)));
        for view in [json!({"mode": "local", "host": "provider.example"}), json!({"mode": "api", "host": "provider.example", "key": "extra"})] {
            input["translator"] = view;
            assert!(matches!(check(&input), Err(InputError::Shape(_))));
        }
    }

    #[test]
    fn pixel_limits_use_the_real_size() {
        assert_eq!(check(&body(&data_url("png", &png(16_385, 10)))), Err(InputError::Side));
        assert_eq!(check(&body(&data_url("png", &png(10_000, 5_000)))), Err(InputError::Pixels));
        assert_eq!(check(&body(&data_url("png", &png(0, 10)))), Err(InputError::Unreadable));
        // A small declared type with a bomb behind it: the header decides.
        assert_eq!(check(&body(&data_url("png", &png(16_384, 16_384)))), Err(InputError::Pixels));
    }

    #[test]
    fn bytes_must_match_the_declared_format() {
        assert_eq!(check(&body(&data_url("jpeg", &png(10, 10)))), Err(InputError::Mismatch));
        assert_eq!(check(&body(&data_url("png", b"<script>alert(1)</script>"))), Err(InputError::Mismatch));
        assert_eq!(check(&body("data:image/png;base64,")), Err(InputError::Encoding));
        let unpadded = data_url("png", &png(10, 10)).trim_end_matches('=').to_owned();
        assert!(check(&body(&unpadded)).is_ok(), "padding is optional");
    }

    #[test]
    fn oversized_payloads_are_refused_before_decoding() {
        let huge = format!("data:image/png;base64,{}", "A".repeat(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 4));
        assert_eq!(check(&body(&huge)), Err(InputError::TooLarge));
    }

    /// Language and encoding error messages match `tests/golden/contracts.json`.
    #[test]
    fn language_and_encoding_errors_match_fixture() {
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/golden/contracts.json")).unwrap();
        let mut checked = 0;
        for case in fixture["validateInput"].as_array().unwrap() {
            let expected = case["error"].as_str().unwrap_or_default();
            if !(expected.starts_with("Ngôn ngữ") || expected.starts_with("Ảnh phải là")) {
                continue;
            }
            let mut input = case["input"].clone();
            let object = input.as_object_mut().unwrap();
            object.remove("width");
            object.remove("height");
            object.insert("translator".to_owned(), json!({"mode": "local"}));
            assert_eq!(check(&input).unwrap_err().to_string(), expected, "{input}");
            checked += 1;
        }
        assert_eq!(checked, 4);
    }
}
