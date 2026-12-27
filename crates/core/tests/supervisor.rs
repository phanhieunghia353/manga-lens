//! The worker supervisor against a stand-in worker (`tests/support/fake_worker.rs`):
//! real processes, real ports (loopback only), real job objects.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use manga_lens_core::api_config::{ApiConfig, ApiState, JsonFormat, STATE_VERSION};
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::jobs::Generation;
use manga_lens_core::save::{Runtime, Target, Verify};
use manga_lens_core::settings::{Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions};
use manga_lens_core::workers::{Plan, SECRET_ENV, SECRET_HEADER, Secret, Spec, Supervisor, WorkerClient, WorkerError, WorkerId, launch};
use tokio_util::sync::CancellationToken;

const FAKE: &str = env!("CARGO_BIN_EXE_manga-lens-fake-worker");

fn client() -> WorkerClient {
    WorkerClient::new(Secret::new(), Secret::new()).unwrap()
}

#[path = "support/ports.rs"]
mod ports;
use ports::{free_port, held_port};

async fn open(port: u16) -> bool {
    manga_lens_core::workers::port_open(port).await
}

/// Fake workers on free ports; `extra` adds arguments per worker.
struct Fakes {
    folder: tempfile::TempDir,
    gguf_path: PathBuf,
    gguf_stamp: Stamp,
    ports: Vec<(WorkerId, u16)>,
    extra: Vec<(WorkerId, Vec<String>)>,
    /// Report this detector regardless of the settings (a stale projection).
    stale_detector: Option<&'static str>,
}

impl Fakes {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let gguf_path = folder.path().join("model.gguf");
        std::fs::write(&gguf_path, b"GGUF-test-model-bytes").unwrap();
        let gguf_stamp = Stamp::of(&gguf_path).unwrap();
        let ports = [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator].map(|id| (id, free_port())).to_vec();
        Self { folder, gguf_path, gguf_stamp, ports, extra: Vec::new(), stale_detector: None }
    }

    fn settings(&self, detector: Detector) -> Target {
        let settings = Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(Translator {
                gguf: Gguf { path: self.gguf_path.clone(), sha256: "0".repeat(64), stamp: self.gguf_stamp, context_length: 8192 },
                options: TranslatorOptions::for_model(Device::Auto, 8192),
            }),
            detector: Stage { model: detector, device: Device::Cpu },
            ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
            restoration: true,
            restorer_device: Device::Auto,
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
            _ => (self.stale_detector.unwrap_or(settings.detector.model.id()), settings.detector.device.id()),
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

/// The plan handed to the supervisor; the test keeps its own handle on the fakes.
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

fn supervisor(fakes: &Arc<Fakes>) -> (Supervisor<FakePlan>, Arc<AtomicBool>, Generation) {
    let ready = Arc::new(AtomicBool::new(false));
    let generation = Generation::default();
    (Supervisor::new(FakePlan(Arc::clone(fakes)), Arc::clone(&ready), generation.clone()).unwrap(), ready, generation)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_every_worker_verifies_and_stops_them_all() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, ready, generation) = supervisor(&fakes);
    let settings = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();
    supervisor.start(&settings, &cancel).await.unwrap();
    assert!(ready.load(Ordering::Acquire));
    assert_eq!(generation.current(), 1);
    for stage in [Verify::Detector, Verify::Ocr, Verify::Translator] {
        supervisor.verify(stage, &settings, &cancel).await.unwrap();
    }
    supervisor.stop().await.unwrap();
    assert!(!ready.load(Ordering::Acquire));
    for (_, port) in &fakes.ports {
        assert!(!open(*port).await, "port {port} closed after stop");
    }
}

/// Jobs and the window share one record of lost GPUs; a new start tries every GPU again,
/// and a job of the run before cannot mark it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_gpu_is_known_everywhere_until_the_next_start() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, _, _) = supervisor(&fakes);
    let settings = fakes.settings(Detector::Ctd);
    supervisor.start(&settings, &CancellationToken::new()).await.unwrap();
    let of_the_job = supervisor.lost_gpu();
    of_the_job.mark(WorkerId::Ocr);
    assert!(supervisor.lost_gpu().lost(WorkerId::Ocr));
    supervisor.stop().await.unwrap();
    supervisor.start(&settings, &CancellationToken::new()).await.unwrap();
    assert_eq!(supervisor.lost_gpu().bits(), 0);
    of_the_job.mark(WorkerId::Detector);
    assert_eq!(supervisor.lost_gpu().bits(), 0);
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workers_refuse_requests_without_this_runs_secret() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, _, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    let port = fakes.port(WorkerId::Ocr);
    let http = manga_lens_core::tls::builder().unwrap().build().unwrap();
    let url = format!("http://127.0.0.1:{port}/recognize");
    assert_eq!(http.post(&url).send().await.unwrap().status(), 403, "no secret");
    assert_eq!(http.post(&url).header(SECRET_HEADER, "guess").send().await.unwrap().status(), 403, "wrong secret");
    let llama = format!("http://127.0.0.1:{}/v1/chat/completions", fakes.port(WorkerId::Translator));
    assert_eq!(http.post(&llama).bearer_auth("guess").send().await.unwrap().status(), 403, "wrong llama key");
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_projection_fails_the_detector_check() {
    let mut fakes = Fakes::new();
    fakes.stale_detector = Some("ppocrv6-small");
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let settings = fakes.settings(Detector::Ctd);
    supervisor.start(&settings, &CancellationToken::new()).await.unwrap();
    let error = supervisor.verify(Verify::Detector, &settings, &CancellationToken::new()).await.unwrap_err();
    assert!(error.0.get().contains("khác lựa chọn"), "{}", error.0.get());
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_dies_while_loading_stops_the_others_and_names_its_log() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Restorer, vec!["--ready-after-ms".into(), "60000".into(), "--exit-after-ms".into(), "300".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, generation) = supervisor(&fakes);
    let error = supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap_err();
    assert!(error.0.get().contains("Phục hồi nền dừng trong lúc nạp") && error.0.get().contains("restorer.log"), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert_eq!(generation.current(), 0);
    for id in [WorkerId::Detector, WorkerId::Ocr] {
        assert!(!open(fakes.port(id)).await, "{id:?} was stopped again");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_dies_while_loading_says_why() {
    let mut fakes = Fakes::new();
    let said = "Traceback (most recent call last):
ValueError: Manga OCR chưa có GPU tương thích trong bộ chạy này. Chọn CPU hoặc OCR khác.";
    fakes.extra.push((WorkerId::Ocr, vec!["--ready-after-ms".into(), "60000".into(), "--exit-after-ms".into(), "300".into(), "--exit-message".into(), said.into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let error = supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap_err();
    assert!(error.0.get().contains("không nạp được: Manga OCR chưa có GPU tương thích trong bộ chạy này. Chọn CPU hoặc OCR khác. Chi tiết trong"), "{}", error.0.get());
    assert!(error.0.get().contains("ocr.log"), "{}", error.0.get());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoration_that_did_not_load_is_not_ready() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Restorer, vec!["--restoration-failed".into()]));
    let fakes = Arc::new(fakes);
    let spec = fakes.spec(WorkerId::Restorer, &fakes.settings(Detector::Ctd), &client());
    let client = client();
    let spec = Spec { ready_timeout: Duration::from_secs(1), env: vec![(SECRET_ENV.into(), client.secret().expose().into())], ..spec };
    let error = launch(&spec, &client, &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, WorkerError::Timeout { .. }), "{error}");
    assert!(!open(spec.port).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_and_dropping_end_the_whole_process_tree() {
    let fakes = Arc::new(Fakes::new());
    let client = client();
    for drop_it in [false, true] {
        let grandchild = free_port();
        let mut spec = fakes.spec(WorkerId::Ocr, &fakes.settings(Detector::Ctd), &client);
        spec.args.extend(["--child-port".into(), grandchild.to_string().into()]);
        let process = launch(&spec, &client, &CancellationToken::new()).await.unwrap();
        let mut seen = false;
        for _ in 0..100 {
            if open(grandchild).await {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen, "the grandchild started");
        if drop_it {
            drop(process);
        } else {
            process.stop().await.unwrap();
        }
        let mut gone = false;
        for _ in 0..100 {
            if !open(grandchild).await {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "grandchild ended (drop: {drop_it})");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_held_by_another_program_is_never_taken_over() {
    let squatter = held_port();
    let fakes = Arc::new(Fakes::new());
    let client = client();
    let spec = Spec { port: squatter.local_addr().unwrap().port(), ..fakes.spec(WorkerId::Ocr, &fakes.settings(Detector::Ctd), &client) };
    let error = launch(&spec, &client, &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, WorkerError::PortBusy { .. }), "{error}");
    assert!(squatter.local_addr().is_ok(), "the other program keeps its port");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listener_without_the_proof_never_gets_the_secret() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Ocr, vec!["--no-proof".into()]));
    let fakes = Arc::new(fakes);
    let client = client();
    let spec = fakes.spec(WorkerId::Ocr, &fakes.settings(Detector::Ctd), &client);
    let error = launch(&spec, &client, &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, WorkerError::Impostor { .. }), "{error}");
    assert!(!open(spec.port).await, "the started process was killed again");
}

/// llama-server cannot prove the secret; Windows tells which process holds the
/// port. That is checked before the first request, which carries llama's key:
/// the other process never receives it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_served_by_another_process_is_refused_even_without_a_proof_check() {
    let mut fakes = Fakes::new();
    let record = fakes.folder.path().join("authorization-seen.txt");
    fakes.extra.push((WorkerId::Translator, vec!["--serve-in-child".into(), "--record-auth".into(), record.display().to_string()]));
    let fakes = Arc::new(fakes);
    let client = client();
    let spec = fakes.spec(WorkerId::Translator, &fakes.settings(Detector::Ctd), &client);
    let error = launch(&spec, &client, &CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, WorkerError::Impostor { .. }), "{error}");
    assert!(!open(spec.port).await, "the whole tree was killed again");
    assert!(!record.exists(), "the impostor received a request with the key: {:?}", std::fs::read_to_string(&record));
}

/// `health` checks the owner itself, not only `launch` before it: a port
/// registered to another process, or not registered at all (workers stopping or
/// restarting), gets no connection, so neither llama's key nor anything else.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_sends_nothing_to_a_port_it_cannot_vouch_for() {
    let listener = held_port();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let client = client();
    for registered in [Some(std::process::id().wrapping_add(1)), None] {
        if let Some(pid) = registered {
            client.register(port, pid);
        } else {
            client.unregister(port);
        }
        for worker in [WorkerId::Translator, WorkerId::Ocr] {
            let error = client.health(worker, port).await.unwrap_err();
            let expected = if registered.is_some() { matches!(error, manga_lens_core::workers::HttpError::Unproven) } else { matches!(error, manga_lens_core::workers::HttpError::NotRunning) };
            assert!(expected, "{worker:?} {registered:?}: {error}");
        }
    }
    assert!(matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock), "a connection reached the listener");
    // The control: the same port registered to this process is asked.
    client.register(port, std::process::id());
    let asked = tokio::spawn(async move { drop(client.health(WorkerId::Ocr, port).await) });
    let mut reached = false;
    for _ in 0..100 {
        if listener.accept().is_ok() {
            reached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    asked.abort();
    assert!(reached, "the control request never arrived");
}

/// The control for the test above: the same recorder on the real listener does
/// see the key, so "no file" there means "no key", not a broken recorder.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_recorder_sees_the_key_on_the_real_worker() {
    let mut fakes = Fakes::new();
    let record = fakes.folder.path().join("authorization-seen.txt");
    fakes.extra.push((WorkerId::Translator, vec!["--record-auth".into(), record.display().to_string()]));
    let fakes = Arc::new(fakes);
    let client = client();
    let spec = fakes.spec(WorkerId::Translator, &fakes.settings(Detector::Ctd), &client);
    let process = launch(&spec, &client, &CancellationToken::new()).await.unwrap();
    assert!(std::fs::read_to_string(&record).unwrap().starts_with("GET /health"));
    drop(process);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_dies_after_start_marks_the_runtime_not_ready() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("ocr-exit");
    fakes.extra.push((WorkerId::Ocr, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(ready.load(Ordering::Acquire));
    std::fs::write(&trigger, b"").unwrap();
    let mut dead = None;
    for _ in 0..100 {
        dead = supervisor.exited();
        if dead.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(dead, Some(WorkerId::Ocr));
    assert!(!ready.load(Ordering::Acquire));
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spec_debug_output_hides_the_secret() {
    let fakes = Arc::new(Fakes::new());
    let client = client();
    let spec = fakes.spec(WorkerId::Ocr, &fakes.settings(Detector::Ctd), &client);
    let shown = format!("{spec:?}");
    assert!(shown.contains(SECRET_ENV) && !shown.contains(client.secret().expose()), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_while_loading_kills_the_worker() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Ocr, vec!["--ready-after-ms".into(), "60000".into()]));
    let fakes = Arc::new(fakes);
    let client = client();
    let spec = fakes.spec(WorkerId::Ocr, &fakes.settings(Detector::Ctd), &client);
    let spec = Spec { env: vec![(SECRET_ENV.into(), client.secret().expose().into())], ..spec };
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        trigger.cancel();
    });
    let error = launch(&spec, &client, &cancel).await.unwrap_err();
    assert!(matches!(error, WorkerError::Cancelled), "{error}");
    assert!(!open(spec.port).await);
}

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use manga_lens_core::workers::Load;
use tokio::time::Instant;

type LoadLog = Arc<Mutex<Vec<(WorkerId, Load)>>>;

fn reached_ready(log: &LoadLog, id: WorkerId) -> bool {
    log.lock().unwrap().iter().any(|(worker, load)| *worker == id && *load == Load::Ready)
}

fn attach_observer<P: Plan>(supervisor: &mut Supervisor<P>) -> LoadLog {
    let log: LoadLog = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    supervisor.observe(Box::new(move |id, load| {
        sink.lock().unwrap().push((id, load));
    }));
    log
}

fn failed_events(log: &LoadLog) -> Vec<WorkerId> {
    log.lock()
        .unwrap()
        .iter()
        .filter_map(|(id, load)| (*load == Load::Failed).then_some(*id))
        .collect()
}

struct DynamicPlan {
    fakes: Arc<Fakes>,
    launches: Vec<Vec<(WorkerId, Vec<String>)>>,
    count: AtomicUsize,
}

impl DynamicPlan {
    fn new(fakes: Arc<Fakes>, launches: Vec<Vec<(WorkerId, Vec<String>)>>) -> Self {
        Self { fakes, launches, count: AtomicUsize::new(0) }
    }
}

impl Plan for DynamicPlan {
    fn specs(&self, target: &Target, client: &WorkerClient) -> Result<Vec<Spec>, WorkerError> {
        let index = self.count.fetch_add(1, Ordering::SeqCst);
        let extra = self.launches.get(index).map_or(&[][..], Vec::as_slice);
        let mut ids = vec![WorkerId::Detector, WorkerId::Ocr];
        if target.settings.restoration {
            ids.push(WorkerId::Restorer);
        }
        if target.local().is_some() {
            ids.push(WorkerId::Translator);
        }
        Ok(ids
            .into_iter()
            .map(|id| {
                let mut spec = self.fakes.spec(id, target, client);
                for (worker, more) in extra {
                    if *worker == id {
                        spec.args.extend(more.iter().map(OsString::from));
                    }
                }
                spec
            })
            .collect())
    }
}

async fn wait_for_port_state(port: u16, expected_open: bool, timeout: Duration, context: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if open(port).await == expected_open {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "port {port} did not become {} within {timeout:?} ({context})",
            if expected_open { "open" } else { "closed" }
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn poll_exited<P: Plan>(supervisor: &mut Supervisor<P>, timeout: Duration, context: &str) -> WorkerId {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(id) = supervisor.exited() {
            return id;
        }
        assert!(Instant::now() < deadline, "supervisor.exited() returned None for {timeout:?} ({context})");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Every dead worker reported, in the order reported. A closed port does not
/// mean the process has ended yet, so this waits for the reports themselves.
async fn poll_all_exited<P: Plan>(supervisor: &mut Supervisor<P>, count: usize, timeout: Duration, context: &str) -> Vec<WorkerId> {
    let deadline = Instant::now() + timeout;
    let mut reported = Vec::new();
    while reported.len() < count {
        if let Some(id) = supervisor.exited() {
            reported.push(id);
        } else {
            assert!(Instant::now() < deadline, "only {reported:?} reported within {timeout:?} ({context})");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    reported
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_single_death_is_reported_once() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("ocr-exit");
    fakes.extra.push((WorkerId::Ocr, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let log = attach_observer(&mut supervisor);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    std::fs::write(&trigger, b"").unwrap();

    let first = poll_exited(&mut supervisor, Duration::from_secs(5), "waiting for Ocr exit").await;
    assert_eq!(first, WorkerId::Ocr);
    // Nothing goes to a dead worker's port any more, whatever binds it next.
    let err = supervisor.client().health(WorkerId::Ocr, fakes.port(WorkerId::Ocr)).await.unwrap_err();
    assert!(matches!(err, manga_lens_core::workers::HttpError::NotRunning), "the dead worker's port must be unregistered at once: {err:?}");

    for call in 1..=4 {
        assert_eq!(supervisor.exited(), None, "immediate follow-up call {call} must be None");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(supervisor.exited(), None, "call after 100 ms must be None");

    assert_eq!(failed_events(&log), vec![WorkerId::Ocr]);
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    supervisor.stop().await.unwrap();
    // The status strip shows the dead worker as off once everything is stopped.
    let last = log.lock().unwrap().iter().rev().find(|(id, _)| *id == WorkerId::Ocr).map(|(_, load)| *load);
    assert_eq!(last, Some(Load::Off));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_deaths_of_two_workers_are_each_reported_once() {
    let mut fakes = Fakes::new();
    let detector_trigger = fakes.folder.path().join("detector-exit");
    let translator_trigger = fakes.folder.path().join("translator-exit");
    fakes.extra.push((WorkerId::Detector, vec!["--exit-when-file".into(), detector_trigger.display().to_string()]));
    fakes.extra.push((WorkerId::Translator, vec!["--exit-when-file".into(), translator_trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let log = attach_observer(&mut supervisor);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    std::fs::write(&detector_trigger, b"").unwrap();

    let first = poll_exited(&mut supervisor, Duration::from_secs(5), "waiting for Detector exit").await;
    assert_eq!(first, WorkerId::Detector);
    assert_eq!(supervisor.exited(), None, "Detector must not be reported twice");

    std::fs::write(&translator_trigger, b"").unwrap();
    let second = poll_exited(&mut supervisor, Duration::from_secs(10), "waiting for Translator exit").await;
    assert_eq!(second, WorkerId::Translator);
    for call in 1..=3 {
        assert_eq!(supervisor.exited(), None, "trailing call {call} must be None");
    }

    assert_eq!(failed_events(&log), vec![WorkerId::Detector, WorkerId::Translator]);
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_deaths_before_polling_report_each_dead_worker_once() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("exit-both");
    fakes.extra.push((WorkerId::Ocr, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    fakes.extra.push((WorkerId::Restorer, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let log = attach_observer(&mut supervisor);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    std::fs::write(&trigger, b"").unwrap();

    // Both ports close only when their process ends (the fake exits without
    // dropping its listener, so Windows closes it while tearing the process
    // down); one second is far more than that teardown takes, so both are
    // dead before the first poll, and the first two calls must report them.
    // The test cannot see the process handles themselves: the supervisor owns
    // them, and listing processes does not show one that ended while a handle
    // to it is still open.
    wait_for_port_state(fakes.port(WorkerId::Ocr), false, Duration::from_secs(5), "Ocr exit").await;
    wait_for_port_state(fakes.port(WorkerId::Restorer), false, Duration::from_secs(5), "Restorer exit").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let reported = [supervisor.exited(), supervisor.exited()];
    assert!(reported.iter().all(Option::is_some), "the first two calls report both dead workers: {reported:?}");
    let reported: Vec<WorkerId> = reported.into_iter().flatten().collect();
    assert_eq!(supervisor.exited(), None, "third call must be None");
    assert_eq!(supervisor.exited(), None, "fourth call must be None");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(supervisor.exited(), None, "call after 100 ms must be None");

    let reported: HashSet<WorkerId> = reported.into_iter().collect();
    assert_eq!(reported, HashSet::from([WorkerId::Ocr, WorkerId::Restorer]));

    let failed = failed_events(&log);
    assert_eq!(failed.len(), 2);
    assert_eq!(failed.into_iter().collect::<HashSet<_>>(), HashSet::from([WorkerId::Ocr, WorkerId::Restorer]));
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_four_workers_dying_are_reported_once_and_stop_unregisters_ports() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("exit-all");
    for id in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        fakes.extra.push((id, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    }
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    std::fs::write(&trigger, b"").unwrap();

    let reported = poll_all_exited(&mut supervisor, 4, Duration::from_secs(5), "all four exit").await;
    assert_eq!(supervisor.exited(), None, "call 5 must be None");
    assert_eq!(supervisor.exited(), None, "call 6 must be None");

    let expected = HashSet::from([WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator]);
    assert_eq!(reported.into_iter().collect::<HashSet<_>>(), expected);
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());

    let client = supervisor.client();
    tokio::time::timeout(Duration::from_secs(10), supervisor.stop())
        .await
        .expect("stop() must not hang")
        .unwrap();

    for (id, port) in &fakes.ports {
        let err = client.health(*id, *port).await.unwrap_err();
        assert!(matches!(err, manga_lens_core::workers::HttpError::NotRunning), "{id:?} port {port} must be unregistered: {err:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_death_cleans_up_grandchild_tree_and_port_registration() {
    let grandchild = free_port();
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("ocr-exit");
    fakes.extra.push((
        WorkerId::Ocr,
        vec!["--exit-when-file".into(), trigger.display().to_string(), "--child-port".into(), grandchild.to_string()],
    ));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();

    wait_for_port_state(grandchild, true, Duration::from_secs(5), "grandchild start").await;
    std::fs::write(&trigger, b"").unwrap();
    let dead = poll_exited(&mut supervisor, Duration::from_secs(5), "waiting for Ocr exit").await;
    assert_eq!(dead, WorkerId::Ocr);
    assert_eq!(supervisor.exited(), None, "second exited() must be None");

    let client = supervisor.client();
    supervisor.stop().await.unwrap();

    wait_for_port_state(grandchild, false, Duration::from_secs(5), "grandchild cleaned up").await;
    for (id, port) in &fakes.ports {
        assert!(!open(*port).await, "{id:?} port {port} must be closed");
    }

    let ocr_port = fakes.port(WorkerId::Ocr);
    let _squatter = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, ocr_port))).unwrap();
    let err = client.health(WorkerId::Ocr, ocr_port).await.unwrap_err();
    assert!(matches!(err, manga_lens_core::workers::HttpError::NotRunning), "Ocr port must be unregistered even if rebound: {err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_death_cleans_up_and_reports_a_second_crash() {
    let grandchild = free_port();
    let fakes = Arc::new(Fakes::new());
    let trigger1 = fakes.folder.path().join("ocr-exit-1");
    let trigger2 = fakes.folder.path().join("ocr-exit-2");
    let plan = DynamicPlan::new(
        Arc::clone(&fakes),
        vec![
            vec![(
                WorkerId::Ocr,
                vec!["--exit-when-file".into(), trigger1.display().to_string(), "--child-port".into(), grandchild.to_string()],
            )],
            vec![(WorkerId::Ocr, vec!["--exit-when-file".into(), trigger2.display().to_string()])],
            vec![],
        ],
    );
    let ready = Arc::new(AtomicBool::new(false));
    let generation = Generation::default();
    let mut supervisor = Supervisor::new(plan, Arc::clone(&ready), generation.clone()).unwrap();
    let log = attach_observer(&mut supervisor);
    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();

    // Launch 1: crashes with a grandchild.
    supervisor.start(&target, &cancel).await.unwrap();
    assert_eq!(generation.current(), 1);
    assert!(ready.load(Ordering::Acquire));
    wait_for_port_state(grandchild, true, Duration::from_secs(5), "launch 1 grandchild start").await;
    std::fs::write(&trigger1, b"").unwrap();
    assert_eq!(poll_exited(&mut supervisor, Duration::from_secs(5), "launch 1 crash").await, WorkerId::Ocr);
    assert_eq!(supervisor.exited(), None, "launch 1 crash must be reported once");

    // Launch 2: restart without calling stop() first; crashes again.
    supervisor.start(&target, &cancel).await.unwrap();
    wait_for_port_state(grandchild, false, Duration::from_secs(5), "launch 1 grandchild closed on restart").await;
    assert_eq!(generation.current(), 2);
    assert!(ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_some());
    assert_eq!(supervisor.exited(), None, "freshly restarted supervisor must have no exited worker");

    std::fs::write(&trigger2, b"").unwrap();
    assert_eq!(poll_exited(&mut supervisor, Duration::from_secs(10), "launch 2 crash").await, WorkerId::Ocr);
    assert_eq!(supervisor.exited(), None, "launch 2 crash must be reported once");
    assert_eq!(failed_events(&log), vec![WorkerId::Ocr, WorkerId::Ocr]);

    // Launch 3: healthy restart and clean stop.
    supervisor.start(&target, &cancel).await.unwrap();
    assert_eq!(generation.current(), 3);
    assert!(ready.load(Ordering::Acquire));
    assert_eq!(supervisor.exited(), None);
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exited_is_none_before_start_and_after_stop() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, _, _) = supervisor(&fakes);
    let log = attach_observer(&mut supervisor);

    assert_eq!(supervisor.exited(), None);
    assert_eq!(failed_events(&log), Vec::<WorkerId>::new());

    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    supervisor.stop().await.unwrap();

    assert_eq!(supervisor.exited(), None);
    assert_eq!(failed_events(&log), Vec::<WorkerId>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unobserved_death_before_restart_cleans_up_grandchild_and_resets_exited() {
    let grandchild = free_port();
    let fakes = Arc::new(Fakes::new());
    let trigger = fakes.folder.path().join("ocr-exit");
    let plan = DynamicPlan::new(
        Arc::clone(&fakes),
        vec![
            vec![(
                WorkerId::Ocr,
                vec!["--exit-when-file".into(), trigger.display().to_string(), "--child-port".into(), grandchild.to_string()],
            )],
            vec![],
        ],
    );
    let ready = Arc::new(AtomicBool::new(false));
    let mut supervisor = Supervisor::new(plan, Arc::clone(&ready), Generation::default()).unwrap();
    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();

    supervisor.start(&target, &cancel).await.unwrap();
    wait_for_port_state(grandchild, true, Duration::from_secs(5), "grandchild start").await;
    std::fs::write(&trigger, b"").unwrap();
    wait_for_port_state(fakes.port(WorkerId::Ocr), false, Duration::from_secs(5), "Ocr exit").await;

    // Do not call exited() before restarting.
    supervisor.start(&target, &cancel).await.unwrap();
    wait_for_port_state(grandchild, false, Duration::from_secs(5), "grandchild closed on restart").await;
    assert!(ready.load(Ordering::Acquire));
    assert_eq!(supervisor.exited(), None);
    supervisor.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn death_while_loading_leaves_no_exited_worker_after_start_fails() {
    let mut fakes = Fakes::new();
    fakes.extra.push((
        WorkerId::Restorer,
        vec!["--ready-after-ms".into(), "60000".into(), "--exit-after-ms".into(), "300".into()],
    ));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);

    let err = supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap_err();
    assert!(err.0.get().contains("restorer.log"), "{err}");
    assert_eq!(supervisor.exited(), None);
}

fn api_target(fakes: &Fakes, detector: Detector) -> Target {
    let mut target = fakes.settings(detector);
    target.settings.translator = None;
    let config_id = "0".repeat(32);
    target.api = Some(ApiState {
        schema_version: STATE_VERSION,
        enabled: true,
        consented_config_id: Some(config_id.clone()),
        connection: ApiConfig {
            url: "https://api.openai.com/v1/chat/completions".into(),
            model: "gpt-4o-mini".into(),
            format: JsonFormat::Text,
            max_tokens: 2048,
            temperature: None,
            daily_cap: None,
            config_id,
        },
    });
    target
}

async fn assert_all_ports_closed(fakes: &Fakes, context: &str) {
    for (id, port) in &fakes.ports {
        wait_for_port_state(*port, false, Duration::from_secs(5), &format!("{context}: {id:?}")).await;
    }
}

fn is_loading(log: &LoadLog, id: WorkerId) -> bool {
    log.lock().unwrap().iter().any(|(worker, load)| *worker == id && *load == Load::Loading)
}

fn last_load(log: &LoadLog, id: WorkerId) -> Option<Load> {
    log.lock().unwrap().iter().rev().find(|(worker, _)| *worker == id).map(|(_, load)| *load)
}

async fn trigger_exit_when_loading(log: &LoadLog, slow_worker: WorkerId, trigger: &std::path::Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if is_loading(log, slow_worker) {
            std::fs::write(trigger, b"").unwrap();
            return;
        }
        assert!(Instant::now() < deadline, "{slow_worker:?} did not emit Load::Loading within {timeout:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// start_all checks earlier workers while later ones load, failing promptly when Detector dies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detector_dying_while_translator_loads_fails_start_promptly() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("detector-exit");
    fakes.extra.push((
        WorkerId::Detector,
        vec![
            "--exit-when-file".into(),
            trigger.display().to_string(),
            "--exit-message".into(),
            "RuntimeError: detector oom".into(),
        ],
    ));
    fakes.extra.push((WorkerId::Translator, vec!["--ready-after-ms".into(), "4000".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, generation) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let gen_before = generation.current();

    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let (result, ()) = tokio::join!(
        supervisor.start(&target, &cancel),
        trigger_exit_when_loading(&loads, WorkerId::Translator, &trigger, Duration::from_secs(10)),
    );
    let error = result.unwrap_err();
    let elapsed = started.elapsed();
    // Precondition: the dying worker was ready before it died; otherwise this run tests a death while loading (already handled today).
    assert!(reached_ready(&loads, WorkerId::Detector), "Detector died before it became ready: the machine was too slow for this test");

    assert!(error.0.get().contains(&WorkerId::Detector.name()), "{}", error.0.get());
    assert!(error.0.get().contains("detector oom"), "{}", error.0.get());
    assert!(error.0.get().contains("detector.log"), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    assert_eq!(generation.current(), gen_before);
    assert_eq!(supervisor.exited(), None);
    assert_all_ports_closed(&fakes, "detector_dying_while_translator_loads").await;
    // fail_exited notifies Load::Failed after stop_all so Load::Off never overwrites Failed.
    assert_eq!(last_load(&loads, WorkerId::Detector), Some(Load::Failed));
    // The start was abandoned while the slow worker was still loading, whatever the machine speed.
    assert!(!reached_ready(&loads, WorkerId::Translator), "Translator became ready: the start waited for it instead of stopping at the death ({elapsed:?})");
}

// start_all fails promptly when Restorer exits while Translator loads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restorer_dying_while_translator_loads_fails_start_promptly() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("restorer-exit");
    fakes.extra.push((
        WorkerId::Restorer,
        vec![
            "--exit-when-file".into(),
            trigger.display().to_string(),
            "--exit-message".into(),
            "RuntimeError: restorer oom".into(),
        ],
    ));
    fakes.extra.push((WorkerId::Translator, vec!["--ready-after-ms".into(), "4000".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, generation) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let gen_before = generation.current();

    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let (result, ()) = tokio::join!(
        supervisor.start(&target, &cancel),
        trigger_exit_when_loading(&loads, WorkerId::Translator, &trigger, Duration::from_secs(10)),
    );
    let error = result.unwrap_err();
    let elapsed = started.elapsed();
    // Precondition: the dying worker was ready before it died; otherwise this run tests a death while loading (already handled today).
    assert!(reached_ready(&loads, WorkerId::Restorer), "Restorer died before it became ready: the machine was too slow for this test");

    assert!(error.0.get().contains(&WorkerId::Restorer.name()), "{}", error.0.get());
    assert!(error.0.get().contains("restorer oom"), "{}", error.0.get());
    assert!(error.0.get().contains("restorer.log"), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    assert_eq!(generation.current(), gen_before);
    assert_eq!(supervisor.exited(), None);
    assert_all_ports_closed(&fakes, "restorer_dying_while_translator_loads").await;
    // fail_exited notifies Load::Failed after stop_all so Load::Off never overwrites Failed.
    assert_eq!(last_load(&loads, WorkerId::Restorer), Some(Load::Failed));
    // The start was abandoned while the slow worker was still loading, whatever the machine speed.
    assert!(!reached_ready(&loads, WorkerId::Translator), "Translator became ready: the start waited for it instead of stopping at the death ({elapsed:?})");
}

// In API mode start_all also fails promptly when Detector dies while Restorer loads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_mode_detector_dying_while_restorer_loads_fails_start() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("detector-exit");
    fakes.extra.push((WorkerId::Detector, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    fakes.extra.push((WorkerId::Restorer, vec!["--ready-after-ms".into(), "4000".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, generation) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let gen_before = generation.current();

    let target = api_target(&fakes, Detector::Ctd);
    assert!(target.api_mode());
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let (result, ()) = tokio::join!(
        supervisor.start(&target, &cancel),
        trigger_exit_when_loading(&loads, WorkerId::Restorer, &trigger, Duration::from_secs(10)),
    );
    let error = result.unwrap_err();
    let elapsed = started.elapsed();
    // Precondition: the dying worker was ready before it died; otherwise this run tests a death while loading (already handled today).
    assert!(reached_ready(&loads, WorkerId::Detector), "Detector died before it became ready: the machine was too slow for this test");

    assert!(error.0.get().contains(&WorkerId::Detector.name()), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    assert_eq!(generation.current(), gen_before);
    assert_eq!(supervisor.exited(), None);
    assert_all_ports_closed(&fakes, "api_mode_detector_dying_while_restorer_loads").await;
    // fail_exited notifies Load::Failed after stop_all so Load::Off never overwrites Failed.
    assert_eq!(last_load(&loads, WorkerId::Detector), Some(Load::Failed));
    // The start was abandoned while the slow worker was still loading, whatever the machine speed.
    assert!(!reached_ready(&loads, WorkerId::Restorer), "Restorer became ready: the start waited for it instead of stopping at the death ({elapsed:?})");
}

// start_all fails naming Detector when all three earlier workers die while Translator loads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_earlier_workers_dying_while_translator_loads_fails_naming_detector() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("exit-all");
    for id in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
        fakes.extra.push((id, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    }
    fakes.extra.push((WorkerId::Translator, vec!["--ready-after-ms".into(), "4000".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, generation) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let gen_before = generation.current();

    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let (result, ()) = tokio::join!(
        supervisor.start(&target, &cancel),
        trigger_exit_when_loading(&loads, WorkerId::Translator, &trigger, Duration::from_secs(10)),
    );
    let error = result.unwrap_err();
    let elapsed = started.elapsed();
    // Precondition: the dying worker was ready before it died; otherwise this run tests a death while loading (already handled today).
    assert!(reached_ready(&loads, WorkerId::Detector), "Detector died before it became ready: the machine was too slow for this test");

    assert!(error.0.get().contains(&WorkerId::Detector.name()), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    assert_eq!(generation.current(), gen_before);
    assert_eq!(supervisor.exited(), None);
    assert_all_ports_closed(&fakes, "all_earlier_workers_dying_while_translator_loads").await;
    // The start was abandoned while the slow worker was still loading, whatever the machine speed.
    assert!(!reached_ready(&loads, WorkerId::Translator), "Translator became ready: the start waited for it instead of stopping at the death ({elapsed:?})");
}

// Control for check_alive: stays Ok(()) when all workers are alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_alive_succeeds_when_all_workers_are_running() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, ready, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(ready.load(Ordering::Acquire));

    supervisor.check_alive().await.unwrap();

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "check_alive_succeeds").await;
}

// Runtime::check_alive checks whether Restorer exited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_alive_fails_naming_restorer_after_it_dies() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("restorer-exit");
    fakes.extra.push((WorkerId::Restorer, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(ready.load(Ordering::Acquire));
    std::fs::write(&trigger, b"").unwrap();

    wait_for_port_state(fakes.port(WorkerId::Restorer), false, Duration::from_secs(5), "restorer exit").await;
    let error = supervisor.check_alive().await.unwrap_err();
    assert!(error.0.get().contains(&WorkerId::Restorer.name()), "{error}");

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "check_alive_restorer_dies").await;
}

// Runtime::check_alive checks whether Translator exited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_alive_fails_naming_translator_after_it_dies() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("translator-exit");
    fakes.extra.push((WorkerId::Translator, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(ready.load(Ordering::Acquire));
    std::fs::write(&trigger, b"").unwrap();

    wait_for_port_state(fakes.port(WorkerId::Translator), false, Duration::from_secs(5), "translator exit").await;
    let error = supervisor.check_alive().await.unwrap_err();
    assert!(error.0.get().contains(&WorkerId::Translator.name()), "{error}");

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "check_alive_translator_dies").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn has_workers_tracks_owned_processes_across_start_death_and_stop() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("ocr-exit");
    fakes.extra.push((WorkerId::Ocr, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);

    assert!(!supervisor.has_workers(), "has_workers must be false before start");

    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(supervisor.has_workers(), "has_workers must be true after a healthy start");

    std::fs::write(&trigger, b"").unwrap();
    let dead = poll_exited(&mut supervisor, Duration::from_secs(5), "has_workers: waiting for Ocr exit").await;
    assert_eq!(dead, WorkerId::Ocr);
    assert!(supervisor.running().is_none(), "running must be None after worker death");
    assert!(supervisor.has_workers(), "has_workers must remain true after worker death and exited() report");

    supervisor.stop().await.unwrap();
    assert!(!supervisor.has_workers(), "has_workers must be false after stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn has_workers_remains_true_when_every_worker_dies_until_stop() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("exit-all");
    for id in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        fakes.extra.push((id, vec!["--exit-when-file".into(), trigger.display().to_string()]));
    }
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);

    assert!(!supervisor.has_workers(), "has_workers must be false before start");

    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(supervisor.has_workers(), "has_workers must be true after a healthy start");

    std::fs::write(&trigger, b"").unwrap();
    let reported = poll_all_exited(&mut supervisor, 4, Duration::from_secs(5), "has_workers: all four exit").await;
    let expected = HashSet::from([WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator]);
    assert_eq!(reported.into_iter().collect::<HashSet<_>>(), expected);
    assert_eq!(supervisor.exited(), None, "no duplicate exited() report after all four died");
    assert!(supervisor.running().is_none(), "running must be None after worker deaths");
    assert!(supervisor.has_workers(), "has_workers must remain true after every worker dies until stop");

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "has_workers_all_died").await;
    assert!(!supervisor.has_workers(), "has_workers must be false after stop");
}

async fn wait_for_loading(log: &LoadLog, worker: WorkerId, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if is_loading(log, worker) {
            return;
        }
        assert!(Instant::now() < deadline, "{worker:?} did not emit Load::Loading within {timeout:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gguf_changed_before_start_launches_no_worker() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();

    std::fs::write(&fakes.gguf_path, b"GGUF-changed-before-start-different-length").unwrap();
    let result = supervisor.start_checked(&target, &cancel).await;

    assert!(matches!(result, Err(WorkerError::StaleGguf)), "expected StaleGguf, got {result:?}");
    for id in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        assert!(!is_loading(&loads, id), "{id:?} must not reach Loading when GGUF is already stale");
    }
    assert_all_ports_closed(&fakes, "gguf_changed_before_start_launches_no_worker").await;
    assert!(!ready.load(Ordering::Acquire), "ready must stay false");
    assert!(supervisor.running().is_none(), "running must stay None");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gguf_replaced_while_earlier_worker_loads_refuses_to_start_translator() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("detector-ready");
    fakes.extra.push((WorkerId::Detector, vec!["--ready-when-file".into(), trigger.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();

    let (result, ()) = tokio::join!(
        supervisor.start_checked(&target, &cancel),
        async {
            wait_for_loading(&loads, WorkerId::Detector, Duration::from_secs(5)).await;
            std::fs::write(&fakes.gguf_path, b"GGUF-replaced-while-detector-loads-longer-bytes").unwrap();
            std::fs::write(&trigger, b"").unwrap();
        }
    );

    assert!(matches!(result, Err(WorkerError::StaleGguf)), "expected StaleGguf, got {result:?}");
    assert!(!is_loading(&loads, WorkerId::Translator), "Translator must never reach Loading");
    assert!(!open(fakes.port(WorkerId::Translator)).await, "Translator port must never open");
    assert_all_ports_closed(&fakes, "gguf_replaced_while_earlier_worker_loads").await;
    assert!(!ready.load(Ordering::Acquire), "ready must stay false");
    assert!(supervisor.running().is_none(), "running must stay None");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn translator_can_read_pinned_gguf_while_external_replacement_is_blocked() {
    let mut fakes = Fakes::new();
    let trigger = fakes.folder.path().join("translator-ready");
    let model_read = fakes.folder.path().join("translator-read-model");
    fakes.extra.push((
        WorkerId::Translator,
        vec![
            "--read-model".into(),
            fakes.gguf_path.display().to_string(),
            "--model-read-file".into(),
            model_read.display().to_string(),
            "--ready-when-file".into(),
            trigger.display().to_string(),
        ],
    ));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();
    let other_path = fakes.folder.path().join("replacement.gguf");
    std::fs::write(&other_path, b"GGUF-replacement-bytes-that-must-not-replace").unwrap();

    let (result, (write_attempt, rename_attempt)) = tokio::join!(
        supervisor.start_checked(&target, &cancel),
        async {
            wait_for_loading(&loads, WorkerId::Translator, Duration::from_secs(5)).await;
            // The child has read the model and closed it: only the supervisor's
            // pin can still block a replacement while the load is not ready yet.
            tokio::time::timeout(Duration::from_secs(10), async {
                while !model_read.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let write_attempt = std::fs::OpenOptions::new().write(true).open(&fakes.gguf_path);
            let rename_attempt = std::fs::rename(&other_path, &fakes.gguf_path);
            std::fs::write(&trigger, b"").unwrap();
            (write_attempt, rename_attempt)
        }
    );

    assert!(write_attempt.is_err(), "external write-open must be blocked while Translator loads");
    assert!(rename_attempt.is_err(), "external rename over GGUF must be blocked while Translator loads");
    result.unwrap();
    assert!(ready.load(Ordering::Acquire), "Translator must finish loading the original GGUF");
    assert_eq!(std::fs::read(&fakes.gguf_path).unwrap(), b"GGUF-test-model-bytes");

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "translator_can_read_pinned_gguf").await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gguf_held_open_for_writing_is_retryable_not_stale() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let target = fakes.settings(Detector::Ctd);
    let cancel = CancellationToken::new();

    let write_handle = std::fs::OpenOptions::new().write(true).open(&fakes.gguf_path).unwrap();
    let result = supervisor.start_checked(&target, &cancel).await;
    assert!(matches!(result, Err(WorkerError::GgufBusy)), "expected GgufBusy, got {result:?}");
    assert!(!ready.load(Ordering::Acquire), "ready must stay false");
    assert!(supervisor.running().is_none(), "running must stay None");
    assert!(!supervisor.has_workers(), "no worker must be left running");
    assert_all_ports_closed(&fakes, "gguf_held_open_for_writing").await;

    drop(write_handle);
    supervisor.start_checked(&target, &cancel).await.unwrap();
    assert!(ready.load(Ordering::Acquire), "start must succeed after write handle is dropped");
    assert!(supervisor.running().is_some(), "running must be Some after start");

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "gguf_held_open_for_writing_after_stop").await;
}

// check_alive verifies started_gguf.unchanged() and rejects a replaced GGUF.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_alive_rejects_gguf_changed_after_start() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, ready, _) = supervisor(&fakes);
    supervisor.start_checked(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.unwrap();
    assert!(ready.load(Ordering::Acquire));

    std::fs::write(&fakes.gguf_path, b"GGUF-modified-after-start-different-length").unwrap();
    let error = supervisor.check_alive().await.unwrap_err();
    assert!(error.0.get().contains(&WorkerError::StaleGguf.to_string()), "expected StaleGguf error, got: {error}");

    supervisor.stop().await.unwrap();
    assert_all_ports_closed(&fakes, "check_alive_rejects_gguf_changed_after_start").await;
}

// ---- Device reporting and GPU confirmation tests.

/// llama-server's load lines on the pinned build, with a byte that is not UTF-8 on another line.
fn gpu_log(with_bad_byte: bool) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"ggml_vulkan: Found 1 Vulkan devices:\n");
    if with_bad_byte {
        bytes.extend_from_slice(b"ggml_vulkan: 0 = driver note \xff\xfe (not UTF-8)\n");
    }
    bytes.extend_from_slice(b"0.01.910.718 I llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17564 MiB free\n");
    bytes.extend_from_slice(b"0.03.572.772 I load_tensors: offloaded 33/33 layers to GPU\n");
    bytes.extend_from_slice(b"0.03.572.780 I load_tensors:      Vulkan0 model buffer size =  4861.28 MiB\n");
    bytes.extend_from_slice(b"0.03.572.788 I load_tensors:  Vulkan_Host model buffer size =   545.63 MiB\n");
    hex(&bytes)
}

/// Bytes as the hex text `--stderr-hex` takes.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().flat_map(|byte| [char::from_digit(u32::from(byte >> 4), 16), char::from_digit(u32::from(byte & 0x0f), 16)].into_iter().flatten()).collect()
}

fn with_translator_device(target: &mut Target, device: Device) {
    let translator = target.settings.translator.as_mut().unwrap();
    translator.options = TranslatorOptions::for_model(device, 8192);
}

// A non-UTF-8 byte in the log must not hide the GPU lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_byte_that_is_not_utf8_does_not_hide_the_gpu_lines() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Translator, vec!["--stderr-hex".into(), gpu_log(true)]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let mut target = fakes.settings(Detector::Ctd);
    with_translator_device(&mut target, Device::Gpu);
    supervisor.start(&target, &CancellationToken::new()).await.unwrap();
    let device = supervisor.translator_device().cloned().expect("the GPU lines are read despite the bad byte");
    assert_eq!((device.offloaded, device.layers), (33, 33));
    assert!(device.name.as_deref().is_some_and(|name| name.contains("Arc")), "{device:?}");
    supervisor.stop().await.unwrap();
}

// A GPU chosen by hand with no device lines in the log is not believed to be on the GPU.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gpu_chosen_by_hand_that_the_log_cannot_confirm_fails_the_start() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let mut target = fakes.settings(Detector::Ctd);
    with_translator_device(&mut target, Device::Gpu);
    let error = supervisor.start(&target, &CancellationToken::new()).await.expect_err("an unconfirmed GPU must not start");
    assert!(error.0.get().contains("GPU"), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    assert_all_ports_closed(&fakes, "unconfirmed GPU").await;
    // The workers are stopped first, then Translator is marked failed (not left Off).
    assert_eq!(last_load(&loads, WorkerId::Translator), Some(Load::Failed));
}

// With the CPU confirmed (0/33 layers), the start fails and Failed is the last
// state of Translator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gpu_chosen_by_hand_on_the_cpu_ends_failed_not_off() {
    let log = hex(b"0.01.910.718 I llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17564 MiB free\n0.02.286.167 I load_tensors: offloaded 0/33 layers to GPU\n0.02.286.170 I load_tensors:   CPU_Mapped model buffer size =  4861.28 MiB\n");
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Translator, vec!["--stderr-hex".into(), log]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let mut target = fakes.settings(Detector::Ctd);
    with_translator_device(&mut target, Device::Gpu);
    supervisor.start(&target, &CancellationToken::new()).await.expect_err("a GPU chosen by hand on the CPU fails");
    assert_all_ports_closed(&fakes, "GPU on CPU").await;
    assert_eq!(last_load(&loads, WorkerId::Translator), Some(Load::Failed));
}

// Auto with no device lines runs, but the translator device is unknown, never GPU.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_without_device_lines_runs_with_an_unknown_device() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, _, _) = supervisor(&fakes);
    let target = fakes.settings(Detector::Ctd);
    supervisor.start(&target, &CancellationToken::new()).await.unwrap();
    let running = supervisor.running().unwrap();
    assert_eq!(format!("{:?}", running.translator), "Some(Unknown)");
    supervisor.stop().await.unwrap();
}

// The CPU chosen by hand (0 GPU layers) with no device lines is the CPU; with lines that
// say GPU it is unknown (a contradiction), never silently CPU or GPU.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cpu_chosen_by_hand_is_cpu_unless_the_log_says_otherwise() {
    for (log, expected) in [(None, "Some(Cpu)"), (Some(gpu_log(false)), "Some(Unknown)")] {
        let mut fakes = Fakes::new();
        if let Some(log) = log {
            fakes.extra.push((WorkerId::Translator, vec!["--stderr-hex".into(), log]));
        }
        let fakes = Arc::new(fakes);
        let (mut supervisor, _, _) = supervisor(&fakes);
        let mut target = fakes.settings(Detector::Ctd);
        with_translator_device(&mut target, Device::Cpu);
        supervisor.start(&target, &CancellationToken::new()).await.unwrap();
        assert_eq!(format!("{:?}", supervisor.running().unwrap().translator), expected);
        supervisor.stop().await.unwrap();
    }
}

// OCR (or the detector) chosen GPU by hand whose health says it executes on the CPU fails
// the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ocr_or_detector_on_the_gpu_by_hand_must_report_a_gpu() {
    for stage in [WorkerId::Ocr, WorkerId::Detector] {
        let fakes = Arc::new(Fakes::new());
        let (mut supervisor, ready, _) = supervisor(&fakes);
        let mut target = fakes.settings(Detector::PpOcrV6Small);
        match stage {
            WorkerId::Ocr => target.settings.ocr.device = Device::Gpu,
            _ => target.settings.detector.device = Device::Gpu,
        }
        let error = supervisor.start(&target, &CancellationToken::new()).await.expect_err("GPU by hand on the CPU must not start");
        assert!(error.0.get().contains(&stage.name()), "{stage:?}: {}", error.0);
        assert!(!ready.load(Ordering::Acquire));
        assert_all_ports_closed(&fakes, "stage on CPU").await;
    }
}

// A missing or strange execution device under Auto is unknown, not CPU; a known GPU name is GPU.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stage_device_is_read_by_one_rule() {
    for (args, expected) in [
        (vec!["--execution-none".to_owned()], "Unknown"),
        (vec!["--execution".to_owned(), "quantum".to_owned()], "Unknown"),
        (vec!["--execution".to_owned(), "dml".to_owned()], "Gpu"),
        (vec!["--execution".to_owned(), "cuda".to_owned()], "Gpu"),
        (vec!["--execution".to_owned(), "cpu".to_owned()], "Cpu"),
    ] {
        let mut fakes = Fakes::new();
        fakes.extra.push((WorkerId::Ocr, args.clone()));
        let fakes = Arc::new(fakes);
        let (mut supervisor, _, _) = supervisor(&fakes);
        let target = fakes.settings(Detector::Ctd);
        supervisor.start(&target, &CancellationToken::new()).await.unwrap();
        assert_eq!(format!("{:?}", supervisor.running().unwrap().ocr), expected, "{args:?}");
        supervisor.stop().await.unwrap();
    }
}

// The Save check (`check_stage`) also compares the execution device with a GPU chosen by
// hand. The worker reported a GPU at start, then reports the CPU when Save verifies it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_save_check_refuses_a_gpu_stage_that_now_runs_on_the_cpu() {
    let mut fakes = Fakes::new();
    let switch = fakes.folder.path().join("ocr-device");
    fakes.extra.push((WorkerId::Ocr, vec!["--execution".into(), "cuda".into(), "--execution-file".into(), switch.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let mut target = fakes.settings(Detector::Ctd);
    target.settings.ocr.device = Device::Gpu;
    let cancel = CancellationToken::new();
    supervisor.start(&target, &cancel).await.unwrap();
    supervisor.verify(Verify::Ocr, &target, &cancel).await.expect("a GPU that still runs passes");
    std::fs::write(&switch, "cpu").unwrap();
    let error = supervisor.verify(Verify::Ocr, &target, &cancel).await.expect_err("the CPU under a GPU choice fails the check");
    assert!(error.0.get().contains("GPU") || error.0.get().contains("CPU"), "{}", error.0.get());
    supervisor.stop().await.unwrap();
}

fn truncated_gpu_buffer_args() -> Vec<String> {
    let head = hex(
        b"0.01.910.718 I llama_prepare_model_devices: using device Vulkan0 (Intel(R) Arc(TM) 130T GPU (16GB)) (unknown id) - 17564 MiB free\n\
0.03.572.772 I load_tensors: offloaded 33/33 layers to GPU\n\
0.03.572.780 I load_tensors: CPU_Mapped model buffer size =  100.00 MiB\n",
    );
    let tail = hex(b"0.03.572.780 I load_tensors:      Vulkan0 model buffer size =  4861.28 MiB\n");
    vec![
        "--stderr-hex".into(),
        head,
        "--stderr-filler-mib".into(),
        "17".into(),
        "--stderr-hex-after".into(),
        tail,
    ]
}

// When the log exceeds the 16 MiB read cap, a buffer line past the cap makes the device
// Unclear (Unknown), not Cpu — even under manual CPU.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_translator_log_is_unknown_under_auto_and_cpu() {
    for chosen in [Device::Auto, Device::Cpu] {
        let mut fakes = Fakes::new();
        fakes.extra.push((WorkerId::Translator, truncated_gpu_buffer_args()));
        let fakes = Arc::new(fakes);
        let (mut supervisor, _, _) = supervisor(&fakes);
        let mut target = fakes.settings(Detector::Ctd);
        with_translator_device(&mut target, chosen);
        supervisor.start(&target, &CancellationToken::new()).await.unwrap();
        assert_eq!(format!("{:?}", supervisor.running().unwrap().translator), "Some(Unknown)", "{chosen:?}");
        supervisor.stop().await.unwrap();
    }
}

// When the log exceeds the 16 MiB read cap, even full GPU evidence in the head
// makes the device Unclear; GPU chosen by hand fails with an unclear error, distinct from NoGpu.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_translator_log_fails_start_under_gpu() {
    let mut fakes = Fakes::new();
    fakes.extra.push((
        WorkerId::Translator,
        vec!["--stderr-hex".into(), gpu_log(false), "--stderr-filler-mib".into(), "17".into()],
    ));
    let fakes = Arc::new(fakes);
    let (mut supervisor, ready, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let mut target = fakes.settings(Detector::Ctd);
    with_translator_device(&mut target, Device::Gpu);
    let error = supervisor.start(&target, &CancellationToken::new()).await.expect_err("a truncated log must not confirm GPU");
    assert!(error.0.get().contains("GPU"), "{}", error.0.get());
    assert!(!error.0.get().contains(&WorkerError::NoGpu { name: WorkerId::Translator }.to_string()), "{}", error.0.get());
    assert!(!ready.load(Ordering::Acquire));
    assert!(supervisor.running().is_none());
    assert_all_ports_closed(&fakes, "truncated GPU log").await;
    assert_eq!(last_load(&loads, WorkerId::Translator), Some(Load::Failed));
}

// ---- Early-stop cleanup: a start that ends early leaves no stage "waiting".

fn no_stage_left_waiting(loads: &LoadLog, context: &str) {
    for id in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        let last = last_load(loads, id);
        assert!(!matches!(last, Some(Load::Waiting | Load::Loading)), "{context}: {id:?} ends {last:?}");
    }
}

// Stages after the failing one must not stay Waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_stopped_by_a_gpu_check_turns_the_queued_stages_off() {
    let fakes = Arc::new(Fakes::new());
    let (mut supervisor, _, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let mut target = fakes.settings(Detector::PpOcrV6Small);
    target.settings.ocr.device = Device::Gpu;
    supervisor.start(&target, &CancellationToken::new()).await.expect_err("OCR on the CPU under a GPU choice");
    assert_eq!(last_load(&loads, WorkerId::Ocr), Some(Load::Failed));
    assert_eq!(last_load(&loads, WorkerId::Restorer), Some(Load::Off));
    assert_eq!(last_load(&loads, WorkerId::Translator), Some(Load::Off));
    no_stage_left_waiting(&loads, "GPU check");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_dying_while_loading_turns_the_queued_stages_off() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Detector, vec!["--ready-after-ms".into(), "60000".into(), "--exit-after-ms".into(), "300".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    supervisor.start(&fakes.settings(Detector::Ctd), &CancellationToken::new()).await.expect_err("the detector died");
    assert_eq!(last_load(&loads, WorkerId::Detector), Some(Load::Failed));
    for id in [WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        assert_eq!(last_load(&loads, id), Some(Load::Off), "{id:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_start_turns_every_stage_off() {
    let mut fakes = Fakes::new();
    fakes.extra.push((WorkerId::Detector, vec!["--ready-after-ms".into(), "60000".into()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        trigger.cancel();
    });
    supervisor.start(&fakes.settings(Detector::Ctd), &cancel).await.expect_err("cancelled while the detector loads");
    canceller.await.unwrap();
    for id in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        assert_eq!(last_load(&loads, id), Some(Load::Off), "{id:?}");
    }
    assert_all_ports_closed(&fakes, "cancelled start").await;
}

// A stage that really failed keeps Failed even if it never ran: the translation model
// file changes while the restorer loads, so pinning it before llama-server starts fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_translator_that_failed_before_running_stays_failed() {
    let mut fakes = Fakes::new();
    let gate = fakes.folder.path().join("restorer-ready");
    fakes.extra.push((WorkerId::Restorer, vec!["--ready-when-file".into(), gate.display().to_string()]));
    let fakes = Arc::new(fakes);
    let (mut supervisor, _, _) = supervisor(&fakes);
    let loads = attach_observer(&mut supervisor);
    let target = fakes.settings(Detector::Ctd);
    let change = async {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !is_loading(&loads, WorkerId::Restorer) {
            assert!(Instant::now() < deadline, "the restorer never started loading");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::write(&fakes.gguf_path, b"GGUF-a-different-model-of-other-size").unwrap();
        std::fs::write(&gate, b"").unwrap();
    };
    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(supervisor.start(&target, &cancel), change);
    result.expect_err("the model file changed before llama-server started");
    assert_eq!(last_load(&loads, WorkerId::Translator), Some(Load::Failed));
    no_stage_left_waiting(&loads, "changed GGUF");
}
