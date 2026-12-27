//! Pipeline replay against captured worker responses (`tests/golden/pipeline.json`).
//! Every request body sent to a worker and every result must match, except the
//! differences, which are asserted here explicitly.
#![expect(clippy::unwrap_used, clippy::panic, reason = "test harness: a broken fixture must abort the test at once")]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use manga_lens_core::api;
use manga_lens_core::gguf::{Gguf, Stamp};
use manga_lens_core::identity::{Actual, Running};
use manga_lens_core::jobs::{Generation, Jobs, Owner, Status};
use manga_lens_core::pipeline::{Active, ActiveTranslator, ImagePipeline, Ports};
use manga_lens_core::settings::{Detector, Device, Ocr, SCHEMA_VERSION, Settings, Stage, Translator, TranslatorOptions};
use manga_lens_core::workers::{Secret, WorkerClient, proof};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn golden() -> Value {
    serde_json::from_str(include_str!("../../../tests/golden/pipeline.json")).unwrap()
}

/// JSON equality with numbers compared as f64 and object keys in any order.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w))),
        _ => a == b,
    }
}

struct Replay {
    routes: Value,
    requests: Mutex<Vec<(String, Value)>>,
    /// This run's worker secret, to answer `/health` with its proof like a real worker.
    secret: String,
}

async fn answer(State(replay): State<Arc<Replay>>, request: Request) -> Response {
    let route = request.uri().path().to_owned();
    if route == "/health" {
        // The identity check before each worker request; Node had none, so it is not compared.
        let nonce = request.headers().get(proof::NONCE_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
        let mut response = axum::Json(json!({"ready": true})).into_response();
        response.headers_mut().insert(proof::PROOF_HEADER, proof::sign(&replay.secret, &nonce).parse().unwrap());
        return response;
    }
    let body = to_bytes(request.into_body(), 64 * 1024 * 1024).await.unwrap();
    replay.requests.lock().unwrap().push((route.clone(), serde_json::from_slice(&body).unwrap()));
    match replay.routes.get(&route) {
        Some(canned) => {
            let status = StatusCode::from_u16(u16::try_from(canned["status"].as_u64().unwrap()).unwrap()).unwrap();
            let mut answered = canned["json"].clone();
            // Workers report the device that ran each
            // request; the recorded fixtures have none. The replay runs the image stages on the CPU.
            if matches!(route.as_str(), "/detect" | "/recognize" | "/restore")
                && let Some(object) = answered.as_object_mut()
                && !object.contains_key("execution")
            {
                object.insert("execution".to_owned(), json!({"device": "cpu"}));
            }
            (status, axum::Json(answered)).into_response()
        }
        None => (StatusCode::NOT_FOUND, axum::Json(json!({"error": "Not found."}))).into_response(),
    }
}

fn settings(restoration: bool) -> Settings {
    Settings {
        schema_version: SCHEMA_VERSION,
        translator: Some(Translator {
            gguf: Gguf { path: PathBuf::from("C:/m.gguf"), sha256: "0".repeat(64), stamp: Stamp { bytes: 1, modified_ns: None, created_ns: None }, context_length: 8192 },
            // Node captured with maxTokens 4096 and temperature 0.2.
            options: TranslatorOptions::for_model(Device::Auto, 8192),
        }),
        detector: Stage { model: Detector::PpOcrV6Small, device: Device::Auto },
        ocr: Stage { model: Ocr::MangaOcr, device: Device::Auto },
        restoration,
        restorer_device: Device::Auto,
    }
}

/// Runs one captured case through the Rust job queue and pipeline.
async fn replay(case: &Value, input: &Value) -> (Vec<(String, Value)>, Status, Value, Option<String>) {
    let secret = Secret::new();
    let replay = Arc::new(Replay { routes: case["routes"].clone(), requests: Mutex::new(Vec::new()), secret: secret.expose().to_owned() });
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(axum::serve(listener, Router::new().fallback(answer).with_state(Arc::clone(&replay))).into_future());

    let client = Arc::new(WorkerClient::new(secret, Secret::new()).unwrap());
    // The replay server runs in this test process; an unregistered port gets nothing.
    client.register(port, std::process::id());
    let pipeline = ImagePipeline::new(client, Ports { detector: port, ocr: port, restorer: port, translator: port });
    let device = Actual::Gpu;
    let settings = settings(case["restoration"].as_bool().unwrap());
    let running = Running { detector: Actual::Cpu, ocr: Actual::Cpu, restorer: settings.restoration.then_some(Actual::Cpu), translator: Some(device) };
    let translator = ActiveTranslator::Local { translator: settings.translator.clone().unwrap(), device };
    pipeline.set_active(Some(Active { settings, running, bundle: "bundle".to_owned(), translator, lost_gpu: Arc::default() }));
    let jobs = Jobs::new(pipeline, None, Generation::default(), CancellationToken::new());
    let owner = Owner { session: "s".to_owned(), client: "c".to_owned() };
    let body = json!({"image": input["image"], "sourceLanguage": input["sourceLanguage"], "targetLanguage": input["targetLanguage"], "translator": {"mode": "local"}});
    let page = api::parse(body.to_string().as_bytes()).unwrap();
    assert_eq!((page.width, page.height), (640, 900), "the size came from the image header, as Node was told");
    let id = jobs.submit(owner.clone(), page).unwrap().id;
    for _ in 0..500 {
        let snapshot = jobs.get(&owner, id).unwrap();
        if matches!(snapshot.status, Status::Done | Status::Error | Status::Cancelled) {
            server.abort();
            // What the extension receives: the wire form, texts in the current language.
            let wire = serde_json::to_value(snapshot.wire(manga_lens_core::i18n::current())).unwrap();
            let result = wire.get("result").cloned().unwrap_or(Value::Null);
            let requests = replay.requests.lock().unwrap().clone();
            return (requests, snapshot.status, result, snapshot.error.as_ref().map(|message| message.get().to_owned()));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} did not finish", case["name"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_pipeline_matches_the_node_pipeline() {
    let fixture = golden();
    let mut checked = Vec::new();
    let mut bodies = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let (requests, status, result, error) = replay(case, &fixture["input"]).await;

        let expected: Vec<(String, Value)> = case["requests"].as_array().unwrap().iter().map(|r| (r["route"].as_str().unwrap().to_owned(), r["body"].clone())).collect();
        let routes = |list: &[(String, Value)]| list.iter().map(|(route, _)| route.clone()).collect::<Vec<_>>();
        assert_eq!(routes(&requests), routes(&expected), "{name}: same workers called in the same order");
        for ((route, actual), (_, wanted)) in requests.iter().zip(&expected) {
            assert!(same(actual, wanted), "{name} {route}\nrust: {actual}\nnode: {wanted}");
            bodies += 1;
        }

        if case["ok"] == true {
            assert_eq!(status, Status::Done, "{name}: {error:?}");
            // Intended: `pipeline` (module setup) and the raw `ocr` object are no longer returned.
            let mut wanted = case["result"].clone();
            let object = wanted.as_object_mut().unwrap();
            object.remove("pipeline");
            object.remove("ocr");
            assert!(same(&result, &wanted), "{name}\nrust: {result}\nnode: {wanted}");
        } else {
            assert_eq!(status, Status::Error, "{name}");
            let (actual, wanted) = (error.unwrap(), case["error"].as_str().unwrap().to_owned());
            if name == "ocr-http-error" {
                // Intended: the worker's own message is shown, not just "HTTP 500".
                assert!(actual.contains(&wanted) && actual.contains("Bộ đọc ảnh gặp lỗi"), "{name}: {actual}");
            } else {
                assert_eq!(actual, wanted, "{name}");
            }
        }
        checked.push(name.to_owned());
    }
    assert_eq!(checked, ["full", "restoration-off", "no-text", "missing-mask", "ocr-contract", "ocr-http-error"]);
    assert_eq!(bodies, 15, "every request body was compared");
}
