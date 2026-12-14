//! Wrong-target-language check for translations.
//!
//! A port of franc-min 6.2.0 (trigram ranking) with language-detection
//! thresholds. Ranks are not probabilities: a region is
//! flagged only with substantial text, a clear lead over both the target and the
//! runner-up, and never for Han-only text when the target is Japanese or Chinese.
//!
//! Strings are processed as UTF-16 code units, matching JavaScript behavior
//! (`tests/golden/langid.json`). The only known
//! difference: when franc's 2048-unit cut splits a surrogate pair, the lone half
//! becomes U+FFFD here before trigrams are built.

mod tables;

use crate::text::{Text, arg, say};
use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Serialize;
use unicode_normalization::UnicodeNormalization;

use crate::jstext;
use crate::language::Language;

const MAX_LENGTH: usize = 2048;
const MAX_DIFFERENCE: i32 = 300;
const UNDETERMINED: &str = "und";

type Trigram = [u16; 3];

struct Model {
    language: &'static str,
    ranks: HashMap<Trigram, i32>,
}

/// Trigram models per multi-language script. Built once from static tables; a
/// model token that is not three UTF-16 units could never equal a trigram, so
/// leaving it out matches franc exactly.
static MODELS: LazyLock<Vec<(&'static str, Vec<Model>)>> = LazyLock::new(|| {
    tables::MODELS
        .iter()
        .map(|(script, languages)| {
            let models = languages
                .iter()
                .map(|(language, model)| {
                    let mut ranks = HashMap::new();
                    for (rank, token) in (0_i32..).zip(model.split('|')) {
                        let units: Vec<u16> = token.encode_utf16().collect();
                        if let Ok(trigram) = Trigram::try_from(units.as_slice()) {
                            // franc assigns from the end, so the first occurrence wins.
                            ranks.entry(trigram).or_insert(rank);
                        }
                    }
                    Model { language, ranks }
                })
                .collect();
            (*script, models)
        })
        .collect()
});

fn in_ranges(ranges: &[(u32, u32)], code_point: u32) -> bool {
    let index = ranges.partition_point(|&(_, end)| end < code_point);
    ranges.get(index).is_some_and(|&(start, _)| start <= code_point)
}

/// One language with its score in `0..=1` (1 is the best match).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Rank {
    pub language: &'static str,
    pub score: f64,
}

fn undetermined() -> Vec<Rank> {
    vec![Rank { language: UNDETERMINED, score: 1.0 }]
}

/// franc's `francAll(value, {minLength})`: every language of the dominant script,
/// best first.
#[must_use]
pub fn rank(value: &str, min_length: usize) -> Vec<Rank> {
    let mut units: Vec<u16> = value.encode_utf16().collect();
    if units.is_empty() || units.len() < min_length {
        return undetermined();
    }
    units.truncate(MAX_LENGTH);
    let Ok(length) = i32::try_from(units.len()) else { return undetermined() };

    let (script, count) = top_script(&units);
    let Some((_, models)) = MODELS.iter().find(|(name, _)| *name == script) else {
        // A script used by one language only (Japanese kana, Hangul, Thai...).
        return if count == 0 { undetermined() } else { vec![Rank { language: script, score: 1.0 }] };
    };

    let text = String::from_utf16_lossy(&units);
    let trigrams = trigram_counts(&text);
    let mut distances: Vec<(&'static str, i32)> =
        models.iter().map(|model| (model.language, distance(&trigrams, &model.ranks))).collect();
    // Stable, like Array.prototype.sort: equal distances keep franc's language order.
    distances.sort_by_key(|&(_, distance)| distance);
    normalize(&distances, length)
}

/// The script with the most matching code points; the first one wins ties. franc
/// compares `count / length`, which orders the same because the length is shared.
fn top_script(units: &[u16]) -> (&'static str, usize) {
    let mut best: Option<(&'static str, usize)> = None;
    for (script, ranges) in tables::SCRIPTS {
        let count = char::decode_utf16(units.iter().copied())
            .filter_map(Result::ok)
            .filter(|c| in_ranges(ranges, u32::from(*c)))
            .count();
        if best.is_none_or(|(_, top)| count > top) {
            best = Some((script, count));
        }
    }
    best.unwrap_or((UNDETERMINED, 0))
}

/// trigram-utils `clean` then `asTuples`: counts in first-occurrence order, then a
/// stable sort by ascending count.
fn trigram_counts(text: &str) -> Vec<(Trigram, i32)> {
    let mut cleaned = String::with_capacity(text.len() + 2);
    cleaned.push(' ');
    cleaned.push_str(&clean(text));
    cleaned.push(' ');
    let units: Vec<u16> = cleaned.encode_utf16().collect();

    let mut order: Vec<(Trigram, i32)> = Vec::new();
    let mut index: HashMap<Trigram, usize> = HashMap::new();
    for window in units.windows(3) {
        let Ok(trigram) = Trigram::try_from(window) else { continue };
        if let Some((_, count)) = index.get(&trigram).and_then(|&at| order.get_mut(at)) {
            *count += 1;
        } else {
            index.insert(trigram, order.len());
            order.push((trigram, 1));
        }
    }
    order.sort_by_key(|&(_, count)| count);
    order
}

/// `clean`: ASCII `!`..`@` runs and white space become one space, trim, lowercase.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if ('\u{21}'..='\u{40}').contains(&c) || jstext::is_space(c) {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        }
    }
    out.to_lowercase()
}

/// franc's distance: note it compares the trigram *count* with the model rank.
fn distance(trigrams: &[(Trigram, i32)], ranks: &HashMap<Trigram, i32>) -> i32 {
    trigrams
        .iter()
        .map(|(trigram, count)| ranks.get(trigram).map_or(MAX_DIFFERENCE, |rank| (count - rank - 1).abs()))
        .sum()
}

fn normalize(distances: &[(&'static str, i32)], length: i32) -> Vec<Rank> {
    let Some(&(_, min)) = distances.first() else { return undetermined() };
    let max = f64::from(length * MAX_DIFFERENCE - min);
    distances
        .iter()
        .map(|&(language, distance)| {
            let score = 1.0 - f64::from(distance - min) / max;
            Rank { language, score: if score.is_nan() { 0.0 } else { score } }
        })
        .collect()
}

/// The translation is in another language than requested.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WrongLanguage {
    pub target: Language,
    /// The detected language: a supported code (`en`) or a raw ISO 639-3 code.
    pub detected: String,
    /// Regions to translate again.
    pub ids: Vec<String>,
}

impl WrongLanguage {
    /// English name of the detected language, or its raw code.
    #[must_use]
    pub fn detected_name(&self) -> &str {
        // A closure (not `Language::name` directly) lets the `'static` name shorten
        // to the lifetime of the borrowed fallback.
        Language::from_code(&self.detected).map_or(self.detected.as_str(), |language| language.name())
    }

    /// The error shown when a retry still came back in the wrong language.
    #[must_use]
    pub fn message(&self) -> String {
        say(&Text::ModelAnsweredWrongLanguageAskedFound { name: arg(&self.target.name()), code: arg(&self.target.code()), found: arg(&self.detected_name()) })
    }
}

struct Thresholds {
    minimum: usize,
    gap: f64,
    lead: f64,
}

const PAGE: Thresholds = Thresholds { minimum: 120, gap: 0.2, lead: 0.1 };
const REGION: Thresholds = Thresholds { minimum: 40, gap: 0.2, lead: 0.1 };

fn mismatch(text: &str, target: Language, limits: &Thresholds) -> Option<String> {
    let text: String = text.nfc().collect();
    let letters = text.chars().filter(|c| in_ranges(tables::LETTERS, u32::from(*c))).count();
    if letters < limits.minimum {
        return None;
    }
    let ranks = rank(&text, limits.minimum);
    let best = ranks.first()?;
    if best.language == UNDETERMINED || best.language == target.iso3() {
        return None;
    }
    // Han-only text cannot tell Chinese from Japanese names or captions.
    if matches!(target, Language::Ja | Language::Zh)
        && matches!(best.language, "jpn" | "cmn")
        && !text.chars().any(|c| in_ranges(tables::KANA, u32::from(c)))
    {
        return None;
    }
    let target_score = ranks.iter().find(|r| r.language == target.iso3()).map_or(0.0, |r| r.score);
    if best.score - target_score < limits.gap || ranks.get(1).is_some_and(|runner| best.score - runner.score < limits.lead) {
        return None;
    }
    Some(Language::from_iso3(best.language).map_or_else(|| best.language.to_owned(), |l| l.code().to_owned()))
}

/// Checks translated regions (`(id, text)`) against the requested target. The
/// whole page is judged first; otherwise each long region on its own.
#[must_use]
pub fn wrong_language<'a, I>(regions: I, target: Language) -> Option<WrongLanguage>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let values: Vec<(&str, &str)> = regions.into_iter().filter(|(_, text)| !jstext::trim(text).is_empty()).collect();
    let page: Vec<&str> = values.iter().map(|(_, text)| *text).collect();
    if let Some(detected) = mismatch(&page.join("\n"), target, &PAGE) {
        return Some(WrongLanguage { target, detected, ids: values.iter().map(|(id, _)| (*id).to_owned()).collect() });
    }
    let wrong: Vec<(&str, String)> =
        values.iter().filter_map(|(id, text)| mismatch(text, target, &REGION).map(|detected| (*id, detected))).collect();
    let (_, detected) = wrong.first()?;
    Some(WrongLanguage {
        target,
        detected: detected.clone(),
        ids: wrong.iter().map(|(id, _)| (*id).to_owned()).collect(),
    })
}
