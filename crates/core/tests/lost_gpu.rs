//! `LostGpu` tracking and `ImagePipeline` auto-device GPU-loss marking.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::{Json, Router, routing::post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use manga_lens_core::api::{Format, PageRequest};
use manga_lens_core::cache::DiskCache;
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_core::identity::{Actual, Running};
use manga_lens_core::jobs::{Generation, Jobs, Owner, Pipeline, StageId, Status, TranslatorView};
use manga_lens_core::language::{Language, SourceLanguage};
use manga_lens_core::pipeline::{Active, ActiveTranslator, ImagePipeline, PageResult, Ports};
use manga_lens_core::settings::{
    Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions,
};
use manga_lens_core::text::{Text, arg, say};
use manga_lens_core::workers::{LostGpu, SECRET_HEADER, Secret, WorkerClient, WorkerId, proof};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const PNG_1X1: &str = "data:image/png;base64,AA==";

type Reply = (StatusCode, Value);
type GatedReply = (StatusCode, Value, Option<oneshot::Receiver<()>>);

struct WorkerStub {
    port: u16,
    calls: mpsc::UnboundedReceiver<Value>,
    task: JoinHandle<()>,
}

impl WorkerStub {
    async fn start_python(
        secret: String,
        path: &'static str,
        replies: impl IntoIterator<Item = Reply>,
    ) -> Self {
        let gated = replies.into_iter().map(|(status, value)| (status, value, None));
        Self::start_python_gated(secret, path, gated).await
    }

    async fn start_python_gated(
        secret: String,
        path: &'static str,
        replies: impl IntoIterator<Item = GatedReply>,
    ) -> Self {
        let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
        Self::start_python_handler(secret, path, move |_| {
            let (status, value, gate) = replies.lock().unwrap().pop_front().unwrap();
            async move {
                if let Some(gate) = gate {
                    drop(gate.await);
                }
                (status, value)
            }
        })
        .await
    }

    async fn start_python_handler<F, Fut>(
        secret: String,
        path: &'static str,
        handler: F,
    ) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Reply> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (record, calls) = mpsc::unbounded_channel();
        let handler = Arc::new(handler);
        let health_secret = secret.clone();
        let post_secret = secret;
        let app = Router::new()
            .route(
                "/health",
                axum::routing::get(move |headers: HeaderMap| {
                    let health_secret = health_secret.clone();
                    async move {
                        let nonce = headers
                            .get(proof::NONCE_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        let sig = proof::sign(&health_secret, nonce);
                        let mut out = HeaderMap::new();
                        out.insert(proof::PROOF_HEADER, sig.parse().unwrap());
                        (StatusCode::OK, out, Json(json!({})))
                    }
                }),
            )
            .route(
                path,
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let handler = Arc::clone(&handler);
                    let record = record.clone();
                    let post_secret = post_secret.clone();
                    async move {
                        assert_eq!(
                            headers.get(SECRET_HEADER).and_then(|v| v.to_str().ok()),
                            Some(post_secret.as_str())
                        );
                        record.send(body.clone()).unwrap();
                        let (status, value) = handler(body).await;
                        (status, Json(value))
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { port, calls, task }
    }

    async fn start_translator(
        llama_key: &str,
        replies: impl IntoIterator<Item = Reply>,
    ) -> Self {
        let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
        Self::start_translator_handler(llama_key, move |_| {
            let reply = replies.lock().unwrap().pop_front().unwrap();
            async move { reply }
        })
        .await
    }

    async fn start_translator_handler<F, Fut>(llama_key: &str, handler: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Reply> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (record, calls) = mpsc::unbounded_channel();
        let handler = Arc::new(handler);
        let expected_auth = format!("Bearer {llama_key}");
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let handler = Arc::clone(&handler);
                let record = record.clone();
                let expected_auth = expected_auth.clone();
                async move {
                    assert_eq!(
                        headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some(expected_auth.as_str())
                    );
                    record.send(body.clone()).unwrap();
                    let (status, value) = handler(body).await;
                    (status, Json(value))
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { port, calls, task }
    }
}

impl Drop for WorkerStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn translator_model() -> Translator {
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

fn build_active(
    detector_device: Device,
    ocr_device: Device,
    restorer_device: Device,
    running: Running,
    lost_gpu: Arc<LostGpu>,
) -> Active {
    Active {
        settings: Settings {
            schema_version: SCHEMA_VERSION,
            translator: Some(translator_model()),
            detector: Stage { model: Detector::PpOcrV6Small, device: detector_device },
            ocr: Stage { model: Ocr::NarR16, device: ocr_device },
            restoration: true,
            restorer_device,
        },
        running,
        bundle: "test-bundle".to_owned(),
        translator: ActiveTranslator::Local {
            translator: translator_model(),
            device: Actual::Cpu,
        },
        lost_gpu,
    }
}

fn page_request() -> PageRequest {
    PageRequest {
        image: PNG_1X1.to_owned(),
        format: Format::Png,
        width: 100,
        height: 100,
        image_sha256: "a".repeat(64),
        source: SourceLanguage::Known(Language::Ja),
        target: Language::Vi,
        bypass_cache: true,
        translator: TranslatorView::Local,
    }
}

fn detect_reply(execution: &Value) -> Value {
    json!({
        "regions": [{
            "id": "r1",
            "box": [0, 0, 100, 100],
            "textLines": [{"id": "l1", "polygon": [[10, 10], [50, 10], [50, 50], [10, 50]]}]
        }],
        "segmentation": {"pngBase64": PNG_1X1},
        "execution": execution
    })
}

fn ocr_reply(execution: &Value) -> Value {
    json!({
        "regions": [{"id": "r1", "original": "こんにちは"}],
        "execution": execution
    })
}

fn tx_reply() -> Value {
    let content = json!({"translations": {"r1": "Xin chào"}}).to_string();
    json!({"choices": [{"message": {"content": content}}]})
}

fn restore_reply(execution: &Value) -> Value {
    json!({
        "method": "lama",
        "patches": [{"box": [0, 0, 100, 100], "image": PNG_1X1}],
        "execution": execution
    })
}

struct RunningHarness {
    pipeline: Arc<ImagePipeline>,
    jobs: Jobs<Arc<ImagePipeline>>,
    owner: Owner,
    detector: WorkerStub,
    ocr: WorkerStub,
    restorer: WorkerStub,
    translator: WorkerStub,
}

struct WorkerSet {
    detector: WorkerStub,
    ocr: WorkerStub,
    restorer: WorkerStub,
    translator: WorkerStub,
}

fn build_harness(
    active: Active,
    cache: Option<Arc<DiskCache>>,
    client: Arc<WorkerClient>,
    workers: WorkerSet,
) -> RunningHarness {
    let pid = std::process::id();
    for port in [
        workers.detector.port,
        workers.ocr.port,
        workers.restorer.port,
        workers.translator.port,
    ] {
        client.register(port, pid);
    }

    let ports = Ports {
        detector: workers.detector.port,
        ocr: workers.ocr.port,
        restorer: workers.restorer.port,
        translator: workers.translator.port,
    };
    let pipeline = Arc::new(ImagePipeline::new(client, ports));
    pipeline.set_active(Some(active));
    let jobs = Jobs::new(Arc::clone(&pipeline), cache, Generation::default(), CancellationToken::new());
    let owner = Owner { session: "s".to_owned(), client: "c".to_owned() };

    RunningHarness {
        pipeline,
        jobs,
        owner,
        detector: workers.detector,
        ocr: workers.ocr,
        restorer: workers.restorer,
        translator: workers.translator,
    }
}

async fn start_harness(
    active: Active,
    detect_replies: impl IntoIterator<Item = GatedReply>,
    ocr_replies: impl IntoIterator<Item = Reply>,
    restore_replies: impl IntoIterator<Item = Reply>,
    tx_replies: impl IntoIterator<Item = Reply>,
) -> RunningHarness {
    let client = Arc::new(WorkerClient::new(Secret::new(), Secret::new()).unwrap());
    let secret = client.secret().expose().to_owned();
    let llama_key = client.llama_key().expose().to_owned();

    let workers = WorkerSet {
        detector: WorkerStub::start_python_gated(secret.clone(), "/detect", detect_replies).await,
        ocr: WorkerStub::start_python(secret.clone(), "/recognize", ocr_replies).await,
        restorer: WorkerStub::start_python(secret, "/restore", restore_replies).await,
        translator: WorkerStub::start_translator(&llama_key, tx_replies).await,
    };

    build_harness(active, None, client, workers)
}

async fn wait_job_finished(jobs: &Jobs<Arc<ImagePipeline>>, owner: &Owner, id: manga_lens_core::jobs::JobId) -> manga_lens_core::jobs::Snapshot<PageResult> {
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    loop {
        let snapshot = jobs.get(owner, id).unwrap();
        if matches!(snapshot.status, Status::Done | Status::Error | Status::Cancelled) {
            return snapshot;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job {id} did not finish within {TEST_TIMEOUT:?}; status: {:?}",
            snapshot.status
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn lost_gpu_tracks_distinct_workers_idempotently() {
    let lost = LostGpu::default();
    assert_eq!(lost.bits(), 0);
    for worker in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
        assert!(!lost.lost(worker));
    }

    lost.mark(WorkerId::Detector);
    let b1 = lost.bits();
    assert_ne!(b1, 0);
    assert!(lost.lost(WorkerId::Detector));
    assert!(!lost.lost(WorkerId::Ocr));
    assert!(!lost.lost(WorkerId::Restorer));
    assert!(!lost.lost(WorkerId::Translator));

    lost.mark(WorkerId::Detector);
    assert_eq!(lost.bits(), b1);

    lost.mark(WorkerId::Ocr);
    let b2 = lost.bits();
    assert_ne!(b2, b1);
    assert!(lost.lost(WorkerId::Detector));
    assert!(lost.lost(WorkerId::Ocr));

    lost.mark(WorkerId::Restorer);
    let b3 = lost.bits();
    assert_ne!(b3, b2);
    assert!(lost.lost(WorkerId::Restorer));

    lost.mark(WorkerId::Translator);
    let b4 = lost.bits();
    assert_ne!(b4, b3);
    assert!(lost.lost(WorkerId::Translator));
}

#[tokio::test]
async fn auto_stage_with_cpu_and_gpu_lost_true_marks_only_that_worker_and_preserves_cache_rule() {
    for target_worker in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
        for expected_actual in [Actual::Gpu, Actual::Cpu] {
            let lost_gpu = Arc::new(LostGpu::default());
            let running = Running {
                detector: if target_worker == WorkerId::Detector { expected_actual } else { Actual::Cpu },
                ocr: if target_worker == WorkerId::Ocr { expected_actual } else { Actual::Cpu },
                restorer: Some(if target_worker == WorkerId::Restorer { expected_actual } else { Actual::Cpu }),
                translator: Some(Actual::Cpu),
            };
            let active = build_active(Device::Auto, Device::Auto, Device::Auto, running, Arc::clone(&lost_gpu));

            let gpu_lost_exec = json!({"device": "cpu", "gpuLost": true});
            let ok_exec = json!({"device": "cpu"});
            let det = detect_reply(if target_worker == WorkerId::Detector { &gpu_lost_exec } else { &ok_exec });
            let ocr = ocr_reply(if target_worker == WorkerId::Ocr { &gpu_lost_exec } else { &ok_exec });
            let res = restore_reply(if target_worker == WorkerId::Restorer { &gpu_lost_exec } else { &ok_exec });

            let h = start_harness(
                active,
                [(StatusCode::OK, det, None)],
                [(StatusCode::OK, ocr)],
                [(StatusCode::OK, res)],
                [(StatusCode::OK, tx_reply())],
            )
            .await;

            let initial = h.jobs.submit(h.owner.clone(), page_request()).unwrap();
            let snapshot = wait_job_finished(&h.jobs, &h.owner, initial.id).await;
            assert_eq!(snapshot.status, Status::Done, "{target_worker:?}: {:?}", snapshot.error);
            let result = snapshot.result.as_ref().unwrap();
            assert_eq!(
                h.pipeline.cacheable(result),
                expected_actual == Actual::Cpu,
                "{target_worker:?} expected={expected_actual:?}"
            );

            for worker in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer, WorkerId::Translator] {
                assert_eq!(
                    lost_gpu.lost(worker),
                    worker == target_worker,
                    "target={target_worker:?}, checked={worker:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn auto_stage_does_not_mark_when_gpu_lost_missing_false_or_device_gpu() {
    let cases = [
        ("missing gpuLost", json!({"device": "cpu"})),
        ("gpuLost false (CharSpot capacity)", json!({"device": "cpu", "gpuLost": false})),
        ("device gpu with gpuLost true", json!({"device": "gpu", "gpuLost": true})),
    ];

    for (label, ocr_exec) in &cases {
        let lost_gpu = Arc::new(LostGpu::default());
        let running = Running {
            detector: Actual::Cpu,
            ocr: Actual::Cpu,
            restorer: Some(Actual::Cpu),
            translator: Some(Actual::Cpu),
        };
        let active = build_active(Device::Auto, Device::Auto, Device::Auto, running, Arc::clone(&lost_gpu));

        let h = start_harness(
            active,
            [(StatusCode::OK, detect_reply(&json!({"device": "cpu"})), None)],
            [(StatusCode::OK, ocr_reply(ocr_exec))],
            [(StatusCode::OK, restore_reply(&json!({"device": "cpu"})))],
            [(StatusCode::OK, tx_reply())],
        )
        .await;

        let initial = h.jobs.submit(h.owner.clone(), page_request()).unwrap();
        let snapshot = wait_job_finished(&h.jobs, &h.owner, initial.id).await;
        assert_eq!(snapshot.status, Status::Done, "{label}: {:?}", snapshot.error);
        assert_eq!(lost_gpu.bits(), 0, "{label}: must not mark LostGpu");
    }
}

#[tokio::test]
async fn manual_cpu_or_gpu_choice_never_marks_lost_gpu() {
    for choice in [Device::Cpu, Device::Gpu] {
        let lost_gpu = Arc::new(LostGpu::default());
        let running = Running {
            detector: Actual::Cpu,
            ocr: Actual::Cpu,
            restorer: Some(Actual::Cpu),
            translator: Some(Actual::Cpu),
        };
        let active = build_active(choice, choice, choice, running, Arc::clone(&lost_gpu));

        let gpu_lost_exec = json!({"device": "cpu", "gpuLost": true});
        let h = start_harness(
            active,
            [(StatusCode::OK, detect_reply(&gpu_lost_exec), None)],
            [(StatusCode::OK, ocr_reply(&gpu_lost_exec))],
            [(StatusCode::OK, restore_reply(&gpu_lost_exec))],
            [(StatusCode::OK, tx_reply())],
        )
        .await;

        let initial = h.jobs.submit(h.owner.clone(), page_request()).unwrap();
        let snapshot = wait_job_finished(&h.jobs, &h.owner, initial.id).await;
        let expected_status = if choice == Device::Cpu { Status::Done } else { Status::Error };
        assert_eq!(snapshot.status, expected_status, "{choice:?}: {:?}", snapshot.error);
        assert_eq!(lost_gpu.bits(), 0, "{choice:?} must never mark LostGpu");
    }
}

#[tokio::test]
async fn manual_gpu_choice_fails_per_stage_without_marking_lost_gpu_or_calling_later_stages() {
    for target_worker in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
        let lost_gpu = Arc::new(LostGpu::default());
        let running = Running {
            detector: Actual::Gpu,
            ocr: Actual::Gpu,
            restorer: Some(Actual::Gpu),
            translator: Some(Actual::Cpu),
        };
        let active = build_active(Device::Gpu, Device::Gpu, Device::Gpu, running, Arc::clone(&lost_gpu));

        let gpu_exec = json!({"device": "gpu"});
        let cpu_lost_exec = json!({"device": "cpu", "gpuLost": true});
        let det = detect_reply(if target_worker == WorkerId::Detector { &cpu_lost_exec } else { &gpu_exec });
        let ocr = ocr_reply(if target_worker == WorkerId::Ocr { &cpu_lost_exec } else { &gpu_exec });
        let res = restore_reply(if target_worker == WorkerId::Restorer { &cpu_lost_exec } else { &gpu_exec });

        let mut h = start_harness(
            active,
            [(StatusCode::OK, det, None)],
            [(StatusCode::OK, ocr)],
            [(StatusCode::OK, res)],
            [(StatusCode::OK, tx_reply())],
        )
        .await;

        let initial = h.jobs.submit(h.owner.clone(), page_request()).unwrap();
        let snapshot = wait_job_finished(&h.jobs, &h.owner, initial.id).await;
        assert_eq!(snapshot.status, Status::Error, "{target_worker:?}: {:?}", snapshot.error);
        let message = snapshot.error.as_ref().unwrap().to_string();
        assert!(
            message.contains(&target_worker.name()),
            "{target_worker:?}: error '{message}' must name '{}'",
            target_worker.name()
        );

        match target_worker {
            WorkerId::Detector => {
                assert!(h.ocr.calls.try_recv().is_err(), "OCR must not be called after Detector fails");
                assert!(h.translator.calls.try_recv().is_err(), "Translator must not be called after Detector fails");
                assert!(h.restorer.calls.try_recv().is_err(), "Restorer must not be called after Detector fails");
            }
            WorkerId::Ocr => {
                assert!(h.translator.calls.try_recv().is_err(), "Translator must not be called after OCR fails");
                assert!(h.restorer.calls.try_recv().is_err(), "Restorer must not be called after OCR fails");
            }
            WorkerId::Restorer | WorkerId::Translator => {}
        }

        assert_eq!(lost_gpu.bits(), 0, "{target_worker:?}: manual GPU must never mark LostGpu");
    }
}

/// One page through workers that answer from `device`, except `odd` which answers with `execution`.
async fn page_with_odd_worker(choice: Device, device: Actual, odd: WorkerId, execution: &Value) -> (Arc<LostGpu>, RunningHarness, manga_lens_core::jobs::Snapshot<PageResult>) {
    let lost_gpu = Arc::new(LostGpu::default());
    let running = Running { detector: device, ocr: device, restorer: Some(device), translator: Some(Actual::Cpu) };
    let usual = json!({"device": if device == Actual::Gpu { "gpu" } else { "cpu" }});
    let from = |worker| if worker == odd { execution } else { &usual };
    let harness = start_harness(
        build_active(choice, choice, choice, running, Arc::clone(&lost_gpu)),
        [(StatusCode::OK, detect_reply(from(WorkerId::Detector)), None)],
        [(StatusCode::OK, ocr_reply(from(WorkerId::Ocr)))],
        [(StatusCode::OK, restore_reply(from(WorkerId::Restorer)))],
        [(StatusCode::OK, tx_reply())],
    )
    .await;
    let job = harness.jobs.submit(harness.owner.clone(), page_request()).unwrap();
    let snapshot = wait_job_finished(&harness.jobs, &harness.owner, job.id).await;
    (lost_gpu, harness, snapshot)
}

#[tokio::test]
async fn a_gpu_chosen_by_hand_must_be_confirmed_by_every_stage() {
    for worker in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
        for execution in [json!({}), json!({"device": null}), json!({"device": "tpu"}), Value::Null, json!({"device": "cpu"})] {
            let (_, _, page) = page_with_odd_worker(Device::Gpu, Actual::Gpu, worker, &execution).await;
            assert_eq!(page.status, Status::Error, "{worker:?} {execution}");
            assert!(page.result.is_none());
            let error = page.error.as_ref().unwrap().to_string();
            assert!(error.contains(&worker.name()), "{worker:?} {execution}: {error}");
        }
        let (_, _, page) = page_with_odd_worker(Device::Gpu, Actual::Gpu, worker, &json!({"device": "gpu"})).await;
        assert_eq!(page.status, Status::Done, "{worker:?}: {:?}", page.error);
    }
}

#[tokio::test]
async fn a_page_made_on_another_device_than_its_key_names_is_never_kept() {
    for worker in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
        for (keyed, answered) in [(Actual::Gpu, "gpu"), (Actual::Gpu, "cpu"), (Actual::Cpu, "gpu"), (Actual::Cpu, "cpu")] {
            let (_, harness, page) = page_with_odd_worker(Device::Auto, keyed, worker, &json!({"device": answered})).await;
            assert_eq!(page.status, Status::Done, "{worker:?}: {:?}", page.error);
            let page = page.result.unwrap();
            let same = (keyed == Actual::Gpu) == (answered == "gpu");
            assert_eq!(harness.pipeline.cacheable(&page), same, "{worker:?} keyed {keyed:?}, answered {answered}");
            assert_eq!(page.warnings.iter().any(|warning| warning.to_string().contains(&worker.name())), !same, "{worker:?}: {:?}", page.warnings);
        }
    }
}

/// The reader sends its reason with every page after its GPU is gone (`ocr_runtime.py`, `_describe`).
#[tokio::test]
async fn an_ocr_gpu_lost_with_a_reason_is_marked_and_its_reason_shown_once() {
    let lost_gpu = Arc::new(LostGpu::default());
    let running = Running { detector: Actual::Gpu, ocr: Actual::Gpu, restorer: Some(Actual::Gpu), translator: Some(Actual::Cpu) };
    let gpu = json!({"device": "gpu"});
    let mut read = ocr_reply(&json!({"device": "cpu", "gpuLost": true}));
    read.as_object_mut().unwrap().insert("ocr".to_owned(), json!({"fallbackReason": "The GPU stopped."}));
    let harness = start_harness(
        build_active(Device::Auto, Device::Auto, Device::Auto, running, Arc::clone(&lost_gpu)),
        [(StatusCode::OK, detect_reply(&gpu), None)],
        [(StatusCode::OK, read)],
        [(StatusCode::OK, restore_reply(&gpu))],
        [(StatusCode::OK, tx_reply())],
    )
    .await;
    let job = harness.jobs.submit(harness.owner.clone(), page_request()).unwrap();
    let snapshot = wait_job_finished(&harness.jobs, &harness.owner, job.id).await;
    assert_eq!(snapshot.status, Status::Done, "{:?}", snapshot.error);
    let page = snapshot.result.as_ref().unwrap();
    assert!(lost_gpu.lost(WorkerId::Ocr));
    assert!(!lost_gpu.lost(WorkerId::Detector) && !lost_gpu.lost(WorkerId::Restorer));
    assert!(!harness.pipeline.cacheable(page));
    let warnings: Vec<_> = page.warnings.iter().map(ToString::to_string).collect();
    assert_eq!(warnings, ["The GPU stopped."]);
}

#[tokio::test]
async fn job_started_with_older_active_never_marks_newer_active() {
    let old_lost = Arc::new(LostGpu::default());
    let new_lost = Arc::new(LostGpu::default());
    let running = Running {
        detector: Actual::Gpu,
        ocr: Actual::Gpu,
        restorer: Some(Actual::Gpu),
        translator: Some(Actual::Cpu),
    };

    let old_active = build_active(Device::Auto, Device::Auto, Device::Auto, running, Arc::clone(&old_lost));
    let new_active = build_active(Device::Auto, Device::Auto, Device::Auto, running, Arc::clone(&new_lost));

    let (gate_tx, gate_rx) = oneshot::channel();
    let mut h = start_harness(
        old_active,
        [(StatusCode::OK, detect_reply(&json!({"device": "cpu"})), Some(gate_rx))],
        [(StatusCode::OK, ocr_reply(&json!({"device": "cpu", "gpuLost": true})))],
        [(StatusCode::OK, restore_reply(&json!({"device": "gpu"})))],
        [(StatusCode::OK, tx_reply())],
    )
    .await;

    let initial = h.jobs.submit(h.owner.clone(), page_request()).unwrap();
    // Wait until /detect receives the request, proving the job already captured `old_active`.
    let _detect_body = tokio::time::timeout(TEST_TIMEOUT, h.detector.calls.recv())
        .await
        .unwrap()
        .unwrap();

    h.pipeline.set_active(Some(new_active));
    gate_tx.send(()).unwrap();

    let snapshot = wait_job_finished(&h.jobs, &h.owner, initial.id).await;
    assert_eq!(snapshot.status, Status::Done, "{:?}", snapshot.error);
    assert!(old_lost.lost(WorkerId::Ocr));
    assert_eq!(new_lost.bits(), 0);
}

async fn timed<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(TEST_TIMEOUT, future).await.unwrap()
}

fn encode_png_tag(tag: &str) -> String {
    format!("data:image/png;base64,{}", STANDARD.encode(tag.as_bytes()))
}

fn decode_png_tag(data_url: &str) -> String {
    let payload = data_url.strip_prefix("data:image/png;base64,").unwrap();
    let bytes = STANDARD.decode(payload).unwrap();
    String::from_utf8(bytes).unwrap()
}

fn tagged_page(tag: &str) -> PageRequest {
    PageRequest {
        image: encode_png_tag(tag),
        format: Format::Png,
        width: 100,
        height: 100,
        image_sha256: hex::encode(Sha256::digest(tag.as_bytes())),
        source: SourceLanguage::Known(Language::Ja),
        target: Language::Vi,
        bypass_cache: false,
        translator: TranslatorView::Local,
    }
}

fn derived_region_id(tag: &str) -> String {
    format!("reg-{tag}")
}

fn derived_box(tag: &str) -> [f64; 4] {
    let hash = tag.bytes().fold(0_u8, |acc, b| acc.wrapping_mul(31).wrapping_add(b));
    let x = 10.0 + f64::from(hash % 40) * 5.0;
    let y = 20.0 + f64::from(hash / 40) * 10.0;
    [x, y, 120.0, 80.0]
}

fn derived_mask(tag: &str) -> String {
    encode_png_tag(&format!("mask:{tag}"))
}

fn derived_ocr_text(tag: &str, region_id: &str) -> String {
    format!("日本語:{tag}:{region_id}")
}

fn derived_translation(original: &str) -> String {
    format!("Bản dịch: {original}")
}

fn derived_patch_image(image_tag: &str, mask_tag: &str, region_id: &str) -> String {
    encode_png_tag(&format!("patch:{image_tag}:{mask_tag}:{region_id}"))
}

fn user_regions(body: &Value) -> Vec<(String, String)> {
    let user_content = body
        .get("messages")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap();
    let payload: Value = serde_json::from_str(user_content).unwrap();
    payload
        .get("regions")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|region| {
            let id = region.get("id").and_then(Value::as_str).unwrap().to_owned();
            let original = region.get("original").and_then(Value::as_str).unwrap().to_owned();
            (id, original)
        })
        .collect()
}

fn derive_detect_reply(body: &Value, execution: &Value) -> Value {
    let tag = decode_png_tag(body.get("image").and_then(Value::as_str).unwrap());
    let region_id = derived_region_id(&tag);
    let line_id = format!("line-{tag}");
    let [x, y, w, h] = derived_box(&tag);
    json!({
        "regions": [{
            "id": region_id,
            "box": [x, y, w, h],
            "textLines": [{
                "id": line_id,
                "polygon": [
                    [x + 5.0, y + 5.0],
                    [x + 85.0, y + 5.0],
                    [x + 85.0, y + 45.0],
                    [x + 5.0, y + 45.0]
                ]
            }]
        }],
        "segmentation": {"pngBase64": derived_mask(&tag)},
        "execution": execution
    })
}

fn derive_ocr_reply(body: &Value, execution: &Value) -> Value {
    let tag = decode_png_tag(body.get("image").and_then(Value::as_str).unwrap());
    let regions: Vec<Value> = body
        .get("regions")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|region| {
            let id = region.get("id").and_then(Value::as_str).unwrap();
            assert_eq!(region.get("box").and_then(Value::as_array).unwrap().len(), 4);
            json!({"id": id, "original": derived_ocr_text(&tag, id)})
        })
        .collect();
    json!({
        "regions": regions,
        "execution": execution
    })
}

fn derive_translate_reply(body: &Value) -> Value {
    let mut translations = serde_json::Map::new();
    for (id, original) in user_regions(body) {
        translations.insert(id, Value::String(derived_translation(&original)));
    }
    let content = json!({"translations": translations}).to_string();
    json!({"choices": [{"message": {"content": content}}]})
}

fn derive_restore_reply(body: &Value, execution: &Value) -> Value {
    let image_tag = decode_png_tag(body.get("image").and_then(Value::as_str).unwrap());
    let mask_tag = decode_png_tag(body.get("mask").and_then(Value::as_str).unwrap());
    let patches: Vec<Value> = body
        .get("regions")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|region| {
            let id = region.get("id").and_then(Value::as_str).unwrap();
            let bbox = region.get("box").unwrap().clone();
            json!({
                "box": bbox,
                "image": derived_patch_image(&image_tag, &mask_tag, id)
            })
        })
        .collect();
    json!({
        "method": "lama",
        "patches": patches,
        "execution": execution
    })
}

fn assert_page_matches_tag(page: &PageResult, tag: &str) {
    let region_id = derived_region_id(tag);
    let expected_box = derived_box(tag);
    let expected_original = derived_ocr_text(tag, &region_id);
    let expected_translated = derived_translation(&expected_original);
    let expected_patch = derived_patch_image(tag, &format!("mask:{tag}"), &region_id);

    assert_eq!(page.regions.len(), 1);
    let region = page.regions.first().unwrap();
    assert_eq!(region.detection.id, region_id);
    assert_eq!(region.detection.bbox.map(f64::to_bits), expected_box.map(f64::to_bits));
    assert_eq!(region.original, expected_original);
    assert_eq!(region.translated, expected_translated);

    let restoration = page.restoration.as_ref().unwrap();
    assert_eq!(restoration.method, "lama");
    assert_eq!(restoration.patches.len(), 1);
    let patch = restoration.patches.first().unwrap();
    assert_eq!(patch.bbox.map(f64::to_bits), expected_box.map(f64::to_bits));
    assert_eq!(patch.image, expected_patch);
}

struct CachedHarness {
    harness: RunningHarness,
    active: Arc<Active>,
    lost_gpu: Arc<LostGpu>,
    cache: Arc<DiskCache>,
    cache_dir: tempfile::TempDir,
}

async fn start_auto_gpu_harness<O, OFut, T, TFut>(
    ocr_handler: O,
    tx_handler: T,
) -> CachedHarness
where
    O: Fn(Value) -> OFut + Send + Sync + 'static,
    OFut: Future<Output = Reply> + Send + 'static,
    T: Fn(Value) -> TFut + Send + Sync + 'static,
    TFut: Future<Output = Reply> + Send + 'static,
{
    let cache_dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::new(cache_dir.path().to_path_buf()));
    let lost_gpu = Arc::new(LostGpu::default());
    let running = Running {
        detector: Actual::Gpu,
        ocr: Actual::Gpu,
        restorer: Some(Actual::Gpu),
        translator: Some(Actual::Cpu),
    };
    let active = build_active(Device::Auto, Device::Auto, Device::Auto, running, Arc::clone(&lost_gpu));
    let active_for_key = Arc::new(active.clone());

    let client = Arc::new(WorkerClient::new(Secret::new(), Secret::new()).unwrap());
    let secret = client.secret().expose().to_owned();
    let llama_key = client.llama_key().expose().to_owned();

    let workers = WorkerSet {
        detector: WorkerStub::start_python_handler(secret.clone(), "/detect", |body| async move {
            (StatusCode::OK, derive_detect_reply(&body, &json!({"device": "gpu"})))
        })
        .await,
        ocr: WorkerStub::start_python_handler(secret.clone(), "/recognize", ocr_handler).await,
        restorer: WorkerStub::start_python_handler(secret, "/restore", |body| async move {
            (StatusCode::OK, derive_restore_reply(&body, &json!({"device": "gpu"})))
        })
        .await,
        translator: WorkerStub::start_translator_handler(&llama_key, tx_handler).await,
    };

    let harness = build_harness(active, Some(Arc::clone(&cache)), client, workers);
    CachedHarness {
        harness,
        active: active_for_key,
        lost_gpu,
        cache,
        cache_dir,
    }
}

#[tokio::test]
async fn two_pages_at_once_keep_their_own_results_when_one_falls_back() {
    let ocr_calls = AtomicUsize::new(0);
    let (ocr_entered, mut ocr_events) = mpsc::unbounded_channel::<String>();
    let (unblock_ocr, ocr_wait) = oneshot::channel::<()>();
    let ocr_gate = Mutex::new(Some(ocr_wait));

    let (tx_entered, mut tx_events) = mpsc::unbounded_channel::<String>();
    let (unblock_tx, tx_wait) = oneshot::channel::<()>();
    let tx_gate = Mutex::new(Some(tx_wait));

    let ch = start_auto_gpu_harness(
        move |body| {
            let call = ocr_calls.fetch_add(1, Ordering::AcqRel);
            let arrived = ocr_entered.clone();
            let wait = if call == 0 { None } else { ocr_gate.lock().unwrap().take() };
            async move {
                let execution = if call == 0 {
                    json!({"device": "gpu"})
                } else {
                    let tag = decode_png_tag(body.get("image").and_then(Value::as_str).unwrap());
                    arrived.send(tag).unwrap();
                    if let Some(rx) = wait {
                        timed(rx).await.unwrap();
                    }
                    json!({"device": "cpu", "gpuLost": true})
                };
                (StatusCode::OK, derive_ocr_reply(&body, &execution))
            }
        },
        move |body| {
            let arrived = tx_entered.clone();
            let wait = tx_gate.lock().unwrap().take();
            async move {
                let reply = derive_translate_reply(&body);
                if let Some(rx) = wait {
                    let (region_id, _) = user_regions(&body).into_iter().next().unwrap();
                    arrived.send(region_id).unwrap();
                    timed(rx).await.unwrap();
                }
                (StatusCode::OK, reply)
            }
        },
    )
    .await;

    let first_req = tagged_page("alpha");
    let second_req = tagged_page("beta");
    let first_key = ch.harness.pipeline.cache_key(&ch.active, &first_req).unwrap();
    let second_key = ch.harness.pipeline.cache_key(&ch.active, &second_req).unwrap();
    assert_ne!(first_key, second_key);

    let first = ch.harness.jobs.submit(ch.harness.owner.clone(), first_req).unwrap();
    assert_eq!(timed(tx_events.recv()).await.unwrap(), derived_region_id("alpha"));

    let second = ch.harness.jobs.submit(ch.harness.owner.clone(), second_req).unwrap();
    assert_eq!(timed(ocr_events.recv()).await.unwrap(), "beta");

    assert_eq!(ch.harness.jobs.get(&ch.harness.owner, first.id).unwrap().status, Status::Running);
    assert_eq!(ch.harness.jobs.get(&ch.harness.owner, second.id).unwrap().status, Status::Running);
    assert_eq!(ch.harness.jobs.pending(), 2);

    unblock_ocr.send(()).unwrap();
    unblock_tx.send(()).unwrap();
    timed(ch.harness.jobs.wait_idle()).await;

    let first_snap = ch.harness.jobs.get(&ch.harness.owner, first.id).unwrap();
    let second_snap = ch.harness.jobs.get(&ch.harness.owner, second.id).unwrap();
    assert_eq!(first_snap.status, Status::Done, "{:?}", first_snap.error);
    assert_eq!(second_snap.status, Status::Done, "{:?}", second_snap.error);
    assert!(!first_snap.cached);
    assert!(!second_snap.cached);

    let first_page = first_snap.result.as_ref().unwrap();
    let second_page = second_snap.result.as_ref().unwrap();
    assert_page_matches_tag(first_page, "alpha");
    assert_page_matches_tag(second_page, "beta");
    assert_ne!(first_page.regions.first().unwrap().original, second_page.regions.first().unwrap().original);
    assert_ne!(first_page.regions.first().unwrap().translated, second_page.regions.first().unwrap().translated);
    assert_ne!(first_page.restoration, second_page.restoration);

    assert!(first_page.warnings.is_empty(), "GPU page must have no warnings: {:?}", first_page.warnings);
    assert!(second_page.warnings.iter().any(|w| w.en().contains("OCR")), "{:?}", second_page.warnings);

    assert!(ch.lost_gpu.lost(WorkerId::Ocr));
    assert!(!ch.lost_gpu.lost(WorkerId::Detector));
    assert!(!ch.lost_gpu.lost(WorkerId::Restorer));
    assert!(!ch.lost_gpu.lost(WorkerId::Translator));

    assert!(ch.harness.pipeline.cacheable(first_page));
    assert!(!ch.harness.pipeline.cacheable(second_page));
    let cached_first = ch.cache.get::<PageResult>(&first_key).unwrap().unwrap();
    assert_page_matches_tag(&cached_first, "alpha");
    assert_eq!(cached_first.warnings, Vec::new());
    assert!(ch.cache.get::<PageResult>(&second_key).unwrap().is_none());
    assert_eq!(std::fs::read_dir(ch.cache_dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn cancelling_while_the_cpu_takes_over_publishes_nothing() {
    let (ocr_entered, mut ocr_events) = mpsc::unbounded_channel::<String>();
    let (unblock_ocr, ocr_wait) = oneshot::channel::<()>();
    let ocr_gate = Mutex::new(Some(ocr_wait));

    let mut ch = start_auto_gpu_harness(
        move |body| {
            let arrived = ocr_entered.clone();
            let wait = ocr_gate.lock().unwrap().take();
            async move {
                let tag = decode_png_tag(body.get("image").and_then(Value::as_str).unwrap());
                arrived.send(tag).unwrap();
                if let Some(rx) = wait {
                    timed(rx).await.unwrap();
                }
                (StatusCode::OK, derive_ocr_reply(&body, &json!({"device": "cpu", "gpuLost": true})))
            }
        },
        |body| async move { (StatusCode::OK, derive_translate_reply(&body)) },
    )
    .await;

    let req = tagged_page("cancel");
    let key = ch.harness.pipeline.cache_key(&ch.active, &req).unwrap();

    let first = ch.harness.jobs.submit(ch.harness.owner.clone(), req.clone()).unwrap();
    assert_eq!(timed(ocr_events.recv()).await.unwrap(), "cancel");

    let cancelled = ch.harness.jobs.cancel(&ch.harness.owner, first.id).unwrap();
    assert_eq!(cancelled.status, Status::Cancelled);
    assert!(cancelled.result.is_none());
    assert_eq!(ch.harness.jobs.busy(), 1);

    unblock_ocr.send(()).unwrap();
    timed(ch.harness.jobs.wait_idle()).await;

    let after_cancel = ch.harness.jobs.get(&ch.harness.owner, first.id).unwrap();
    assert_eq!(after_cancel.status, Status::Cancelled);
    assert!(after_cancel.result.is_none());
    assert!(after_cancel.error.is_none());
    assert!(!after_cancel.cached);
    assert_eq!(ch.harness.jobs.translated(), 0);
    assert!(ch.harness.translator.calls.try_recv().is_err(), "translator must not be called for cancelled job");
    assert!(ch.harness.restorer.calls.try_recv().is_err(), "restorer must not be called for cancelled job");
    assert!(ch.cache.get::<PageResult>(&key).unwrap().is_none());
    assert_eq!(std::fs::read_dir(ch.cache_dir.path()).unwrap().count(), 0);

    let second = ch.harness.jobs.submit(ch.harness.owner.clone(), req).unwrap();
    assert_eq!(timed(ocr_events.recv()).await.unwrap(), "cancel");
    timed(ch.harness.jobs.wait_idle()).await;

    let done = ch.harness.jobs.get(&ch.harness.owner, second.id).unwrap();
    assert_eq!(done.status, Status::Done, "{:?}", done.error);
    assert!(!done.cached);
    assert!(done.error.is_none());
    let page = done.result.as_ref().unwrap();
    assert_page_matches_tag(page, "cancel");
    assert!(page.warnings.iter().any(|w| w.en().contains("OCR")), "{:?}", page.warnings);
    assert!(ch.lost_gpu.lost(WorkerId::Ocr));
    assert_eq!(ch.harness.jobs.translated(), 1);
    assert!(ch.harness.translator.calls.try_recv().is_ok());
    assert!(ch.harness.translator.calls.try_recv().is_err());
    assert!(ch.harness.restorer.calls.try_recv().is_ok());
    assert!(ch.harness.restorer.calls.try_recv().is_err());

    let still_cancelled = ch.harness.jobs.get(&ch.harness.owner, first.id).unwrap();
    assert_eq!(still_cancelled.status, Status::Cancelled);
    assert!(still_cancelled.result.is_none());
}

#[tokio::test]
async fn a_translation_that_fails_after_a_lost_gpu_leaves_no_page() {
    let fail_translator = Arc::new(AtomicBool::new(true));
    let fail_flag = Arc::clone(&fail_translator);

    let mut ch = start_auto_gpu_harness(
        |body| async move {
            (StatusCode::OK, derive_ocr_reply(&body, &json!({"device": "cpu", "gpuLost": true})))
        },
        move |body| {
            let should_fail = fail_flag.load(Ordering::Acquire);
            async move {
                if should_fail {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": {"message": "translator backend error"}}),
                    )
                } else {
                    (StatusCode::OK, derive_translate_reply(&body))
                }
            }
        },
    )
    .await;

    let req = tagged_page("retry");
    let key = ch.harness.pipeline.cache_key(&ch.active, &req).unwrap();
    let region_id = derived_region_id("retry");
    let expected_ocr = derived_ocr_text("retry", &region_id);

    let first = ch.harness.jobs.submit(ch.harness.owner.clone(), req.clone()).unwrap();
    timed(ch.harness.jobs.wait_idle()).await;

    let failed = ch.harness.jobs.get(&ch.harness.owner, first.id).unwrap();
    assert_eq!(failed.status, Status::Error);
    assert_eq!(failed.stage, Some(StageId::Translate));
    assert!(failed.result.is_none());
    assert!(!failed.cached);
    let err = failed.error.as_ref().unwrap();
    assert!(
        err.en().contains("Translation model") && err.en().contains("500"),
        "expected translation HTTP 500 error, got: {}",
        err.en()
    );
    assert!(ch.lost_gpu.lost(WorkerId::Ocr));
    assert_eq!(ch.harness.jobs.translated(), 0);
    assert!(ch.harness.restorer.calls.try_recv().is_err(), "restoration must not run after translation fails");
    assert!(ch.cache.get::<PageResult>(&key).unwrap().is_none());
    assert_eq!(std::fs::read_dir(ch.cache_dir.path()).unwrap().count(), 0);

    let first_tx_body = ch.harness.translator.calls.try_recv().unwrap();
    assert_eq!(user_regions(&first_tx_body), vec![(region_id.clone(), expected_ocr.clone())]);
    assert!(ch.harness.translator.calls.try_recv().is_err());

    fail_translator.store(false, Ordering::Release);
    let second = ch.harness.jobs.submit(ch.harness.owner.clone(), req).unwrap();
    timed(ch.harness.jobs.wait_idle()).await;

    let done = ch.harness.jobs.get(&ch.harness.owner, second.id).unwrap();
    assert_eq!(done.status, Status::Done, "{:?}", done.error);
    assert!(!done.cached);
    assert!(done.error.is_none());
    let page = done.result.as_ref().unwrap();
    assert_page_matches_tag(page, "retry");
    assert!(page.warnings.iter().any(|w| w.en().contains("OCR")), "{:?}", page.warnings);
    assert_eq!(page.regions.first().unwrap().translated, derived_translation(&expected_ocr));
    assert_eq!(ch.harness.jobs.translated(), 1);

    let retry_tx_body = ch.harness.translator.calls.try_recv().unwrap();
    assert_eq!(user_regions(&retry_tx_body), vec![(region_id, expected_ocr)]);
    assert!(ch.harness.translator.calls.try_recv().is_err());
    assert!(ch.harness.restorer.calls.try_recv().is_ok());
    assert!(ch.harness.restorer.calls.try_recv().is_err());
    assert!(ch.cache.get::<PageResult>(&key).unwrap().is_none());

    let still_failed = ch.harness.jobs.get(&ch.harness.owner, first.id).unwrap();
    assert_eq!(still_failed.status, Status::Error);
    assert!(still_failed.result.is_none());
}

const fn stage_of(worker: WorkerId) -> StageId {
    match worker {
        WorkerId::Detector => StageId::Detect,
        WorkerId::Ocr => StageId::Recognize,
        WorkerId::Translator => StageId::Translate,
        WorkerId::Restorer => StageId::Restore,
    }
}

async fn start_stage_500_harness(
    choice: Device,
    failing_worker: WorkerId,
    error_body: &Value,
) -> CachedHarness {
    let cache_dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::new(cache_dir.path().to_path_buf()));
    let lost_gpu = Arc::new(LostGpu::default());
    let running = Running {
        detector: Actual::Gpu,
        ocr: Actual::Gpu,
        restorer: Some(Actual::Gpu),
        translator: Some(Actual::Cpu),
    };
    let active = build_active(choice, choice, choice, running, Arc::clone(&lost_gpu));
    let active_for_key = Arc::new(active.clone());

    let client = Arc::new(WorkerClient::new(Secret::new(), Secret::new()).unwrap());
    let secret = client.secret().expose().to_owned();
    let llama_key = client.llama_key().expose().to_owned();

    let det_err = error_body.clone();
    let ocr_err = error_body.clone();
    let res_err = error_body.clone();
    let tx_err = error_body.clone();

    let workers = WorkerSet {
        detector: WorkerStub::start_python_handler(secret.clone(), "/detect", move |body| {
            let det_err = det_err.clone();
            async move {
                assert_ne!(decode_png_tag(body.get("image").and_then(Value::as_str).unwrap()), "");
                if failing_worker == WorkerId::Detector {
                    (StatusCode::INTERNAL_SERVER_ERROR, det_err)
                } else {
                    (StatusCode::OK, derive_detect_reply(&body, &json!({"device": "gpu"})))
                }
            }
        })
        .await,
        ocr: WorkerStub::start_python_handler(secret.clone(), "/recognize", move |body| {
            let ocr_err = ocr_err.clone();
            async move {
                assert_ne!(decode_png_tag(body.get("image").and_then(Value::as_str).unwrap()), "");
                if failing_worker == WorkerId::Ocr {
                    (StatusCode::INTERNAL_SERVER_ERROR, ocr_err)
                } else {
                    (StatusCode::OK, derive_ocr_reply(&body, &json!({"device": "gpu"})))
                }
            }
        })
        .await,
        restorer: WorkerStub::start_python_handler(secret, "/restore", move |body| {
            let res_err = res_err.clone();
            async move {
                assert_ne!(decode_png_tag(body.get("image").and_then(Value::as_str).unwrap()), "");
                assert_ne!(decode_png_tag(body.get("mask").and_then(Value::as_str).unwrap()), "");
                if failing_worker == WorkerId::Restorer {
                    (StatusCode::INTERNAL_SERVER_ERROR, res_err)
                } else {
                    (StatusCode::OK, derive_restore_reply(&body, &json!({"device": "gpu"})))
                }
            }
        })
        .await,
        translator: WorkerStub::start_translator_handler(&llama_key, move |body| {
            let tx_err = tx_err.clone();
            async move {
                assert_ne!(user_regions(&body), Vec::new());
                if failing_worker == WorkerId::Translator {
                    (StatusCode::INTERNAL_SERVER_ERROR, tx_err)
                } else {
                    (StatusCode::OK, derive_translate_reply(&body))
                }
            }
        })
        .await,
    };

    let harness = build_harness(active, Some(Arc::clone(&cache)), client, workers);
    CachedHarness {
        harness,
        active: active_for_key,
        lost_gpu,
        cache,
        cache_dir,
    }
}

fn assert_stopped_at_worker(harness: &mut RunningHarness, failing_worker: WorkerId, tag: &str) {
    let region_id = derived_region_id(tag);
    let expected_ocr = derived_ocr_text(tag, &region_id);

    let det_body = harness.detector.calls.try_recv().unwrap();
    assert_eq!(decode_png_tag(det_body.get("image").and_then(Value::as_str).unwrap()), tag);
    assert!(harness.detector.calls.try_recv().is_err());

    if failing_worker == WorkerId::Detector {
        assert!(harness.ocr.calls.try_recv().is_err(), "OCR must not be called after Detector 500");
        assert!(harness.translator.calls.try_recv().is_err(), "Translator must not be called after Detector 500");
        assert!(harness.restorer.calls.try_recv().is_err(), "Restorer must not be called after Detector 500");
        return;
    }

    let ocr_body = harness.ocr.calls.try_recv().unwrap();
    assert_eq!(decode_png_tag(ocr_body.get("image").and_then(Value::as_str).unwrap()), tag);
    let ocr_ids: Vec<&str> = ocr_body
        .get("regions")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|r| r.get("id").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(ocr_ids, vec![region_id.as_str()]);
    assert!(harness.ocr.calls.try_recv().is_err());

    if failing_worker == WorkerId::Ocr {
        assert!(harness.translator.calls.try_recv().is_err(), "Translator must not be called after OCR 500");
        assert!(harness.restorer.calls.try_recv().is_err(), "Restorer must not be called after OCR 500");
        return;
    }

    let tx_body = harness.translator.calls.try_recv().unwrap();
    assert_eq!(user_regions(&tx_body), vec![(region_id.clone(), expected_ocr)]);
    assert!(harness.translator.calls.try_recv().is_err());

    if failing_worker == WorkerId::Translator {
        assert!(harness.restorer.calls.try_recv().is_err(), "Restorer must not be called after Translator 500");
        return;
    }

    let res_body = harness.restorer.calls.try_recv().unwrap();
    assert_eq!(decode_png_tag(res_body.get("image").and_then(Value::as_str).unwrap()), tag);
    assert_eq!(
        decode_png_tag(res_body.get("mask").and_then(Value::as_str).unwrap()),
        format!("mask:{tag}")
    );
    let res_ids: Vec<&str> = res_body
        .get("regions")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|r| r.get("id").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(res_ids, vec![region_id.as_str()]);
    assert!(harness.restorer.calls.try_recv().is_err());
}

#[tokio::test]
async fn image_worker_http_500_gpu_failed_maps_to_gpu_failed_text_in_both_languages() {
    for choice in [Device::Gpu, Device::Auto] {
        for target in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
            let mut ch = start_stage_500_harness(choice, target, &json!({"error": "gpu-failed"})).await;
            let tag = format!("page-{}-{choice:?}", target.log_name());
            let req = tagged_page(&tag);
            let key = ch.harness.pipeline.cache_key(&ch.active, &req).unwrap();

            let job = ch.harness.jobs.submit(ch.harness.owner.clone(), req).unwrap();
            timed(ch.harness.jobs.wait_idle()).await;

            let snapshot = ch.harness.jobs.get(&ch.harness.owner, job.id).unwrap();
            assert_eq!(snapshot.status, Status::Error, "{target:?} {choice:?}");
            assert_eq!(snapshot.stage, Some(stage_of(target)), "{target:?} {choice:?}");
            assert!(snapshot.result.is_none(), "{target:?} {choice:?}");
            assert!(!snapshot.cached, "{target:?} {choice:?}");
            assert_eq!(ch.harness.jobs.translated(), 0, "{target:?} {choice:?}");

            let err = snapshot.error.as_ref().unwrap();
            let expected = Msg::capture(|| say(&Text::GpuFailed { name: arg(&target.name()) }));
            assert_eq!(err, &expected, "{target:?} {choice:?}");
            for lang in [Lang::Vi, Lang::En] {
                let shown = err.in_lang(lang);
                let stage = i18n::render_in(lang, || target.name());
                assert!(shown.contains(&stage), "{target:?} {choice:?} {lang:?}: missing '{stage}' in '{shown}'");
                assert!(shown.contains("GPU"), "{target:?} {choice:?} {lang:?}: missing 'GPU' in '{shown}'");
                assert!(!shown.contains("HTTP 500"), "{target:?} {choice:?} {lang:?}: '{shown}'");
                assert!(!shown.contains("gpu-failed"), "{target:?} {choice:?} {lang:?}: '{shown}'");
            }
            assert_ne!(
                err.in_lang(Lang::Vi),
                err.in_lang(Lang::En),
                "{target:?} {choice:?}: Vietnamese and English texts must differ"
            );

            assert_stopped_at_worker(&mut ch.harness, target, &tag);
            assert!(ch.cache.get::<PageResult>(&key).unwrap().is_none(), "{target:?} {choice:?}: nothing cached");
            assert_eq!(std::fs::read_dir(ch.cache_dir.path()).unwrap().count(), 0, "{target:?} {choice:?}");
            assert_eq!(ch.lost_gpu.bits(), 0, "{target:?} {choice:?}: LostGpu must not be marked");
        }
    }
}

#[tokio::test]
async fn translator_http_500_gpu_failed_does_not_produce_gpu_failed_text() {
    let cases = [
        ("plain", json!({"error": "gpu-failed"})),
        ("nested", json!({"error": {"code": 500, "message": "gpu-failed", "type": "server_error"}})),
    ];

    for (label, error_body) in cases {
        let mut ch = start_stage_500_harness(Device::Gpu, WorkerId::Translator, &error_body).await;
        let tag = format!("page-{label}");
        let req = tagged_page(&tag);
        let key = ch.harness.pipeline.cache_key(&ch.active, &req).unwrap();

        let job = ch.harness.jobs.submit(ch.harness.owner.clone(), req).unwrap();
        timed(ch.harness.jobs.wait_idle()).await;

        let snapshot = ch.harness.jobs.get(&ch.harness.owner, job.id).unwrap();
        assert_eq!(snapshot.status, Status::Error, "{label}");
        assert_eq!(snapshot.stage, Some(StageId::Translate), "{label}");
        assert!(snapshot.result.is_none(), "{label}");
        assert!(!snapshot.cached, "{label}");
        assert_eq!(ch.harness.jobs.translated(), 0, "{label}");

        let err = snapshot.error.as_ref().unwrap();
        let gpu_failed = Msg::capture(|| say(&Text::GpuFailed { name: arg(&WorkerId::Translator.name()) }));
        assert_ne!(err, &gpu_failed, "{label}: translator must not produce Text::GpuFailed");
        for lang in [Lang::Vi, Lang::En] {
            let shown = err.in_lang(lang);
            assert!(shown.contains("HTTP 500: gpu-failed"), "{label} {lang:?}: '{shown}'");
            assert!(!shown.contains("GPU"), "{label} {lang:?}: '{shown}'");
        }
        assert!(err.in_lang(Lang::Vi).contains("Model dịch"), "{label}: {}", err.in_lang(Lang::Vi));
        assert!(err.in_lang(Lang::En).contains("Translation model"), "{label}: {}", err.in_lang(Lang::En));

        assert_stopped_at_worker(&mut ch.harness, WorkerId::Translator, &tag);
        assert!(ch.cache.get::<PageResult>(&key).unwrap().is_none(), "{label}: nothing cached");
        assert_eq!(std::fs::read_dir(ch.cache_dir.path()).unwrap().count(), 0, "{label}");
        assert_eq!(ch.lost_gpu.bits(), 0, "{label}: LostGpu must not be marked");
    }
}

#[tokio::test]
async fn image_worker_other_http_500_messages_keep_stage_http_500_format() {
    let messages = ["out of memory", "gpu failed", "gpu-failed-extra"];

    for target in [WorkerId::Detector, WorkerId::Ocr, WorkerId::Restorer] {
        for (index, message) in messages.into_iter().enumerate() {
            let mut ch = start_stage_500_harness(Device::Gpu, target, &json!({"error": message})).await;
            let tag = format!("page-{}-{index}", target.log_name());
            let req = tagged_page(&tag);
            let key = ch.harness.pipeline.cache_key(&ch.active, &req).unwrap();

            let job = ch.harness.jobs.submit(ch.harness.owner.clone(), req).unwrap();
            timed(ch.harness.jobs.wait_idle()).await;

            let snapshot = ch.harness.jobs.get(&ch.harness.owner, job.id).unwrap();
            assert_eq!(snapshot.status, Status::Error, "{target:?} {message}");
            assert_eq!(snapshot.stage, Some(stage_of(target)), "{target:?} {message}");
            assert!(snapshot.result.is_none(), "{target:?} {message}");
            assert!(!snapshot.cached, "{target:?} {message}");
            assert_eq!(ch.harness.jobs.translated(), 0, "{target:?} {message}");

            let err = snapshot.error.as_ref().unwrap();
            let expected = Msg::capture(|| format!("{}: HTTP 500: {message}", target.name()));
            assert_eq!(err, &expected, "{target:?} {message}");
            for lang in [Lang::Vi, Lang::En] {
                let stage = i18n::render_in(lang, || target.name());
                assert_eq!(
                    err.in_lang(lang),
                    format!("{stage}: HTTP 500: {message}"),
                    "{target:?} {message} {lang:?}"
                );
            }

            assert_stopped_at_worker(&mut ch.harness, target, &tag);
            assert!(ch.cache.get::<PageResult>(&key).unwrap().is_none(), "{target:?} {message}: nothing cached");
            assert_eq!(std::fs::read_dir(ch.cache_dir.path()).unwrap().count(), 0, "{target:?} {message}");
            assert_eq!(ch.lost_gpu.bits(), 0, "{target:?} {message}: LostGpu must not be marked");
        }
    }
}
