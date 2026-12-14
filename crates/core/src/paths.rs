//! Where a portable installation keeps its files.
//!
//! `root` is the `app` folder next to `MangaLens.exe`. Everything the app writes
//! lives under `root/.runtime`; the bundled catalog locks live under `root/reader`.
//! The Python workers resolve the same folders from their own location, so the
//! names here are part of the worker contract and must not change.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    /// `root` must be absolute: the projections hand these paths to the workers.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn runtime(&self) -> PathBuf {
        self.root.join(".runtime")
    }

    /// The only source of the user's model and runtime choices.
    #[must_use]
    pub fn settings(&self) -> PathBuf {
        self.runtime().join("settings.json")
    }

    /// Previous contents of every file a Save touches, while that Save runs.
    #[must_use]
    pub fn save_journal(&self) -> PathBuf {
        self.runtime().join("save-journal.json")
    }

    /// Where a Save moves aside a managed file too large to record in its journal, while that Save runs.
    #[must_use]
    pub fn save_aside(&self) -> PathBuf {
        self.runtime().join("save-aside")
    }

    #[must_use]
    pub fn cache(&self) -> PathBuf {
        self.runtime().join("cache")
    }

    /// A bundled, read-only lock file such as `ctd-lock.json`.
    #[must_use]
    pub fn lock(&self, name: &str) -> PathBuf {
        self.root.join("reader").join(name)
    }

    /// A bundled worker script such as `reader/service.py`.
    #[must_use]
    pub fn reader(&self, name: &str) -> PathBuf {
        self.root.join("reader").join(name)
    }

    /// Worker logs: durations and errors only, never page content.
    #[must_use]
    pub fn logs(&self) -> PathBuf {
        self.runtime().join("logs")
    }

    /// Bundled llama.cpp, extracted when the release is built.
    #[must_use]
    pub fn llama(&self) -> PathBuf {
        self.runtime().join("translator").join("llama")
    }

    /// The bundled Python runtime, next to the `app` folder.
    #[must_use]
    pub fn python(&self) -> PathBuf {
        let runtime = self.root.parent().unwrap_or(&self.root).join("runtimes").join("python");
        if cfg!(windows) { runtime.join("python.exe") } else { runtime.join("bin").join("python3") }
    }

    /// Libraries of the image workers, handed to `reader/launch_local.py`.
    #[must_use]
    pub fn site_packages(&self) -> PathBuf {
        let venv = self.runtime().join("reader-venv");
        // The Unix layout (lib/pythonX.Y/site-packages) is fixed when a Unix bundle is built.
        if cfg!(windows) { venv.join("Lib").join("site-packages") } else { venv.join("lib").join("site-packages") }
    }
}
