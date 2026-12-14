//! Files the Python workers read, generated from [`Settings`].
//!
//! The workers read these files directly:
//! - `.runtime/detector/selection.json`: `reader/detector_catalog.py` (exact key set).
//! - `.runtime/ocr/selection.json`: `reader/ocr_catalog.py` (exact key set).
//! - `.runtime/model-assets.json`: `reader/asset_paths.py`, used by
//!   `ctd_adapter.py` (`ctd`), `service.py` (`reader.ocr`) and `restorer.py`
//!   (`restorerPath`, the `restorer` entry of `files`).
//!
//! They are rewritten on every start and every Save with paths under the current
//! app folder, so a moved portable needs no relocation step. Only the fields the
//! workers read are written.

use crate::text::{Text, arg, say};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::fsx;
use crate::paths::Layout;
use crate::settings::{self, Settings, Stage};

/// Every file a Save may change. Nothing else is ever written by a Save.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManagedFile {
    #[serde(rename = "settings.json")]
    Settings,
    #[serde(rename = "detector/selection.json")]
    DetectorSelection,
    #[serde(rename = "ocr/selection.json")]
    OcrSelection,
    #[serde(rename = "model-assets.json")]
    ModelAssets,
    /// Saved API preferences and consent.
    #[serde(rename = "api.json")]
    ApiState,
    /// Address-bound DPAPI block.
    #[serde(rename = "api-key.bin")]
    ApiKey,
}

impl ManagedFile {
    /// All files included in a new Save journal.
    pub const ALL: [Self; 6] = [Self::Settings, Self::DetectorSelection, Self::OcrSelection, Self::ModelAssets, Self::ApiState, Self::ApiKey];

    #[must_use]
    pub fn path(self, layout: &Layout) -> PathBuf {
        match self {
            Self::Settings => layout.settings(),
            Self::DetectorSelection => layout.runtime().join("detector").join("selection.json"),
            Self::OcrSelection => layout.runtime().join("ocr").join("selection.json"),
            Self::ModelAssets => layout.runtime().join("model-assets.json"),
            Self::ApiState => layout.runtime().join(crate::api_config::FILE),
            Self::ApiKey => layout.runtime().join(crate::api_key::FILE),
        }
    }

    /// Fixed file name under `.runtime/save-aside` when this file is too large
    /// to inline in the Save journal.
    #[must_use]
    pub const fn aside_name(self) -> &'static str {
        match self {
            Self::Settings => "settings.json",
            Self::DetectorSelection => "detector-selection.json",
            Self::OcrSelection => "ocr-selection.json",
            Self::ModelAssets => "model-assets.json",
            Self::ApiState => "api.json",
            Self::ApiKey => "api-key.bin",
        }
    }

    /// Path of this file when moved aside during a Save.
    #[must_use]
    pub fn aside_path(self, layout: &Layout) -> PathBuf {
        layout.save_aside().join(self.aside_name())
    }
}

#[derive(Debug, Error)]
pub enum ProjectionError {
    #[error("{}", say(&Text::MissingBrokenExtractWholeMangaLens { e0: arg(&.0) }))]
    Lock(String),
    #[error("{}", say(&Text::AppFolderPathCannotReadAs { e0: arg(&.0) }))]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Settings(#[from] settings::SettingsError),
    #[error("{}", say(&Text::CouldNotWrite2 { path: arg(&.path), source: arg(&.source) }))]
    Write { path: String, source: std::io::Error },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    schema_version: u32,
    model: &'static str,
    device: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CtdLock {
    revision: String,
    model_sha256: String,
}

#[derive(Deserialize)]
struct RestorerLock {
    sha256: String,
    bytes: u64,
}

#[derive(Deserialize)]
struct OcrLock {
    repo: String,
    revision: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelAssets {
    schema_version: u32,
    ctd: Ctd,
    reader: Reader,
    restorer_path: PathBuf,
    files: [AssetFile; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Ctd {
    revision: String,
    model_sha256: String,
    model_path: PathBuf,
    vendor_path: PathBuf,
}

#[derive(Serialize)]
struct Reader {
    ocr: ReaderOcr,
}

/// Manga OCR loads the bundled Hugging Face snapshot folder as-is.
#[derive(Serialize)]
struct ReaderOcr {
    repo: String,
    revision: String,
    path: PathBuf,
}

#[derive(Serialize)]
struct AssetFile {
    role: &'static str,
    path: PathBuf,
    bytes: u64,
    sha256: String,
}

const LOCK_LIMIT: u64 = 64 * 1024;

fn lock<T: DeserializeOwned>(layout: &Layout, name: &str) -> Result<T, ProjectionError> {
    let path = layout.lock(name);
    let shown = || format!("reader/{name}");
    let bytes = fsx::read_limited(&path, LOCK_LIMIT).ok().flatten().ok_or_else(|| ProjectionError::Lock(shown()))?;
    serde_json::from_slice(fsx::strip_bom(&bytes)).map_err(|_| ProjectionError::Lock(shown()))
}

fn selection<M>(stage: Stage<M>, id: fn(M) -> &'static str) -> Result<Vec<u8>, ProjectionError> {
    let value = Selection { schema_version: 1, model: id(stage.model), device: stage.device.id() };
    pretty(&value)
}

fn pretty(value: &impl Serialize) -> Result<Vec<u8>, ProjectionError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn model_assets(layout: &Layout) -> Result<Vec<u8>, ProjectionError> {
    let ctd: CtdLock = lock(layout, "ctd-lock.json")?;
    let restorer: RestorerLock = lock(layout, "restorer-lock.json")?;
    let ocr: OcrLock = lock(layout, "ocr-lock.json")?;
    let runtime = layout.runtime();
    let restorer_path = runtime.join("restorer").join("big-lama.pt");
    let snapshot = runtime
        .join("model-cache")
        .join(format!("models--{}", ocr.repo.replace('/', "--")))
        .join("snapshots")
        .join(&ocr.revision);
    pretty(&ModelAssets {
        schema_version: 1,
        ctd: Ctd {
            revision: ctd.revision,
            model_sha256: ctd.model_sha256,
            model_path: runtime.join("ctd").join("comictextdetector.onnx"),
            vendor_path: runtime.join("ctd").join("vendor"),
        },
        reader: Reader { ocr: ReaderOcr { repo: ocr.repo, revision: ocr.revision, path: snapshot } },
        files: [AssetFile { role: "restorer", path: restorer_path.clone(), bytes: restorer.bytes, sha256: restorer.sha256 }],
        restorer_path,
    })
}

/// The exact contents of every managed file for `settings`.
///
/// # Errors
/// A bundled lock file is missing or invalid, or a path is not Unicode.
pub fn render(layout: &Layout, settings: &Settings) -> Result<Vec<(ManagedFile, Vec<u8>)>, ProjectionError> {
    Ok(vec![
        (ManagedFile::Settings, settings::encode(settings)?),
        (ManagedFile::DetectorSelection, selection(settings.detector, settings::Detector::id)?),
        (ManagedFile::OcrSelection, selection(settings.ocr, settings::Ocr::id)?),
        (ManagedFile::ModelAssets, model_assets(layout)?),
    ])
}

/// Writes each file whose contents differ from `rendered`.
///
/// # Errors
/// The first write that fails.
pub fn write(layout: &Layout, rendered: &[(ManagedFile, Vec<u8>)]) -> Result<(), ProjectionError> {
    for (file, bytes) in rendered {
        let path = file.path(layout);
        if fsx::matches_bytes(&path, bytes) {
            continue;
        }
        fsx::write_atomic(&path, bytes).map_err(|source| ProjectionError::Write { path: shown(layout, &path), source })?;
    }
    Ok(())
}

/// A path relative to the app folder, for messages.
#[must_use]
pub fn shown(layout: &Layout, path: &Path) -> String {
    path.strip_prefix(layout.root()).unwrap_or(path).display().to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::Value;

    /// An app folder with the real bundled lock files.
    pub(crate) fn layout() -> (tempfile::TempDir, Layout) {
        let folder = tempfile::tempdir().unwrap();
        let reader = folder.path().join("reader");
        std::fs::create_dir_all(&reader).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reader");
        for name in ["ctd-lock.json", "restorer-lock.json", "ocr-lock.json"] {
            std::fs::copy(source.join(name), reader.join(name)).unwrap();
        }
        let layout = Layout::new(folder.path().to_path_buf());
        (folder, layout)
    }

    fn json(rendered: &[(ManagedFile, Vec<u8>)], file: ManagedFile) -> Value {
        let (_, bytes) = rendered.iter().find(|(name, _)| *name == file).unwrap();
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn selections_have_exactly_the_keys_the_workers_accept() {
        let (_folder, layout) = layout();
        let settings = settings::tests::sample(&layout.root().join("m.gguf"));
        let rendered = render(&layout, &settings).unwrap();
        assert_eq!(json(&rendered, ManagedFile::DetectorSelection), serde_json::json!({"schemaVersion": 1, "model": "ctd", "device": "cpu"}));
        assert_eq!(json(&rendered, ManagedFile::OcrSelection), serde_json::json!({"schemaVersion": 1, "model": "charspot-small", "device": "gpu"}));
    }

    #[test]
    fn model_assets_point_inside_the_current_app_folder() {
        let (_folder, layout) = layout();
        let settings = settings::tests::sample(&layout.root().join("m.gguf"));
        let assets = json(&render(&layout, &settings).unwrap(), ManagedFile::ModelAssets);
        let runtime = layout.runtime();
        let path = |value: &Value| PathBuf::from(value.as_str().unwrap());
        assert_eq!(assets["schemaVersion"], 1);
        assert_eq!(path(&assets["ctd"]["modelPath"]), runtime.join("ctd/comictextdetector.onnx"));
        assert_eq!(assets["ctd"]["modelSha256"], "1a86ace74961413cbd650002e7bb4dcec4980ffa21b2f19b86933372071d718f");
        assert!(path(&assets["reader"]["ocr"]["path"]).ends_with("models--kha-white--manga-ocr-base/snapshots/aa6573bd10b0d446cbf622e29c3e084914df9741"));
        assert!(assets["reader"]["ocr"].get("weights").is_none() && assets["reader"]["ocr"].get("customWeights").is_none());
        assert_eq!(path(&assets["restorerPath"]), runtime.join("restorer/big-lama.pt"));
        assert_eq!(assets["files"][0]["role"], "restorer");
        assert_eq!(assets["files"][0]["bytes"], 205_669_692);
    }

    #[test]
    fn missing_lock_is_reported_by_name() {
        let (_folder, layout) = layout();
        std::fs::remove_file(layout.lock("ocr-lock.json")).unwrap();
        let settings = settings::tests::sample(&layout.root().join("m.gguf"));
        let error = render(&layout, &settings).unwrap_err().to_string();
        assert!(error.contains("reader/ocr-lock.json"), "{error}");
    }

    #[test]
    fn write_skips_files_that_already_match() {
        let (_folder, layout) = layout();
        let settings = settings::tests::sample(&layout.root().join("m.gguf"));
        let rendered = render(&layout, &settings).unwrap();
        write(&layout, &rendered).unwrap();
        let path = ManagedFile::ModelAssets.path(&layout);
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        write(&layout, &rendered).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);
    }
}
