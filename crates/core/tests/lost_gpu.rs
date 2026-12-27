//! `LostGpu` tracking and `ImagePipeline` auto-device GPU-loss marking.
#![expect(clippy::unwrap_used, reason = "test harness: a broken fixture must abort the test at once")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::{Json, Router, routing::post};
use manga_lens_core::api::{Format, PageRequest};
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::identity::{Actual, Running};
use manga_lens_core::jobs::{Generation, Jobs, Owner, Pipeline, Status, TranslatorView};
use manga_lens_core::language::{Language, SourceLanguage};
use manga_lens_core::pipeline::{Active, ActiveTranslator, ImagePipeline, PageResult, Ports};
use manga_lens_core::settings::{
    Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions,
};
use manga_lens_core::workers::{LostGpu, SECRET_HEADER, Secret, WorkerClient, WorkerId, proof};
use serde_json::{Value, json};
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (record, calls) = mpsc::unbounded_channel();
        let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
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
                    let replies = Arc::clone(&replies);
                    let record = record.clone();
                    let post_secret = post_secret.clone();
                    async move {
                        assert_eq!(
                            headers.get(SECRET_HEADER).and_then(|v| v.to_str().ok()),
                            Some(post_secret.as_str())
                        );
                        record.send(body).unwrap();
                        let (status, value, gate) = replies.lock().unwrap().pop_front().unwrap();
                        if let Some(gate) = gate {
                            drop(gate.await);
                        }
                        (status, Json(value))
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { port, calls, task }
    }

    async fn start_translator(
        llama_key: String,
        replies: impl IntoIterator<Item = Reply>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (record, calls) = mpsc::unbounded_channel();
        let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
        let expected_auth = format!("Bearer {llama_key}");
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let replies = Arc::clone(&replies);
                let record = record.clone();
                let expected_auth = expected_auth.clone();
                async move {
                    assert_eq!(
                        headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()),
                        Some(expected_auth.as_str())
                    );
                    record.send(body).unwrap();
                    let (status, value) = replies.lock().unwrap().pop_front().unwrap();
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

    let detector = WorkerStub::start_python_gated(secret.clone(), "/detect", detect_replies).await;
    let ocr = WorkerStub::start_python(secret.clone(), "/recognize", ocr_replies).await;
    let restorer = WorkerStub::start_python(secret, "/restore", restore_replies).await;
    let translator = WorkerStub::start_translator(llama_key, tx_replies).await;

    let pid = std::process::id();
    for port in [detector.port, ocr.port, restorer.port, translator.port] {
        client.register(port, pid);
    }

    let ports = Ports {
        detector: detector.port,
        ocr: ocr.port,
        restorer: restorer.port,
        translator: translator.port,
    };
    let pipeline = Arc::new(ImagePipeline::new(client, ports));
    pipeline.set_active(Some(active));
    let jobs = Jobs::new(Arc::clone(&pipeline), None, Generation::default(), CancellationToken::new());
    let owner = Owner { session: "s".to_owned(), client: "c".to_owned() };

    RunningHarness {
        pipeline,
        jobs,
        owner,
        detector,
        ocr,
        restorer,
        translator,
    }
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
