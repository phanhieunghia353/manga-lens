//! Regression tests against captured fixtures (`tests/golden/*.json`).
//! Intended differences are asserted explicitly.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test harness: a fixture that does not have the expected shape must abort the test at once"
)]

use manga_lens_core::contracts::{self, RegionId};
use manga_lens_core::langid;
use manga_lens_core::language::{Language, SourceLanguage};
use manga_lens_core::translator::{self, ChatBackend, Page, Settings, SourceText, TranslateError};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

fn golden(name: &str) -> Value {
    let text = match name {
        "contracts" => include_str!("../../../tests/golden/contracts.json"),
        "langid" => include_str!("../../../tests/golden/langid.json"),
        "translator" => include_str!("../../../tests/golden/translator.json"),
        _ => panic!("unknown fixture {name}"),
    };
    serde_json::from_str(text).expect("fixture is JSON")
}

/// JSON equality where numbers compare as f64 (Node writes 10, serde writes 10.0)
/// and object key order does not matter.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w))),
        _ => a == b,
    }
}

fn assert_same(actual: &Value, expected: &Value, context: &str) {
    assert!(same(actual, expected), "{context}\nactual:   {actual}\nexpected: {expected}");
}

// ---------------------------------------------------------------- contracts

/// The expected regions of the OCR/translation fixtures: `{id, box}` only.
#[derive(Clone)]
struct Plain(Value);

impl RegionId for Plain {
    fn region_id(&self) -> &str {
        self.0.get("id").and_then(Value::as_str).unwrap_or_default()
    }
}

/// Each expected region in the fixture is extended with new fields.
fn extended(base: &[Value], extra: Vec<Value>) -> Value {
    Value::Array(
        base.iter()
            .zip(extra)
            .map(|(region, extra)| {
                let mut merged = region.clone();
                if let (Value::Object(map), Value::Object(fields)) = (&mut merged, extra) {
                    map.extend(fields);
                }
                merged
            })
            .collect(),
    )
}

#[test]
fn detections_match_node() {
    let fixture = golden("contracts");
    for case in fixture["detections"].as_array().unwrap() {
        let input = match case["input"].get("regionsCount") {
            Some(count) => json!({"regions": vec![json!({"box": [1, 1, 1, 1]}); usize::try_from(count.as_u64().unwrap()).unwrap()]}),
            None => case["input"].clone(),
        };
        let result = contracts::detections(&input);
        if case["ok"] == true {
            let actual = serde_json::to_value(result.expect("accepted")).unwrap();
            assert_same(&actual, &case["output"], &format!("detections {input}"));
        } else {
            assert_eq!(result.unwrap_err().to_string(), case["error"].as_str().unwrap(), "detections {input}");
        }
    }
}

#[test]
fn recognized_matches_node() {
    let fixture = golden("contracts");
    for case in fixture["recognized"].as_array().unwrap() {
        let base: Vec<Value> = case["expected"].as_array().unwrap().clone();
        let regions: Vec<Plain> = base.iter().cloned().map(Plain).collect();
        let result = contracts::recognized(&case["input"], &regions);
        if case["ok"] == true {
            // Every accepted case in the fixture reads all regions without skipping.
            let readings = result.expect("accepted").into_iter().map(|r| serde_json::to_value(r.expect("read")).unwrap()).collect();
            assert_same(&extended(&base, readings), &case["output"], "recognized");
        } else {
            assert_eq!(result.unwrap_err().to_string(), case["error"].as_str().unwrap());
        }
    }
}

#[test]
fn translated_matches_node() {
    let fixture = golden("contracts");
    for case in fixture["translated"].as_array().unwrap() {
        let base: Vec<Value> = case["expected"].as_array().unwrap().clone();
        let regions: Vec<Plain> = base.iter().cloned().map(Plain).collect();
        let result = contracts::translated(&case["input"], &regions);
        if case["ok"] == true {
            let texts = result.expect("accepted").into_iter().map(|text| json!({"translated": text})).collect();
            assert_same(&extended(&base, texts), &case["output"], "translated");
        } else {
            assert_eq!(result.unwrap_err().to_string(), case["error"].as_str().unwrap());
        }
    }
}

#[test]
fn restoration_matches_node() {
    let fixture = golden("contracts");
    for case in fixture["restoration"].as_array().unwrap() {
        let result = contracts::restoration(&case["input"]);
        if case["ok"] == true {
            assert_same(&serde_json::to_value(result.expect("accepted")).unwrap(), &case["output"], "restoration");
        } else {
            assert_eq!(result.unwrap_err().to_string(), case["error"].as_str().unwrap());
        }
    }
}

#[test]
fn restoration_pixel_counts_are_validated() {
    let png = "data:image/png;base64,iVBORw0KGgo=";
    let bad = [json!({"method": "lama", "patches": [], "maskedPixels": -1}), json!({"method": "lama", "patches": [], "maskedPixels": 101, "imagePixels": 100}), json!({"method": "lama", "patches": [{"box": [1, 1, 1, 1], "image": png}], "imagePixels": 1.5})];
    for data in bad {
        assert_eq!(contracts::restoration(&data).unwrap_err().to_string(), "Phục hồi nền: dữ liệu không hợp lệ.", "{data}");
    }
}

// ---------------------------------------------------------------- language id

fn ranks_json(text: &str, minimum: usize) -> Value {
    let normalized: String = text.nfc().collect();
    Value::Array(langid::rank(&normalized, minimum).into_iter().take(8).map(|r| json!([r.language, r.score])).collect())
}

fn close(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() < 1e-12,
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| close(p, q)),
        _ => a == b,
    }
}

#[test]
fn trigram_ranks_match_franc() {
    let fixture = golden("langid");
    for case in fixture["ranks"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        for (minimum, key) in [(40, "ranks40"), (120, "ranks120")] {
            let actual = ranks_json(text, minimum);
            assert!(close(&actual, &case[key]), "{} {key}\nactual:   {actual}\nexpected: {}", case["label"], case[key]);
        }
    }
}

fn verdict(regions: &Value, target: &str) -> Value {
    let target = Language::from_code(target).unwrap();
    let pairs: Vec<(&str, &str)> =
        regions.as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap(), r["translated"].as_str().unwrap())).collect();
    serde_json::to_value(langid::wrong_language(pairs, target)).unwrap()
}

#[test]
fn wrong_language_verdicts_match_node() {
    let fixture = golden("langid");
    for case in fixture["verdicts"].as_array().unwrap().iter().chain(fixture["multiRegion"].as_array().unwrap()) {
        let target = case["target"].as_str().unwrap();
        let actual = verdict(&case["regions"], target);
        assert_same(&actual, &case["result"], &format!("{} → {target}", case.get("label").unwrap_or(&Value::Null)));
    }
}

// ---------------------------------------------------------------- translator

struct Replay {
    replies: std::vec::IntoIter<Value>,
    seen: Vec<Value>,
}

impl ChatBackend for Replay {
    fn complete(&mut self, body: Value) -> impl Future<Output = Result<Value, TranslateError>> + Send {
        self.seen.push(body);
        std::future::ready(self.replies.next().ok_or_else(|| TranslateError::Backend(manga_lens_core::i18n::Msg::capture(|| "no more replies".to_owned()))))
    }
}

fn page(input: &Value) -> Page {
    let source: SourceLanguage = serde_json::from_value(input["sourceLanguage"].clone()).unwrap();
    let target = Language::from_code(input["targetLanguage"].as_str().unwrap()).unwrap();
    let regions = input["regions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| SourceText {
            id: r["id"].as_str().unwrap().to_owned(),
            original: r["original"].as_str().unwrap().to_owned(),
            ocr_alternatives: r.get("ocrAlternatives").map(|list| list.as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect()),
        })
        .collect();
    Page { source, target, regions }
}

#[tokio::test(flavor = "current_thread")]
async fn translator_requests_and_results_match_node() {
    let fixture = golden("translator");
    let settings = Settings { model: "local".into(), max_tokens: 2048, temperature: Some(0.2), format: translator::Format::Llama };
    let mut checked = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        if case["config"]["localStructuredOutput"] != true {
            // Skip non-schema cases; only local structured output is supported.
            continue;
        }
        let replies: Vec<Value> = case["responses"].as_array().unwrap().iter().map(|r| r["json"].clone()).collect();
        let mut backend = Replay { replies: replies.into_iter(), seen: Vec::new() };
        let result = translator::translate(&page(&case["input"]), &settings, &mut backend).await;

        let expected: Vec<&Value> = case["requests"].as_array().unwrap().iter().map(|r| &r["body"]).collect();
        assert_eq!(backend.seen.len(), expected.len(), "{name}: request count");
        for (actual, expected) in backend.seen.iter().zip(expected) {
            // The user message is JSON text fed to the model: compare it byte for byte.
            assert_eq!(actual["messages"][1]["content"], expected["messages"][1]["content"], "{name}: user payload");
            assert_eq!(actual["messages"][0]["content"], expected["messages"][0]["content"], "{name}: system prompt");
            assert_same(actual, expected, &format!("{name}: request body"));
            let actual_ids: Vec<&String> = actual["response_format"]["schema"]["properties"]["translations"]["properties"].as_object().unwrap().keys().collect();
            let expected_ids: Vec<&String> = expected["response_format"]["schema"]["properties"]["translations"]["properties"].as_object().unwrap().keys().collect();
            assert_eq!(actual_ids, expected_ids, "{name}: schema keeps reading order");
        }
        if name == "managed-length-error" {
            // Intended change: the old message pointed at MAX_OUTPUT_TOKENS in .env.
            assert!(matches!(result, Err(TranslateError::Truncated { local: true })), "{name}");
        } else {
            let texts = result.unwrap_or_else(|error| panic!("{name}: {error}"));
            let ids = case["input"]["regions"].as_array().unwrap().iter().map(|r| r["id"].clone());
            let actual = Value::Array(ids.zip(texts).map(|(id, text)| json!({"id": id, "translated": text})).collect());
            assert_same(&actual, &case["result"]["translations"], name);
        }
        checked += 1;
    }
    assert_eq!(checked, 6, "every managed case was checked");
}
