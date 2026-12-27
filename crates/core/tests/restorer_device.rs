//! Restorer device setting, cache key identity, and supervisor enforcement.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use manga_lens_core::api::{Format, PageRequest};
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::identity::{Actual, Running};
use manga_lens_core::jobs::{Generation, Pipeline, TranslatorView};
use manga_lens_core::language::{Language, SourceLanguage};
use manga_lens_core::paths::Layout;
use manga_lens_core::pipeline::{Active, ActiveTranslator, ImagePipeline, Ports};
use manga_lens_core::save::{Runtime, Target};
use manga_lens_core::settings::{
    self, Change, Changes, Detector, Device, Draft, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions,
};
use manga_lens_core::workers::{
    Bundled, Plan, SECRET_ENV, Secret, Spec, Supervisor, WorkerClient, WorkerError, WorkerId, port_open,
};
use tokio_util::sync::CancellationToken;

#[path = "support/ports.rs"]
mod ports;
use ports::free_port;

const FAKE: &str = env!("CARGO_BIN_EXE_manga-lens-fake-worker");

fn client() -> WorkerClient {
    WorkerClient::new(Secret::new(), Secret::new()).unwrap()
}

fn sample_settings(gguf_path: &Path, restoration: bool, restorer_device: Device) -> Settings {
    Settings {
        schema_version: SCHEMA_VERSION,
        translator: Some(Translator {
            gguf: Gguf {
                path: gguf_path.to_path_buf(),
                sha256: "a".repeat(64),
                stamp: Stamp { bytes: 4096, modified_ns: Some(1), created_ns: None },
                context_length: 32768,
            },
            options: TranslatorOptions::default(),
        }),
        detector: Stage { model: Detector::Ctd, device: Device::Cpu },
        ocr: Stage { model: Ocr::CharSpotSmall, device: Device::Gpu },
        restoration,
        restorer_device,
    }
}

fn pipeline() -> ImagePipeline {
    ImagePipeline::new(Arc::new(client()), Ports { detector: 1, ocr: 2, restorer: 3, translator: 4 })
}

fn translator() -> Translator {
    Translator {
        gguf: Gguf {
            path: PathBuf::from(r"C:\test\model.gguf"),
            sha256: "0".repeat(64),
            stamp: Stamp { bytes: 64, modified_ns: None, created_ns: None },
            context_length: 4096,
        },
        options: TranslatorOptions::for_model(Device::Auto, 4096),
    }
}

fn active(running: Running, restoration: bool) -> Active {
    Active {
        settings: Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(translator()),
            detector: Stage { model: Detector::PpOcrV6Small, device: Device::Auto },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration,
            restorer_device: Device::Auto,
        },
        running,
        bundle: "test-bundle".to_owned(),
        translator: ActiveTranslator::Local { translator: translator(), device: Actual::Gpu },
        lost_gpu: Arc::default(),
    }
}

fn request() -> PageRequest {
    PageRequest {
        image: "data:image/png;base64,AA==".to_owned(),
        format: Format::Png,
        width: 1,
        height: 1,
        image_sha256: "a".repeat(64),
        source: SourceLanguage::Known(Language::Ja),
        target: Language::Vi,
        bypass_cache: false,
        translator: TranslatorView::Local,
    }
}

struct Fakes {
    folder: tempfile::TempDir,
    gguf_path: PathBuf,
    gguf_stamp: Stamp,
    ports: Vec<(WorkerId, u16)>,
    extra: Vec<(WorkerId, Vec<String>)>,
}

impl Fakes {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let gguf_path = folder.path().join("model.gguf");
        std::fs::write(&gguf_path, b"GGUF-test-model-bytes").unwrap();
        let gguf_stamp = Stamp::of(&gguf_path).unwrap();
        let ports = [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator]
            .map(|id| (id, free_port()))
            .to_vec();
        Self { folder, gguf_path, gguf_stamp, ports, extra: Vec::new() }
    }

    fn target(&self, restoration: bool, restorer_device: Device) -> Target {
        let settings = Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(Translator {
                gguf: Gguf {
                    path: self.gguf_path.clone(),
                    sha256: "0".repeat(64),
                    stamp: self.gguf_stamp,
                    context_length: 8192,
                },
                options: TranslatorOptions::for_model(Device::Auto, 8192),
            }),
            detector: Stage { model: Detector::Ctd, device: Device::Cpu },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration,
            restorer_device,
        };
        Target { settings, api: None }
    }

    fn port(&self, id: WorkerId) -> u16 {
        self.ports.iter().find(|(worker, _)| *worker == id).unwrap().1
    }

    fn spec(&self, id: WorkerId, target: &Target, client: &WorkerClient) -> Spec {
        let settings = &target.settings;
        let port = self.port(id);
        let mut args: Vec<String> = vec!["--port".into(), port.to_string()];
        let mut env = Vec::new();
        match id {
            WorkerId::Translator => {
                let key = self.folder.path().join("auth-token");
                std::fs::write(&key, client.llama_key().expose()).unwrap();
                args.extend(["--llama".into(), "--api-key-file".into(), key.display().to_string()]);
            }
            _ => env.push((OsString::from(SECRET_ENV), OsString::from(client.secret().expose()))),
        }
        let (model, device) = match id {
            WorkerId::Ocr => (settings.ocr.model.id(), settings.ocr.device.id()),
            WorkerId::Restorer => ("lama", settings.restorer_device.id()),
            _ => (settings.detector.model.id(), settings.detector.device.id()),
        };
        args.extend(["--model".into(), model.into(), "--device".into(), device.into()]);
        args.extend(self.extra.iter().filter(|(worker, _)| *worker == id).flat_map(|(_, more)| more.clone()));
        Spec {
            id,
            program: PathBuf::from(FAKE),
            args: args.into_iter().map(OsString::from).collect(),
            cwd: self.folder.path().to_path_buf(),
            env,
            port,
            log: self.folder.path().join(format!("{}.log", id.log_name())),
            ready_timeout: Duration::from_secs(10),
        }
    }
}

struct FakePlan(Arc<Fakes>);

impl Plan for FakePlan {
    fn specs(&self, target: &Target, client: &WorkerClient) -> Result<Vec<Spec>, WorkerError> {
        let mut ids = vec![WorkerId::Detector, WorkerId::Ocr];
        if target.settings.restoration {
            ids.push(WorkerId::Restorer);
        }
        if target.local().is_some() {
            ids.push(WorkerId::Translator);
        }
        Ok(ids.into_iter().map(|id| self.0.spec(id, target, client)).collect())
    }
}

fn supervisor(fakes: &Arc<Fakes>) -> (Supervisor<FakePlan>, Arc<AtomicBool>) {
    let ready = Arc::new(AtomicBool::new(false));
    (Supervisor::new(FakePlan(Arc::clone(fakes)), Arc::clone(&ready), Generation::default()).unwrap(), ready)
}

#[test]
fn restorer_device_defaults_to_auto_when_missing_and_is_always_encoded() {
    let folder = tempfile::tempdir().unwrap();
    let gguf = folder.path().join("model.gguf");
    for (device, expected) in [(Device::Auto, "auto"), (Device::Cpu, "cpu"), (Device::Gpu, "gpu")] {
        let settings = sample_settings(&gguf, true, device);
        let bytes = settings::encode(&settings).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value.get("restorerDevice").and_then(serde_json::Value::as_str), Some(expected));
        assert_eq!(settings::parse(&bytes, Path::new("settings.json")).unwrap(), settings);
    }

    let bytes = settings::encode(&sample_settings(&gguf, true, Device::Gpu)).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value.as_object_mut().unwrap().remove("restorerDevice");
    let parsed = settings::parse(value.to_string().as_bytes(), Path::new("settings.json")).unwrap();
    assert_eq!(parsed.restorer_device, Device::Auto);
}

#[test]
fn unknown_restorer_device_is_refused() {
    let folder = tempfile::tempdir().unwrap();
    let bytes = settings::encode(&sample_settings(&folder.path().join("model.gguf"), true, Device::Auto)).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["restorerDevice"] = "tpu".into();
    assert!(settings::parse(value.to_string().as_bytes(), Path::new("settings.json")).is_err());
}

#[test]
fn draft_defaults_to_auto_and_copies_settings_restorer_device() {
    assert_eq!(Draft::default().restorer_device, Device::Auto);
    let folder = tempfile::tempdir().unwrap();
    let gguf = folder.path().join("model.gguf");
    for device in [Device::Auto, Device::Cpu, Device::Gpu] {
        let settings = sample_settings(&gguf, true, device);
        assert_eq!(settings.draft().restorer_device, device);
    }
}

#[test]
fn change_all_has_17_entries_each_isolated_by_contains() {
    assert_eq!(Change::ALL.len(), 17);
    for (i, &change) in Change::ALL.iter().enumerate() {
        let set = Changes::default().with(change);
        assert_eq!(set.count(), 1);
        for (j, &other) in Change::ALL.iter().enumerate() {
            assert_eq!(set.contains(other), i == j);
        }
    }
}

#[test]
fn changes_between_reports_restorer_device_even_when_restoration_is_off() {
    let folder = tempfile::tempdir().unwrap();
    let saved = sample_settings(&folder.path().join("model.gguf"), false, Device::Auto).draft();
    let mut draft = saved.clone();
    assert_eq!(Changes::between(Some(&saved), &draft).count(), 0);

    draft.restorer_device = Device::Gpu;
    let changes = Changes::between(Some(&saved), &draft);
    assert_eq!(changes, Changes::default().with(Change::RestorerDevice));
    assert_eq!(changes.count(), 1);
}

#[test]
fn cache_key_distinguishes_restorer_none_cpu_and_gpu() {
    let pipe = pipeline();
    let req = request();
    let base = Running { detector: Actual::Gpu, ocr: Actual::Cpu, restorer: None, translator: Some(Actual::Gpu) };

    let key_none_off = pipe.cache_key(&Arc::new(active(base, false)), &req).unwrap();
    let key_none_on = pipe.cache_key(&Arc::new(active(base, true)), &req).unwrap();
    let key_processor = pipe.cache_key(&Arc::new(active(Running { restorer: Some(Actual::Cpu), ..base }, true)), &req).unwrap();
    let key_card = pipe.cache_key(&Arc::new(active(Running { restorer: Some(Actual::Gpu), ..base }, true)), &req).unwrap();

    assert_ne!(key_none_off, key_processor);
    assert_ne!(key_none_off, key_card);
    assert_ne!(key_none_on, key_processor);
    assert_ne!(key_none_on, key_card);
    assert_ne!(key_processor, key_card);
}

#[test]
fn unknown_restorer_device_gives_no_cache_key() {
    let running = Running {
        detector: Actual::Gpu,
        ocr: Actual::Cpu,
        restorer: Some(Actual::Unknown),
        translator: Some(Actual::Gpu),
    };
    assert!(pipeline().cache_key(&Arc::new(active(running, true)), &request()).is_none());
}

#[test]
fn bundled_restorer_is_started_with_restorer_device_flag() {
    let folder = tempfile::tempdir().unwrap();
    let layout = Layout::new(folder.path().join("app"));
    let python = layout.python();
    std::fs::create_dir_all(python.parent().unwrap()).unwrap();
    std::fs::write(&python, b"").unwrap();
    let client = client();

    for (device, expected) in [(Device::Auto, "auto"), (Device::Cpu, "cpu"), (Device::Gpu, "gpu")] {
        let target = Target {
            settings: Settings {
                schema_version: SCHEMA_VERSION,
                translator: None,
                detector: Stage { model: Detector::PpOcrV6Small, device: Device::Auto },
                ocr: Stage { model: Ocr::NarR16, device: Device::Auto },
                restoration: true,
                restorer_device: device,
            },
            api: None,
        };
        let specs = Bundled { layout: layout.clone() }.specs(&target, &client).unwrap();
        let restorer = specs.iter().find(|spec| spec.id == WorkerId::Restorer).unwrap();
        assert!(
            restorer.args.windows(2).any(|pair| pair[0] == "--restorer-device" && pair[1] == expected),
            "missing --restorer-device {expected} in {:?}",
            restorer.args
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restorer_chosen_gpu_reporting_cpu_fails_with_no_gpu_and_stops_every_worker() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Restorer, vec!["--execution".into(), "cpu".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready) = supervisor(&fakes);
    let error = supervisor.start_checked(&fakes.target(true, Device::Gpu), &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, WorkerError::NoGpu { name: WorkerId::Restorer }), "{error:?}");
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    for (_, port) in &fakes.ports {
        assert!(!port_open(*port).await, "port {port} must be closed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restorer_chosen_gpu_reporting_nothing_fails_with_stage_gpu_unconfirmed_and_stops_every_worker() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Restorer, vec!["--execution-none".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready) = supervisor(&fakes);
    let error = supervisor.start_checked(&fakes.target(true, Device::Gpu), &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, WorkerError::StageGpuUnconfirmed { name: WorkerId::Restorer }), "{error:?}");
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    for (_, port) in &fakes.ports {
        assert!(!port_open(*port).await, "port {port} must be closed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restorer_chosen_gpu_reporting_gpu_succeeds_and_reports_some_gpu() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Restorer, vec!["--execution".into(), "dml".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _) = supervisor(&fakes);
    supervisor.start_checked(&fakes.target(true, Device::Gpu), &CancellationToken::new()).await.unwrap();
    assert_eq!(supervisor.running().unwrap().restorer, Some(Actual::Gpu));
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restorer_auto_accepts_cpu_and_reports_some_cpu() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Restorer, vec!["--execution".into(), "cpu".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _) = supervisor(&fakes);
    supervisor.start_checked(&fakes.target(true, Device::Auto), &CancellationToken::new()).await.unwrap();
    assert_eq!(supervisor.running().unwrap().restorer, Some(Actual::Cpu));
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoration_off_skips_restorer_check_and_reports_none() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, _) = supervisor(&fakes);
    supervisor.start_checked(&fakes.target(false, Device::Gpu), &CancellationToken::new()).await.unwrap();
    assert_eq!(supervisor.running().unwrap().restorer, None);
    assert!(!port_open(fakes.port(WorkerId::Restorer)).await);
    supervisor.stop().await.unwrap();
}
