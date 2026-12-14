//! Tests for GGUF identity-carrying reads (`crates/core/src/gguf.rs`).

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use manga_lens_core::gguf::{self, GgufError, Stamp};
use tokio_util::sync::CancellationToken;

const STRING_KIND: u32 = 8;
const U32_KIND: u32 = 4;

fn gguf_text(value: &str) -> Vec<u8> {
    let mut out = u64::try_from(value.len()).unwrap_or(0).to_le_bytes().to_vec();
    out.extend_from_slice(value.as_bytes());
    out
}

fn minimal_gguf_bytes(name: &str, context: u32, extra_tail: usize) -> Vec<u8> {
    let kv: Vec<(&str, u32, Vec<u8>)> = vec![
        ("general.architecture", STRING_KIND, gguf_text("llama")),
        ("general.name", STRING_KIND, gguf_text(name)),
        ("tokenizer.chat_template", STRING_KIND, gguf_text("{{ messages }}")),
        ("llama.context_length", U32_KIND, context.to_le_bytes().to_vec()),
    ];

    let mut out = b"GGUF".to_vec();
    out.extend_from_slice(&3_u32.to_le_bytes());
    out.extend_from_slice(&1_u64.to_le_bytes()); // tensors
    out.extend_from_slice(&u64::try_from(kv.len()).unwrap_or(0).to_le_bytes());
    for (key, kind, payload) in kv {
        out.extend(gguf_text(key));
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&payload);
    }
    // Tensor t0: 1 dimension of size 8, type 0, offset 0.
    out.extend(gguf_text("t0"));
    out.extend_from_slice(&1_u32.to_le_bytes());
    out.extend_from_slice(&8_u64.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());

    let padded = out.len().div_ceil(32) * 32 + 64 + 32 + extra_tail;
    out.resize(padded, 0);
    out
}

#[expect(clippy::unwrap_used, reason = "test helper: writing a minimal GGUF fixture")]
fn write_gguf(folder: &Path, filename: &str, model_name: &str, context: u32, extra_tail: usize) -> PathBuf {
    let path = folder.join(filename);
    fs::write(&path, minimal_gguf_bytes(model_name, context, extra_tail)).unwrap();
    path
}

#[test]
fn inspect_returns_header_and_matching_stamp() {
    let folder = tempfile::tempdir().unwrap();
    let path = write_gguf(folder.path(), "model.gguf", "Tiny test model", 8192, 0);

    let (header, stamp) = gguf::inspect(&path).unwrap();
    let expected_stamp = Stamp::of(&path).unwrap();

    assert_eq!(stamp, expected_stamp);
    assert_eq!(header.architecture, "llama");
    assert_eq!(header.name, "Tiny test model");
    assert_eq!(header.context_length, 8192);
    assert_eq!(header.bytes, expected_stamp.bytes);
}

#[test]
fn inspect_saved_returns_header_when_unchanged() {
    let folder = tempfile::tempdir().unwrap();
    let path = write_gguf(folder.path(), "saved.gguf", "Saved model", 8192, 0);
    let (gguf, expected_header) = gguf::fingerprint(&path, &CancellationToken::new()).unwrap();

    let header = gguf::inspect_saved(&gguf).unwrap();
    assert_eq!(header, expected_header);
}

#[test]
fn inspect_saved_returns_changed_when_replaced_with_different_size() {
    let folder = tempfile::tempdir().unwrap();
    let path = write_gguf(folder.path(), "saved.gguf", "Original", 8192, 0);
    let (gguf, _) = gguf::fingerprint(&path, &CancellationToken::new()).unwrap();

    let replacement = minimal_gguf_bytes("Original", 8192, 64);
    assert_ne!(u64::try_from(replacement.len()).unwrap(), gguf.stamp.bytes);
    fs::write(&path, replacement).unwrap();

    let err = gguf::inspect_saved(&gguf).unwrap_err();
    assert!(matches!(err, GgufError::Changed), "expected Changed, got {err:?}");
}

#[test]
fn inspect_saved_returns_changed_when_replaced_with_same_size_and_different_time() {
    let folder = tempfile::tempdir().unwrap();
    let path = write_gguf(folder.path(), "saved.gguf", "SameSize", 8192, 0);
    let (gguf, _) = gguf::fingerprint(&path, &CancellationToken::new()).unwrap();

    let replacement = minimal_gguf_bytes("SameSize", 16384, 0);
    assert_eq!(u64::try_from(replacement.len()).unwrap(), gguf.stamp.bytes);
    fs::write(&path, replacement).unwrap();
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
    drop(file);

    let err = gguf::inspect_saved(&gguf).unwrap_err();
    assert!(matches!(err, GgufError::Changed), "expected Changed, got {err:?}");
}

#[test]
fn inspect_saved_returns_not_found_when_file_is_deleted() {
    let folder = tempfile::tempdir().unwrap();
    let path = write_gguf(folder.path(), "saved.gguf", "Deleted", 8192, 0);
    let (gguf, _) = gguf::fingerprint(&path, &CancellationToken::new()).unwrap();

    fs::remove_file(&path).unwrap();
    let err = gguf::inspect_saved(&gguf).unwrap_err();
    assert!(
        matches!(err, GgufError::Io(ref io_err) if io_err.kind() == io::ErrorKind::NotFound),
        "expected Io(NotFound), got {err:?}"
    );
}

#[test]
fn inspect_returns_not_gguf_file_when_path_is_a_directory() {
    let folder = tempfile::tempdir().unwrap();
    let dir_path = folder.path().join("m.gguf");
    fs::create_dir(&dir_path).unwrap();

    let err = gguf::inspect(&dir_path).unwrap_err();
    assert!(
        matches!(err, GgufError::NotGgufFile),
        "expected NotGgufFile for directory path, got {err:?}"
    );
}
