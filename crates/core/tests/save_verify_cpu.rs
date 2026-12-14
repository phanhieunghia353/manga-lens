//! Integration test for Save rollback when Verify finds CPU on a GPU-requested OCR stage.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use manga_lens_core::api_key::KeyStatus;
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::identity::Actual;
use manga_lens_core::jobs::Generation;
use manga_lens_core::paths::Layout;
use manga_lens_core::projection;
use manga_lens_core::save::{self, Prepared, Recovery, Row, Runtime as _, Step, StepState, Target, Verify};
use manga_lens_core::settings::{Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions};
use manga_lens_core::workers::{Plan, SECRET_ENV, Spec, Supervisor, WorkerClient, WorkerError, WorkerId};
use tokio_util::sync::CancellationToken;

const FAKE: &str = env!("CARGO_BIN_EXE_manga-lens-fake-worker");

fn free_port() -> u16 {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Fakes {
    folder: tempfile::TempDir,
    gguf_path: PathBuf,
    gguf_stamp: Stamp,
    ports: Vec<(WorkerId, u16)>,
    execution_file: PathBuf,
}

impl Fakes {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let reader = folder.path().join("reader");
        std::fs::create_dir_all(&reader).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reader");
        for name in ["ctd-lock.json", "restorer-lock.json", "ocr-lock.json"] {
            std::fs::copy(source.join(name), reader.join(name)).unwrap();
        }

        let gguf_path = folder.path().join("model.gguf");
        std::fs::write(&gguf_path, b"GGUF-test-model-bytes").unwrap();
        let gguf_stamp = Stamp::of(&gguf_path).unwrap();
        let ports = [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator]
            .map(|id| (id, free_port()))
            .to_vec();
        let execution_file = folder.path().join("ocr-execution");
        Self { folder, gguf_path, gguf_stamp, ports, execution_file }
    }

    fn layout(&self) -> Layout {
        Layout::new(self.folder.path().to_path_buf())
    }

    fn previous_target(&self) -> Target {
        Target {
            settings: Settings {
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
                ocr: Stage { model: Ocr::MangaOcr, device: Device::Cpu },
                restoration: true,
            },
            api: None,
        }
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
            _ => (settings.detector.model.id(), settings.detector.device.id()),
        };
        args.extend(["--model".into(), model.into(), "--device".into(), device.into()]);
        if id == WorkerId::Ocr {
            args.extend(["--execution-file".into(), self.execution_file.display().to_string()]);
        }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_finds_cpu_and_save_restores_previous_config() {
    let fakes = Arc::new(Fakes::new());
    let layout = fakes.layout();
    let previous = fakes.previous_target();

    // Seed previous settings.json and projections; execution-file F starts absent (default cpu).
    let rendered = projection::render(&layout, &previous.settings).unwrap();
    projection::write(&layout, &rendered).unwrap();
    let previous_settings_bytes = std::fs::read(layout.settings()).unwrap();

    let ready = Arc::new(AtomicBool::new(false));
    let generation = Generation::default();
    let mut supervisor = Supervisor::new(FakePlan(Arc::clone(&fakes)), Arc::clone(&ready), generation).unwrap();
    let cancel = CancellationToken::new();
    supervisor.start(&previous, &cancel).await.unwrap();
    assert!(ready.load(Ordering::Acquire));

    let mut next_draft = save::draft_of(Some(&previous.settings), previous.api.as_ref());
    next_draft.ocr.device = Device::Gpu;
    let Prepared::Ready(plan) = save::prepare(
        save::Request {
            saved: Some(&previous),
            draft: &next_draft,
            key: None,
            consent: None,
            key_status: KeyStatus::Absent,
            api_unavailable: None,
            workers_ready: true,
            previous_stale: false,
        },
        &cancel,
    )
    .unwrap() else {
        panic!("expected Prepared::Ready");
    };

    let execution_file = fakes.execution_file.clone();
    let mut events: Vec<(Row, StepState)> = Vec::new();
    let outcome = save::apply(&layout, &plan, &mut supervisor, &cancel, |row, state| {
        if state == StepState::Active {
            match row {
                Row::Step(Step::Start) => {
                    std::fs::write(&execution_file, "gpu").unwrap();
                }
                Row::Step(Step::Verify(Verify::Ocr)) => {
                    std::fs::write(&execution_file, "cpu").unwrap();
                }
                Row::Restore(_) => {
                    let _ignored = std::fs::remove_file(&execution_file);
                }
                Row::Step(_) => {}
            }
        }
        events.push((row, state));
    })
    .await;

    let err = outcome.unwrap_err();
    assert_eq!(err.step, Step::Verify(Verify::Ocr));
    assert_eq!(err.recovery, Recovery::Restarted);

    assert!(
        events.iter().any(|(row, state)| {
            *row == Row::Step(Step::Verify(Verify::Ocr)) && matches!(state, StepState::Failed(_))
        }),
        "progress must record Verify(Ocr) failed: {events:?}"
    );
    assert!(
        events.iter().any(|(row, state)| matches!(row, Row::Restore(true)) && *state == StepState::Done),
        "progress must record Restore(true) done: {events:?}"
    );

    assert_eq!(std::fs::read(layout.settings()).unwrap(), previous_settings_bytes);
    assert!(ready.load(Ordering::Acquire), "previous config must be running again");
    assert_eq!(supervisor.running().unwrap().ocr, Actual::Cpu);

    let ocr_health = supervisor.process(WorkerId::Ocr).unwrap().health();
    assert_eq!(ocr_health["ready"], true);
    assert_eq!(ocr_health["ocr"]["requestedDevice"], "cpu");
    assert_eq!(ocr_health["ocr"]["execution"]["device"], "cpu");

    supervisor.stop().await.unwrap();
}
