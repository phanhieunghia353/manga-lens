//! Tests for `manga_lens_app::engine::local_gguf_state` (the Retry / Restart check).
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::path::PathBuf;

use manga_lens_app::engine::{LocalGguf, local_gguf_state};
use manga_lens_core::gguf::{Gguf, Stamp};

fn temp_gguf() -> (tempfile::TempDir, PathBuf, Gguf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model.gguf");
    std::fs::write(&path, b"gguf-initial-model").unwrap();
    let stamp = Stamp::of(&path).unwrap();
    let gguf = Gguf {
        path: path.clone(),
        sha256: "0".repeat(64),
        stamp,
        context_length: 8192,
    };
    (dir, path, gguf)
}

#[tokio::test]
async fn unchanged_gguf_not_already_stale_is_allowed() {
    let (_dir, _path, gguf) = temp_gguf();
    assert_eq!(local_gguf_state(false, &gguf).await, LocalGguf::Ready);
}

#[tokio::test]
async fn rewritten_gguf_with_different_length_is_blocked() {
    let (_dir, path, gguf) = temp_gguf();
    std::fs::write(&path, b"gguf-initial-model-rewritten-different-length").unwrap();
    assert_eq!(local_gguf_state(false, &gguf).await, LocalGguf::Stale);
}

#[tokio::test]
async fn deleted_gguf_is_blocked() {
    let (_dir, path, gguf) = temp_gguf();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(local_gguf_state(false, &gguf).await, LocalGguf::Stale);
}

#[tokio::test]
async fn already_stale_holds_latch_for_unchanged_gguf() {
    let (_dir, _path, gguf) = temp_gguf();
    assert_eq!(local_gguf_state(true, &gguf).await, LocalGguf::Stale);
}
