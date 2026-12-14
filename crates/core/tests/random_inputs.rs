//! Randomized hostile inputs for the parsers that read untrusted data: the API
//! body and image header, GGUF headers, and worker replies. Each must return an
//! error, never panic (a release build aborts on panic). A small seeded
//! generator keeps every run reproducible and needs no fuzzing toolchain; it is
//! not a replacement for `cargo-fuzz`.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use base64::Engine as _;
use manga_lens_core::{api, contracts, gguf};
use serde_json::{Value, json};

/// xorshift64*: deterministic, good enough to spread mutations.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n.max(1)).unwrap()).unwrap()
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

/// Flips, overwrites, inserts, removes or truncates bytes.
fn mutate(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut bytes = seed.to_vec();
    for _ in 0..=rng.below(8) {
        let at = rng.below(bytes.len());
        let (bit, byte, word) = (1_u8 << rng.below(8), rng.byte(), rng.next().to_le_bytes());
        match rng.below(6) {
            0 => {
                if let Some(slot) = bytes.get_mut(at) {
                    *slot ^= bit;
                }
            }
            1 => {
                if let Some(slot) = bytes.get_mut(at) {
                    *slot = byte;
                }
            }
            2 => bytes.insert(at.min(bytes.len()), byte),
            3 if at < bytes.len() => {
                bytes.remove(at);
            }
            4 => bytes.truncate(at),
            // Large values where lengths and counts live.
            _ => {
                if let Some(window) = bytes.get_mut(at..at.saturating_add(8)) {
                    window.copy_from_slice(&word);
                }
            }
        }
    }
    bytes
}

fn gguf_seed() -> Vec<u8> {
    let text = |s: &str| [u64::try_from(s.len()).unwrap().to_le_bytes().to_vec(), s.as_bytes().to_vec()].concat();
    let mut out = b"GGUF".to_vec();
    out.extend_from_slice(&3_u32.to_le_bytes());
    out.extend_from_slice(&1_u64.to_le_bytes());
    out.extend_from_slice(&5_u64.to_le_bytes());
    for (key, kind, value) in [
        ("general.architecture", 8_u32, text("llama")),
        ("general.name", 8, text("Seed")),
        ("tokenizer.chat_template", 8, text("{{ messages }}")),
        ("llama.context_length", 4, 8192_u32.to_le_bytes().to_vec()),
        ("tokenizer.ggml.tokens", 9, [8_u32.to_le_bytes().to_vec(), 2_u64.to_le_bytes().to_vec(), text("a"), text("b")].concat()),
    ] {
        out.extend(text(key));
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend(value);
    }
    out.extend(text("t0"));
    out.extend_from_slice(&1_u32.to_le_bytes());
    out.extend_from_slice(&8_u64.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.resize(out.len().div_ceil(32) * 32 + 64, 0);
    out
}

#[test]
fn gguf_headers_never_panic() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("m.gguf");
    let seed = gguf_seed();
    std::fs::write(&path, &seed).unwrap();
    assert!(gguf::inspect(&path).is_ok(), "the seed itself is valid");
    let mut rng = Rng(0x5eed_0001);
    let mut rejected = 0;
    for _ in 0..3000 {
        std::fs::write(&path, mutate(&mut rng, &seed)).unwrap();
        if gguf::inspect(&path).is_err() {
            rejected += 1;
        }
    }
    assert!(rejected > 1000, "mutations were mostly rejected ({rejected}), so they reached the checks");
}

fn image_seeds() -> Vec<(&'static str, Vec<u8>)> {
    let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    png.extend_from_slice(&640_u32.to_be_bytes());
    png.extend_from_slice(&900_u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 0x11, 8, 3, 0x84, 2, 0x80, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1, 0xFF, 0xD9];
    let mut webp = b"RIFF\x14\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x00\x00\x00\x00".to_vec();
    webp.extend_from_slice(&[0x7f, 0x02, 0x00, 0x83, 0x03, 0x00]);
    vec![("png", png), ("jpeg", jpeg), ("webp", webp)]
}

#[test]
fn image_bodies_never_panic() {
    let mut rng = Rng(0x5eed_0002);
    for (mime, seed) in image_seeds() {
        let image = format!("data:image/{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&seed));
        let valid = api::parse(json!({"image": image, "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}}).to_string().as_bytes()).unwrap();
        assert_eq!((valid.width, valid.height), (640, 900), "{mime} seed is a valid header");
        let mut accepted = 0;
        for _ in 0..4000 {
            let bytes = mutate(&mut rng, &seed);
            let image = format!("data:image/{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes));
            let body = json!({"image": image, "sourceLanguage": "ja", "targetLanguage": "vi", "translator": {"mode": "local"}}).to_string();
            if let Ok(page) = api::parse(body.as_bytes()) {
                assert!(page.width >= 1 && page.height >= 1 && u64::from(page.width) * u64::from(page.height) <= api::MAX_PIXELS, "{mime}");
                assert!(page.width <= 16_384 && page.height <= 16_384, "{mime}");
                accepted += 1;
            }
            // The JSON text itself, mutated.
            drop(api::parse(&mutate(&mut rng, body.as_bytes())));
        }
        assert!(accepted > 0 && accepted < 4000, "{mime}: both outcomes occurred ({accepted} accepted)");
    }
}

/// A random JSON value, shaped like worker replies often enough to go deep.
fn value(rng: &mut Rng, depth: usize) -> Value {
    let keys = ["regions", "id", "box", "kind", "direction", "textLines", "polygon", "layout", "ocrParts", "original", "ocrAlternatives", "translations", "translated", "method", "patches", "image", "maskedPixels", "imagePixels"];
    match if depth > 4 { rng.below(4) } else { rng.below(7) } {
        0 => Value::Null,
        1 => json!(rng.below(2) == 1),
        2 => json!(f64::from(u32::try_from(rng.below(3000)).unwrap()) - 1000.5),
        3 => {
            let long = "x".repeat(rng.below(5000));
            let texts = ["r1", "vertical-columns", "data:image/png;base64,iVBORw0KGgo=", "", long.as_str()];
            json!(texts.get(rng.below(texts.len())).copied().unwrap_or_default())
        }
        4 | 5 => Value::Array((0..rng.below(6)).map(|_| value(rng, depth + 1)).collect()),
        _ => Value::Object((0..rng.below(6)).map(|_| (keys.get(rng.below(keys.len())).copied().unwrap_or("id").to_owned(), value(rng, depth + 1))).collect()),
    }
}

#[test]
fn worker_replies_never_panic() {
    #[derive(Clone)]
    struct Plain(String);
    impl contracts::RegionId for Plain {
        fn region_id(&self) -> &str {
            &self.0
        }
    }
    let regions = vec![Plain("r1".to_owned()), Plain("r2".to_owned())];
    let mut rng = Rng(0x5eed_0003);
    for _ in 0..20_000 {
        let reply = value(&mut rng, 0);
        drop(contracts::detections(&reply));
        drop(contracts::recognized(&reply, &regions));
        drop(contracts::translated(&reply, &regions));
        drop(contracts::restoration(&reply));
    }
}
