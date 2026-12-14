//! "Dùng cấu hình từ bản cũ…": pre-fills a [`Draft`] from an older portable folder.
//!
//! Read-only: no file of the old installation is changed, and nothing is applied
//! until the user presses Save. Every value is checked like a form value; one
//! that does not pass is left at its default and reported. `.env`, the
//! installation id and the cache are never migrated.
//!
//! Sources, newest first:
//! - `.runtime/model-assets.json` `translator.modelPath` and `translator.model.settings`;
//! - `.runtime/translator/profiles.json`, the selected user profile, when
//!   it belongs to the current model set (`baselineEpoch`);
//! - `.runtime/translator/manifest.json` `modelPath` (legacy layout);
//! - `.runtime/detector/selection.json`, `.runtime/ocr/selection.json`;
//! - `.runtime/desktop-preferences.json` `cpu`.

use crate::text::{Text, arg, say};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::fsx;
use crate::settings::{Detector, Device, Draft, Field, Ocr, Stage, TranslatorOptions};

const LIMIT: u64 = 256 * 1024;

#[derive(Debug, Error)]
pub enum MigrateError {
    #[error("{}", say(&Text::NoMangaLensConfigurationFolderChoose))]
    NotFound,
}

/// What was taken from the old installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Gguf,
    TranslatorOptions,
    TranslatorDevice,
    Detector,
    Ocr,
}

#[derive(Debug, PartialEq)]
pub struct Migration {
    pub draft: Draft,
    pub taken: Vec<Item>,
    /// Values found but not usable, and things the user should know.
    pub notes: Vec<String>,
}

/// The `.runtime` folder of an old installation: given the folder itself, the
/// `app` folder, or the portable folder holding `app`.
fn runtime_folder(folder: &Path) -> Option<PathBuf> {
    let candidates = [folder.to_path_buf(), folder.join(".runtime"), folder.join("app").join(".runtime")];
    candidates.into_iter().find(|candidate| {
        candidate.file_name().is_some_and(|name| name == ".runtime")
            && ["translator", "detector", "ocr", "model-assets.json", "desktop-preferences.json"].iter().any(|name| candidate.join(name).exists())
    })
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = fsx::read_limited(path, LIMIT).ok().flatten()?;
    serde_json::from_slice(fsx::strip_bom(&bytes)).ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldOptions {
    context_size: Option<u32>,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Assets {
    translator: Option<AssetsTranslator>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetsTranslator {
    model_path: Option<PathBuf>,
    selection_epoch: Option<String>,
    model: Option<AssetsModel>,
}

#[derive(Deserialize)]
struct AssetsModel {
    settings: Option<OldOptions>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profiles {
    selected: String,
    baseline_epoch: Option<String>,
    #[serde(default, rename = "profiles")]
    entries: Vec<Profile>,
}

#[derive(Deserialize)]
struct Profile {
    id: String,
    path: PathBuf,
    settings: Option<OldOptions>,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(rename = "modelPath")]
    model_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Selection<M> {
    model: M,
    device: Device,
}

#[derive(Deserialize)]
struct Preferences {
    cpu: bool,
}

/// A path on a local drive. Paths from an old installation are untrusted: UNC
/// shares (`\\host\share`, `\\?\UNC\…`) and device paths (`\\.\…`) are refused.
fn on_this_machine(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(prefix)) => matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
        Some(Component::RootDir) => !path.to_string_lossy().starts_with("//"),
        _ => false,
    }
}

/// The GGUF and options the old installation was using.
fn translator(runtime: &Path) -> Option<(PathBuf, Option<OldOptions>)> {
    let assets: Option<Assets> = read(&runtime.join("model-assets.json"));
    let linked = assets.and_then(|assets| assets.translator);
    let epoch = linked.as_ref().and_then(|t| t.selection_epoch.clone());
    let profiles: Option<Profiles> = read(&runtime.join("translator").join("profiles.json"));
    let profile = profiles.and_then(|registry| {
        // A newer model choice in model-assets.json resets the profile selection.
        let current = epoch.is_none() || registry.baseline_epoch == epoch;
        let selected = registry.selected;
        registry.entries.into_iter().find(|p| current && selected != "default" && p.id == selected)
    });
    if let Some(profile) = profile {
        return Some((profile.path, profile.settings));
    }
    if let Some(AssetsTranslator { model_path: Some(path), model, .. }) = linked {
        return Some((path, model.and_then(|m| m.settings)));
    }
    let manifest: Manifest = read(&runtime.join("translator").join("manifest.json"))?;
    manifest.model_path.map(|path| (path, None))
}

/// Reads the old installation under `folder`.
///
/// # Errors
/// `NotFound` when `folder` holds no Manga Lens configuration.
pub fn from_folder(folder: &Path) -> Result<Migration, MigrateError> {
    let runtime = runtime_folder(folder).ok_or(MigrateError::NotFound)?;
    let mut draft = Draft::default();
    let (mut taken, mut notes) = (Vec::new(), Vec::new());

    if let Some(preferences) = read::<Preferences>(&runtime.join("desktop-preferences.json")) {
        draft.translator.device = if preferences.cpu { Device::Cpu } else { Device::Auto };
        taken.push(Item::TranslatorDevice);
    }
    if let Some((path, options)) = translator(&runtime) {
        if !on_this_machine(&path) {
            // Checked before the path is touched: opening \\host\share makes Windows
            // send the user's sign-in (NTLM) to that host.
            notes.push(say(&Text::OldTranslationModelPathPointsNetwork { path: arg(&path.display()) }));
        } else if path.is_absolute() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) && path.is_file() {
            if path.starts_with(&runtime) {
                notes.push(say(&Text::TranslationModelInsideOldVersionS));
            }
            draft.gguf = Some(path);
            taken.push(Item::Gguf);
        } else {
            notes.push(say(&Text::OldTranslationModelFileNoLonger { path: arg(&path.display()) }));
        }
        if let Some(old) = options {
            let defaults = TranslatorOptions::default();
            let candidate = TranslatorOptions {
                device: draft.translator.device,
                context_size: old.context_size.unwrap_or(defaults.context_size),
                max_tokens: old.max_tokens.unwrap_or(defaults.max_tokens),
                temperature: old.temperature.unwrap_or(defaults.temperature),
            };
            let probe = Draft { translator: candidate, ..draft.clone() };
            let bad = probe.issues().iter().any(|issue| matches!(issue.field, Field::ContextSize | Field::MaxTokens | Field::Temperature));
            if bad {
                notes.push(say(&Text::OldContextTokenTemperatureSettingsWere));
            } else {
                draft.translator = candidate;
                taken.push(Item::TranslatorOptions);
            }
        }
    }
    if let Some(selection) = read::<Selection<Detector>>(&runtime.join("detector").join("selection.json")) {
        let stage = Stage { model: selection.model, device: selection.device };
        if stage.device == Device::Gpu && !stage.model.supports_gpu() {
            notes.push(say(&Text::OldTextDetectionCtdGpuCtd));
            draft.detector = Stage { device: Device::Auto, ..stage };
        } else {
            draft.detector = stage;
        }
        taken.push(Item::Detector);
    }
    if let Some(selection) = read::<Selection<Ocr>>(&runtime.join("ocr").join("selection.json")) {
        draft.ocr = Stage { model: selection.model, device: selection.device };
        taken.push(Item::Ocr);
    }
    Ok(Migration { draft, taken, notes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn json_path(path: &Path) -> String {
        serde_json::to_string(path).unwrap()
    }

    /// Sample files of an older portable layout (BOM included).
    fn portable_020(folder: &Path, gguf: &Path) -> PathBuf {
        let runtime = folder.join("app").join(".runtime");
        write(&runtime.join("desktop-preferences.json"), "\u{feff}{\"cpu\":true}");
        write(&runtime.join("detector/selection.json"), "{\n  \"schemaVersion\": 1,\n  \"model\": \"ctd\",\n  \"device\": \"cpu\"\n}");
        write(&runtime.join("ocr/selection.json"), "{\"schemaVersion\":1,\"model\":\"nar-r16\",\"device\":\"gpu\"}");
        let assets = format!(
            "{{\"schemaVersion\":1,\"files\":[],\"translator\":{{\"modelPath\":{},\"selectionEpoch\":\"e1\",\"model\":{{\"file\":\"m.gguf\",\"userFile\":true,\"settings\":{{\"contextSize\":8192,\"maxTokens\":2048,\"temperature\":0.3}}}}}}}}",
            json_path(gguf)
        );
        write(&runtime.join("model-assets.json"), &assets);
        runtime
    }

    #[test]
    fn reads_a_020_portable_without_changing_it() {
        let folder = tempfile::tempdir().unwrap();
        let gguf = folder.path().join("models/m.gguf");
        write(&gguf, "GGUF");
        let runtime = portable_020(folder.path(), &gguf);
        let before: Vec<_> = ["model-assets.json", "detector/selection.json"].iter().map(|n| fs::read(runtime.join(n)).unwrap()).collect();

        let migration = from_folder(folder.path()).unwrap();
        assert_eq!(migration.draft.gguf.as_deref(), Some(gguf.as_path()));
        assert_eq!(migration.draft.translator, TranslatorOptions { device: Device::Cpu, context_size: 8192, max_tokens: 2048, temperature: 0.3 });
        assert_eq!(migration.draft.detector, Stage { model: Detector::Ctd, device: Device::Cpu });
        assert_eq!(migration.draft.ocr, Stage { model: Ocr::NarR16, device: Device::Gpu });
        assert!(migration.draft.restoration);
        assert_eq!(migration.taken.len(), 5);
        assert!(migration.notes.is_empty(), "{:?}", migration.notes);

        let after: Vec<_> = ["model-assets.json", "detector/selection.json"].iter().map(|n| fs::read(runtime.join(n)).unwrap()).collect();
        assert_eq!(before, after);
        assert_eq!(from_folder(&runtime).unwrap(), migration, "the .runtime folder itself works too");
    }

    #[test]
    fn selected_profile_wins_only_while_it_is_current() {
        let folder = tempfile::tempdir().unwrap();
        let (base, profile) = (folder.path().join("base.gguf"), folder.path().join("profile.gguf"));
        write(&base, "GGUF");
        write(&profile, "GGUF");
        let runtime = portable_020(folder.path(), &base);
        let registry = |epoch: &str| {
            format!(
                "{{\"schemaVersion\":1,\"selected\":\"user-1\",\"baselineEpoch\":\"{epoch}\",\"profiles\":[{{\"id\":\"user-1\",\"path\":{},\"settings\":{{\"contextSize\":4096,\"maxTokens\":1024,\"temperature\":0.2}}}}]}}",
                json_path(&profile)
            )
        };
        write(&runtime.join("translator/profiles.json"), &registry("e1"));
        let current = from_folder(folder.path()).unwrap();
        assert_eq!(current.draft.gguf.as_deref(), Some(profile.as_path()));
        assert_eq!(current.draft.translator.context_size, 4096);

        write(&runtime.join("translator/profiles.json"), &registry("old"));
        assert_eq!(from_folder(folder.path()).unwrap().draft.gguf.as_deref(), Some(base.as_path()));
    }

    #[test]
    fn invalid_or_missing_values_fall_back_with_a_note() {
        let folder = tempfile::tempdir().unwrap();
        let runtime = folder.path().join(".runtime");
        let missing = folder.path().join("gone.gguf");
        write(&runtime.join("translator/manifest.json"), &format!("{{\"modelPath\":{}}}", json_path(&missing)));
        write(&runtime.join("detector/selection.json"), "{\"schemaVersion\":1,\"model\":\"ctd\",\"device\":\"gpu\"}");
        write(&runtime.join("ocr/selection.json"), "{\"model\":\"some-checkpoint\",\"device\":\"cpu\"}");

        let migration = from_folder(folder.path()).unwrap();
        assert_eq!(migration.draft.gguf, None);
        assert_eq!(migration.draft.detector, Stage { model: Detector::Ctd, device: Device::Auto });
        assert_eq!(migration.draft.ocr, Draft::default().ocr);
        assert_eq!(migration.taken, [Item::Detector]);
        assert_eq!(migration.notes.len(), 2, "{:?}", migration.notes);
    }

    #[test]
    fn a_folder_without_manga_lens_is_rejected() {
        let folder = tempfile::tempdir().unwrap();
        assert!(matches!(from_folder(folder.path()), Err(MigrateError::NotFound)));
    }

    #[cfg(windows)]
    #[test]
    fn network_and_device_paths_from_an_old_folder_are_never_used() {
        for local in [r"C:\models\m.gguf", r"\\?\C:\models\m.gguf"] {
            assert!(on_this_machine(Path::new(local)), "{local}");
        }
        for remote in [r"\\attacker\share\m.gguf", r"\\?\UNC\attacker\share\m.gguf", r"\\.\pipe\m.gguf", "//attacker/share/m.gguf"] {
            assert!(!on_this_machine(Path::new(remote)), "{remote}");
        }
        let folder = tempfile::tempdir().unwrap();
        let runtime = folder.path().join(".runtime");
        write(&runtime.join("model-assets.json"), r#"{"translator":{"modelPath":"\\\\attacker\\share\\m.gguf"}}"#);
        let migration = from_folder(folder.path()).unwrap();
        assert_eq!(migration.draft.gguf, None);
        assert!(migration.notes.iter().any(|note| note.contains("trỏ ra mạng")), "{:?}", migration.notes);
    }
}
