//! Validation of what the model workers return (module contract v1).
//!
//! Every value from a worker is untrusted: limits, id
//! formats and geometry are checked before anything is used. Restoration
//! pixel counts are validated as well.
//! The types also deserialize: finished pages are read back from the disk cache.

use crate::i18n::Msg;
use crate::text::{Text, arg, say};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::jstext;

/// A worker returned data that breaks the contract.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ContractError(Msg);

impl ContractError {
    pub(crate) fn from_message(message: Msg) -> Self {
        Self(message)
    }
}

const MAX_REGIONS: usize = 300;
const MAX_TEXT: usize = 4000;
const MAX_LINES_PER_REGION: usize = 128;
const MAX_LINES_PER_PAGE: usize = 2000;
const EPSILON: f64 = 0.001;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dialogue,
    Caption,
    Sfx,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Horizontal,
    Vertical,
}

/// A detected line of text: a quadrilateral on the 0..1000 page scale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextLine {
    pub id: String,
    pub polygon: [[f64; 2]; 4],
}

/// A text region found by the detector. Boxes are `[x, y, w, h]` on a 0..1000 scale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detection {
    pub id: String,
    #[serde(rename = "box")]
    pub bbox: [f64; 4],
    pub kind: Kind,
    pub direction: Direction,
    pub background: String,
    pub color: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_ink: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_font_size: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_lines: Option<Vec<TextLine>>,
    /// Columns OCR reads one by one, right to left, for vertical text only.
    #[serde(flatten)]
    pub columns: Option<Columns>,
}

/// Vertical text split into columns; serialized as
/// `layout: "vertical-columns", ocrParts: [...]` as the workers expect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Columns {
    layout: ColumnLayout,
    #[serde(rename = "ocrParts")]
    pub parts: Vec<[f64; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ColumnLayout {
    #[serde(rename = "vertical-columns")]
    VerticalColumns,
}

/// Something that can be matched by region id.
pub trait RegionId {
    fn region_id(&self) -> &str;
}

impl<T: RegionId + ?Sized> RegionId for &T {
    fn region_id(&self) -> &str {
        (**self).region_id()
    }
}

impl RegionId for Detection {
    fn region_id(&self) -> &str {
        &self.id
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn numbers<const N: usize>(value: &Value) -> Option<[f64; N]> {
    let items = value.as_array()?;
    let values: Vec<f64> = items.iter().map(number).collect::<Option<_>>()?;
    <[f64; N]>::try_from(values).ok()
}

fn region_list<'a>(value: Option<&'a Value>, label: &str) -> Result<&'a Vec<Value>, ContractError> {
    value
        .and_then(Value::as_array)
        .filter(|items| items.len() <= MAX_REGIONS)
        .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::ListAtMostRegionsNeeded { label: arg(&label) }))))
}

/// Non-empty text of at most 4000 UTF-16 units, trimmed.
fn text(value: Option<&Value>, label: &str) -> Result<String, ContractError> {
    match value.and_then(Value::as_str) {
        Some(s) if !jstext::trim(s).is_empty() && jstext::utf16_len(s) <= MAX_TEXT => Ok(jstext::trim(s).to_owned()),
        _ => Err(ContractError::from_message(Msg::capture(|| say(&Text::TextMissingOverCharacters { label: arg(&label) })))),
    }
}

/// Validates the detector's regions.
///
/// # Errors
/// Returns the first contract violation.
pub fn detections(data: &Value) -> Result<Vec<Detection>, ContractError> {
    let items = region_list(data.get("regions"), "Detector")?;
    let mut seen: Vec<String> = Vec::new();
    let mut line_owners: Vec<String> = Vec::new();
    let mut out = Vec::with_capacity(items.len());
    for (index, region) in items.iter().enumerate() {
        let raw_id = region.get("id");
        let id = if jstext::truthy(raw_id) {
            match raw_id.and_then(Value::as_str) {
                Some(id) => id.to_owned(),
                None => return Err(ContractError::from_message(Msg::capture(|| say(&Text::DetectorDuplicateInvalidRegionId)))),
            }
        } else {
            format!("r{}", index + 1)
        };
        if !jstext::is_region_id(&id) || seen.contains(&id) {
            return Err(ContractError::from_message(Msg::capture(|| say(&Text::DetectorDuplicateInvalidRegionId))));
        }
        seen.push(id.clone());

        let bbox: [f64; 4] = region
            .get("box")
            .and_then(numbers::<4>)
            .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DetectorInvalidCoordinates { id: arg(&id) }))))?;
        let [x, y, w, h] = bbox;
        if x < 0.0 || y < 0.0 || w <= 0.0 || h <= 0.0 || x + w > 1000.0 || y + h > 1000.0 {
            return Err(ContractError::from_message(Msg::capture(|| say(&Text::DetectorRegionOutsideImage { id: arg(&id) }))));
        }

        let hex = |key: &str| region.get(key).and_then(Value::as_str).filter(|s| jstext::is_hex_color(s)).map(str::to_owned);
        let source_font_size = region.get("sourceFontSize").and_then(number).filter(|v| *v > 0.0 && *v <= 200.0);
        let confidence = region.get("confidence").and_then(number).filter(|v| (0.0..=1.0).contains(v));

        let text_lines = match region.get("textLines") {
            None => None,
            Some(lines) => Some(text_lines(lines, &id, bbox, &mut line_owners)?),
        };
        let columns = match region.get("ocrParts") {
            None => None,
            Some(parts) => Some(Columns { layout: ColumnLayout::VerticalColumns, parts: ocr_parts(parts, region.get("layout"), &id, bbox)? }),
        };

        out.push(Detection {
            kind: match region.get("kind").and_then(Value::as_str) {
                Some("caption") => Kind::Caption,
                Some("sfx") => Kind::Sfx,
                Some("text") => Kind::Text,
                _ => Kind::Dialogue,
            },
            direction: if region.get("direction").and_then(Value::as_str) == Some("vertical") {
                Direction::Vertical
            } else {
                Direction::Horizontal
            },
            background: hex("background").unwrap_or_else(|| "#ffffff".to_owned()),
            color: hex("color").unwrap_or_else(|| "#171717".to_owned()),
            ocr_ink: hex("ocrInk"),
            source_font_size,
            confidence,
            text_lines,
            columns,
            id,
            bbox,
        });
    }
    Ok(out)
}

fn text_lines(value: &Value, id: &str, [x, y, w, h]: [f64; 4], owners: &mut Vec<String>) -> Result<Vec<TextLine>, ContractError> {
    let lines = value
        .as_array()
        .filter(|lines| !lines.is_empty() && lines.len() <= MAX_LINES_PER_REGION)
        .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DetectorInvalidTextLine { id: arg(&id) }))))?;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let line_id = line
            .get("id")
            .and_then(Value::as_str)
            .filter(|line_id| jstext::is_region_id(line_id) && !owners.iter().any(|owner| owner == line_id) && owners.len() < MAX_LINES_PER_PAGE)
            .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DetectorTextLineHasSeveralParent))))?;
        let inside = |&[px, py]: &[f64; 2]| px >= x - EPSILON && px <= x + w + EPSILON && py >= y - EPSILON && py <= y + h + EPSILON;
        let polygon: [[f64; 2]; 4] = line
            .get("polygon")
            .and_then(Value::as_array)
            .and_then(|points| points.iter().map(numbers::<2>).collect::<Option<Vec<_>>>())
            .and_then(|points| <[[f64; 2]; 4]>::try_from(points).ok())
            .filter(|points| points.iter().all(inside))
            .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DetectorLineOutsideParentRegion { line_id: arg(&line_id) }))))?;
        // Shoelace formula over the closed polygon.
        let twice_area = polygon
            .iter()
            .zip(polygon.iter().cycle().skip(1))
            .map(|([ax, ay], [bx, by])| ax * by - bx * ay)
            .sum::<f64>()
            .abs();
        if twice_area <= 0.0 {
            return Err(ContractError::from_message(Msg::capture(|| say(&Text::DetectorLineEmpty { line_id: arg(&line_id) }))));
        }
        owners.push(line_id.to_owned());
        out.push(TextLine { id: line_id.to_owned(), polygon });
    }
    Ok(out)
}

fn ocr_parts(value: &Value, layout: Option<&Value>, id: &str, [x, y, w, h]: [f64; 4]) -> Result<Vec<[f64; 4]>, ContractError> {
    let parts = value
        .as_array()
        .filter(|parts| layout.and_then(Value::as_str) == Some("vertical-columns") && (2..=16).contains(&parts.len()))
        .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DetectorInvalidOcrColumn { id: arg(&id) }))))?;
    let overlap = || ContractError::from_message(Msg::capture(|| say(&Text::DetectorOcrColumnDoesNotCover { id: arg(&id) })));
    let mut right = x + w;
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let [px, py, pw, ph] = numbers::<4>(part).ok_or_else(overlap)?;
        if px < x || pw <= 0.0 || (px + pw - right).abs() > EPSILON || (py - y).abs() > EPSILON || (ph - h).abs() > EPSILON {
            return Err(overlap());
        }
        right = px;
        out.push([px, py, pw, ph]);
    }
    if (right - x).abs() > EPSILON {
        return Err(ContractError::from_message(Msg::capture(|| say(&Text::DetectorOcrColumnDoesNotCover2 { id: arg(&id) }))));
    }
    Ok(out)
}

/// For each expected region, in order, the trimmed `field` text from `items`.
fn match_by_id<R: RegionId>(items: Option<&Value>, expected: &[R], label: &str, field: &str) -> Result<Vec<String>, ContractError> {
    let items = region_list(items, label)?;
    if items.len() != expected.len() {
        return Err(ContractError::from_message(Msg::capture(|| say(&Text::RegionCountDiffersFromInput { label: arg(&label), needed: arg(&expected.len()), got: arg(&items.len()) }))));
    }
    let mut mapped: Vec<(&str, String)> = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| item.is_object() && !mapped.iter().any(|(seen, _)| seen == id) && expected.iter().any(|r| r.region_id() == *id))
            .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DuplicateUnmatchedRegionIds { label: arg(&label) }))))?;
        mapped.push((id, text(item.get(field), &format!("{label} {id}"))?));
    }
    expected
        .iter()
        .map(|region| {
            mapped
                .iter()
                .find(|(id, _)| *id == region.region_id())
                .map(|(_, value)| value.clone())
                .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::DuplicateUnmatchedRegionIds { label: arg(&label) }))))
        })
        .collect()
}

/// What OCR read for one region, with up to two alternative readings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub original: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_alternatives: Option<Vec<String>>,
}

/// The regions OCR says it could not read (`skippedRegions`): distinct ids of
/// expected regions. Missing means none.
fn skipped_regions<'a, R: RegionId>(value: Option<&'a Value>, regions: &[R]) -> Result<Vec<&'a str>, ContractError> {
    let Some(value) = value else { return Ok(Vec::new()) };
    let invalid = || ContractError::from_message(Msg::capture(|| say(&Text::OcrInvalidListSkippedRegions)));
    // At most every region: checked before anything is reserved for the list.
    let items = value.as_array().filter(|items| items.len() <= regions.len()).ok_or_else(invalid)?;
    let mut skipped: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let id = item.as_str().filter(|id| !skipped.contains(id) && regions.iter().any(|region| region.region_id() == *id)).ok_or_else(invalid)?;
        skipped.push(id);
    }
    Ok(skipped)
}

/// Validates OCR output against the detected regions, in their order: one
/// reading per region, or `None` for a region OCR declared it could not read.
/// Every region is either read or declared skipped, never both, and at least
/// one is read.
///
/// # Errors
/// Returns the first contract violation.
pub fn recognized<R: RegionId>(data: &Value, regions: &[R]) -> Result<Vec<Option<Reading>>, ContractError> {
    let skipped = skipped_regions(data.get("skippedRegions"), regions)?;
    let read: Vec<&R> = regions.iter().filter(|region| !skipped.contains(&region.region_id())).collect();
    if read.is_empty() && !skipped.is_empty() {
        return Err(ContractError::from_message(Msg::capture(|| say(&Text::OcrCouldNotReadAnyRegion))));
    }
    // A skipped region listed with a reading too makes the count wrong here.
    let originals = match_by_id(data.get("regions"), &read, "OCR", "original")?;
    let sources = data.get("regions").and_then(Value::as_array);
    let readings = read
        .iter()
        .zip(originals)
        .map(|(region, original)| {
            let source = sources.and_then(|items| items.iter().find(|s| s.get("id").and_then(Value::as_str) == Some(region.region_id())));
            let ocr_alternatives = match source.and_then(|s| s.get("ocrAlternatives")) {
                None => None,
                Some(alternatives) => Some(
                    alternatives
                        .as_array()
                        .filter(|list| list.len() <= 2)
                        .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::OcrInvalidListAlternativeReadings))))?
                        .iter()
                        .map(|v| text(Some(v), "OCR alternative"))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
            };
            Ok(Reading { original, ocr_alternatives })
        })
        .collect::<Result<Vec<_>, ContractError>>()?;
    // `read` is `regions` without the skipped ones, in order: each region that
    // is not skipped takes the next reading.
    let mut readings = readings.into_iter();
    Ok(regions.iter().map(|region| if skipped.contains(&region.region_id()) { None } else { readings.next() }).collect())
}

/// Validates translations against the regions, in their order.
///
/// # Errors
/// Returns the first contract violation.
pub fn translated<R: RegionId>(data: &Value, regions: &[R]) -> Result<Vec<String>, ContractError> {
    match_by_id(data.get("translations"), regions, &say(&Text::Translation), "translated")
}

/// One restored patch: a PNG covering `bbox` on the 0..1000 page scale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Patch {
    #[serde(rename = "box")]
    pub bbox: [f64; 4],
    pub image: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Restoration {
    pub method: String,
    pub patches: Vec<Patch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub masked_pixels: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_pixels: Option<u64>,
}

const MAX_PATCH_IMAGE: usize = 4_000_000;
const MAX_PATCH_TOTAL: usize = 16_000_000;

fn is_png_data_url(text: &str) -> bool {
    let Some(payload) = text.strip_prefix("data:image/png;base64,") else { return false };
    let body = payload.trim_end_matches('=');
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// Validates the background restorer's patches.
///
/// # Errors
/// Returns the first contract violation. Pixel counts,
/// when present, must be whole numbers with `maskedPixels <= imagePixels`.
pub fn restoration(data: &Value) -> Result<Restoration, ContractError> {
    let invalid = || ContractError::from_message(Msg::capture(|| say(&Text::BackgroundRestorationInvalidData)));
    let method = data.get("method").and_then(Value::as_str).filter(|m| jstext::utf16_len(m) <= 64).ok_or_else(invalid)?;
    let patches = data.get("patches").and_then(Value::as_array).filter(|p| p.len() <= MAX_REGIONS).ok_or_else(invalid)?;
    let mut total = 0_usize;
    let mut out = Vec::with_capacity(patches.len());
    for patch in patches {
        let bbox = patch
            .get("box")
            .and_then(numbers::<4>)
            .filter(|[x, y, w, h]| *x >= 0.0 && *y >= 0.0 && *w > 0.0 && *h > 0.0 && x + w <= 1000.0 + EPSILON && y + h <= 1000.0 + EPSILON)
            .ok_or_else(|| ContractError::from_message(Msg::capture(|| say(&Text::BackgroundRestorationPatchOutsideImage))))?;
        let too_big = || ContractError::from_message(Msg::capture(|| say(&Text::BackgroundRestorationInvalidOversizedPng)));
        let image = patch.get("image").and_then(Value::as_str).filter(|s| is_png_data_url(s) && s.len() <= MAX_PATCH_IMAGE).ok_or_else(too_big)?;
        total += image.len();
        if total > MAX_PATCH_TOTAL {
            return Err(too_big());
        }
        out.push(Patch { bbox, image: image.to_owned() });
    }
    let count = |key: &str| -> Result<Option<u64>, ContractError> {
        match data.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value.as_u64().map(Some).ok_or_else(invalid),
        }
    };
    let masked_pixels = count("maskedPixels")?;
    let image_pixels = count("imagePixels")?;
    if let (Some(masked), Some(image)) = (masked_pixels, image_pixels)
        && masked > image
    {
        return Err(invalid());
    }
    Ok(Restoration { method: method.to_owned(), patches: out, masked_pixels, image_pixels })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Id(&'static str);

    impl RegionId for Id {
        fn region_id(&self) -> &str {
            self.0
        }
    }

    #[test]
    fn recognized_accepts_valid_partial_skip() {
        let expected = [Id("r1"), Id("r2")];
        let data = json!({
            "regions": [{"id": "r2", "original": "こんにちは"}],
            "skippedRegions": ["r1"]
        });
        let result = recognized(&data, &expected);
        assert_eq!(result, Ok(vec![None, Some(Reading { original: "こんにちは".into(), ocr_alternatives: None })]));
    }

    #[test]
    fn recognized_rejects_untrusted_skipped_regions_variants() {
        let expected = [Id("r1"), Id("r2")];
        let invalid_cases = [
            (
                "undeclared omission without skippedRegions",
                json!({"regions": [{"id": "r2", "original": "こんにちは"}]}),
            ),
            (
                "all regions skipped",
                json!({"regions": [], "skippedRegions": ["r1", "r2"]}),
            ),
            (
                "overlap between regions and skippedRegions",
                json!({"regions": [{"id": "r1", "original": "a"}, {"id": "r2", "original": "b"}], "skippedRegions": ["r1"]}),
            ),
            (
                "duplicate id in skippedRegions",
                json!({"regions": [{"id": "r2", "original": "b"}], "skippedRegions": ["r1", "r1"]}),
            ),
            (
                "unknown id in skippedRegions",
                json!({"regions": [{"id": "r2", "original": "b"}], "skippedRegions": ["r99"]}),
            ),
            (
                // Every region read, so only the unknown id is wrong.
                "unknown id in skippedRegions beside a full reading",
                json!({"regions": [{"id": "r1", "original": "a"}, {"id": "r2", "original": "b"}], "skippedRegions": ["r99"]}),
            ),
            (
                "more skipped ids than regions",
                json!({"regions": [{"id": "r1", "original": "a"}], "skippedRegions": ["r2", "r2", "r2"]}),
            ),
            (
                "null skippedRegions",
                json!({"regions": [{"id": "r1", "original": "a"}, {"id": "r2", "original": "b"}], "skippedRegions": null}),
            ),
            (
                "non-array skippedRegions",
                json!({"regions": [{"id": "r2", "original": "b"}], "skippedRegions": "r1"}),
            ),
            (
                "non-string element in skippedRegions",
                json!({"regions": [{"id": "r2", "original": "b"}], "skippedRegions": ["r1", 123]}),
            ),
            (
                "empty skippedRegions with missing region",
                json!({"regions": [{"id": "r2", "original": "b"}], "skippedRegions": []}),
            ),
        ];

        for (label, data) in invalid_cases {
            let result = recognized(&data, &expected);
            assert!(result.is_err(), "{label} must be rejected, got: {result:?}");
        }
    }
}
