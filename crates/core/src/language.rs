//! Languages a page can be translated from and into.

use serde::{Deserialize, Serialize};

/// A concrete language. Translation targets are always concrete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Ja,
    Vi,
    En,
    Ko,
    Zh,
    Fr,
    De,
    Es,
    Th,
    Id,
}

impl Language {
    pub const ALL: [Self; 10] = [
        Self::Ja,
        Self::Vi,
        Self::En,
        Self::Ko,
        Self::Zh,
        Self::Fr,
        Self::De,
        Self::Es,
        Self::Th,
        Self::Id,
    ];

    /// The short code used in the API (`vi`, `ja`, ...).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::Vi => "vi",
            Self::En => "en",
            Self::Ko => "ko",
            Self::Zh => "zh",
            Self::Fr => "fr",
            Self::De => "de",
            Self::Es => "es",
            Self::Th => "th",
            Self::Id => "id",
        }
    }

    /// English name, as written into translator prompts.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ja => "Japanese",
            Self::Vi => "Vietnamese",
            Self::En => "English",
            Self::Ko => "Korean",
            Self::Zh => "Chinese",
            Self::Fr => "French",
            Self::De => "German",
            Self::Es => "Spanish",
            Self::Th => "Thai",
            Self::Id => "Indonesian",
        }
    }

    /// ISO 639-3 code used by the language identifier.
    #[must_use]
    pub const fn iso3(self) -> &'static str {
        match self {
            Self::Ja => "jpn",
            Self::Vi => "vie",
            Self::En => "eng",
            Self::Ko => "kor",
            Self::Zh => "cmn",
            Self::Fr => "fra",
            Self::De => "deu",
            Self::Es => "spa",
            Self::Th => "tha",
            Self::Id => "ind",
        }
    }

    #[must_use]
    pub fn from_iso3(iso: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.iso3() == iso)
    }

    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.code() == code)
    }
}

/// The language of the page: a concrete language, or detected automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceLanguage {
    Auto,
    #[serde(untagged)]
    Known(Language),
}

impl SourceLanguage {
    /// English name, as written into translator prompts.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "detected source language",
            Self::Known(language) => language.name(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip() {
        for language in Language::ALL {
            assert_eq!(Language::from_code(language.code()), Some(language));
            assert_eq!(Language::from_iso3(language.iso3()), Some(language));
        }
    }

    #[test]
    fn source_language_reads_auto_and_codes() {
        let auto: SourceLanguage = serde_json::from_str("\"auto\"").unwrap();
        let ja: SourceLanguage = serde_json::from_str("\"ja\"").unwrap();
        assert_eq!(auto, SourceLanguage::Auto);
        assert_eq!(ja, SourceLanguage::Known(Language::Ja));
        assert!(serde_json::from_str::<SourceLanguage>("\"xx\"").is_err());
        assert!(serde_json::from_str::<Language>("\"auto\"").is_err());
    }
}
