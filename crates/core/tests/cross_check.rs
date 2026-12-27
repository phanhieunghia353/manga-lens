//! Checks against code outside this crate, on files that are not in the
//! repository. Both tests are ignored by default.
//!
//! GGUF header parity with an external parser on a real model: set
//! `MANGA_LENS_GGUF` to the file and `MANGA_LENS_GGUF_EXPECTED` to its expected
//! JSON, then run `cargo test -p manga-lens-core --test cross_check header -- --ignored`.
//!
//! Projections read by the unchanged Python workers: set
//! `MANGA_LENS_PROJECTION_OUT` to an app folder holding `reader/*-lock.json`, run
//! `cargo test -p manga-lens-core --test cross_check projections -- --ignored`, then
//! run `detector_catalog.selection`, `ocr_catalog.selection` and the
//! `model-assets.json` reads of `ctd_adapter.py`, `service.py` and `restorer.py` on it.

use manga_lens_core::gguf;
use serde_json::{Value, json};

#[test]
#[ignore = "needs a local GGUF file"]
fn header_matches_the_node_parser() {
    let path = std::env::var_os("MANGA_LENS_GGUF").expect("MANGA_LENS_GGUF");
    let expected: Value = serde_json::from_str(&std::env::var("MANGA_LENS_GGUF_EXPECTED").expect("MANGA_LENS_GGUF_EXPECTED")).expect("JSON");
    let (header, _) = gguf::inspect(std::path::Path::new(&path)).expect("valid GGUF");
    let actual = json!({
        "architecture": header.architecture,
        "name": header.name,
        "contextLength": header.context_length,
        "templateSha256": header.template_sha256,
        "tensors": header.tensors,
    });
    assert_eq!(actual, expected);
}

/// Writes projections for a sample configuration into `MANGA_LENS_PROJECTION_OUT`
/// (an app folder with `reader/*-lock.json`), so the Python readers can be run on them.
#[test]
#[ignore = "writes into a folder given by the caller"]
fn write_projections_for_the_python_readers() {
    use manga_lens_core::gguf::{Gguf, Stamp};
    use manga_lens_core::settings::{Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions};
    use manga_lens_core::{paths::Layout, projection};

    let root = std::path::PathBuf::from(std::env::var_os("MANGA_LENS_PROJECTION_OUT").expect("MANGA_LENS_PROJECTION_OUT"));
    let layout = Layout::new(root.clone());
    let settings = Settings {
        schema_version: SCHEMA_VERSION,
        translator: Some(Translator {
            gguf: Gguf { path: root.join("m.gguf"), sha256: "0".repeat(64), stamp: Stamp { bytes: 1, modified_ns: None, created_ns: None }, context_length: 8192 },
            options: TranslatorOptions::for_model(Device::Auto, 8192),
        }),
        detector: Stage { model: Detector::Ctd, device: Device::Cpu },
        ocr: Stage { model: Ocr::NarR16, device: Device::Gpu },
        restoration: true,
        restorer_device: Device::Auto,
    };
    projection::write(&layout, &projection::render(&layout, &settings).expect("render")).expect("write");
}

/// Migration from a real old portable (read-only): `MANGA_LENS_OLD_PORTABLE=<folder>`.
#[test]
#[ignore = "needs an old portable folder"]
fn migrate_from_a_real_old_portable() {
    let folder = std::path::PathBuf::from(std::env::var_os("MANGA_LENS_OLD_PORTABLE").expect("MANGA_LENS_OLD_PORTABLE"));
    let migration = manga_lens_core::migrate::from_folder(&folder).expect("a Manga Lens folder");
    println!("{migration:#?}");
}
