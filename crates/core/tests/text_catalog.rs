//! Verifies no `tr!(` or `i18n::pick(` remains in any source file under
//! `crates/*/src`, and that `crates/core/src/i18n.rs` defines neither
//! `macro_rules! tr` nor `fn pick`.

use std::path::{Path, PathBuf};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn contains_call(contents: &str, needle: &str) -> bool {
    let bytes = contents.as_bytes();
    contents.match_indices(needle).any(|(idx, _)| {
        idx.checked_sub(1).and_then(|before| bytes.get(before)).is_none_or(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_'))
    })
}

#[test]
fn source_files_contain_no_tr_or_pick() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap();

    let mut rs_files = Vec::new();
    for entry in std::fs::read_dir(repo_root.join("crates")).unwrap() {
        let src_dir = entry.unwrap().path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut rs_files).unwrap();
        }
    }
    assert!(!rs_files.is_empty(), "expected .rs files under crates/*/src");

    for path in rs_files {
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            !contains_call(&contents, "tr!("),
            "source file still contains `tr!(`: {}",
            path.display(),
        );
        assert!(
            !contains_call(&contents, "i18n::pick("),
            "source file still contains `i18n::pick(`: {}",
            path.display(),
        );
    }

    let i18n_path = repo_root.join("crates/core/src/i18n.rs");
    let i18n_contents = std::fs::read_to_string(&i18n_path).unwrap();
    assert!(
        !i18n_contents.contains("macro_rules! tr"),
        "crates/core/src/i18n.rs still defines `macro_rules! tr`",
    );
    assert!(
        !i18n_contents.contains("fn pick"),
        "crates/core/src/i18n.rs still defines `fn pick`",
    );
}
