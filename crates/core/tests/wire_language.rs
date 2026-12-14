//! Tests for per-language wire serialization of job snapshots and cached page
//! results (`Msg` serde and `Snapshot::wire`).

use manga_lens_core::cache::{CACHE_SCHEMA_VERSION, Key};
use manga_lens_core::i18n::{self, Lang, Msg};
use manga_lens_core::jobs::{Generation, JobError, JobInput, Jobs, Owner, Pipeline, StageId, Stages, TranslatorView};
use manga_lens_core::pipeline::PageResult;
use manga_lens_core::text::{self, Text};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Page {
    width: u32,
}

struct Input {
    translator: TranslatorView,
}

impl Input {
    const fn local() -> Self {
        Self { translator: TranslatorView::Local }
    }
}

impl JobInput for Input {
    fn translator(&self) -> &TranslatorView {
        &self.translator
    }
}

struct FakePipeline;

impl Pipeline for FakePipeline {
    type Input = Input;
    type Output = Page;
    type Config = ();

    fn config(&self) -> Option<()> {
        Some(())
    }

    fn translator_view(&self, (): &()) -> TranslatorView {
        TranslatorView::Local
    }

    fn cache_key(&self, (): &(), _: &Input) -> Option<Key> {
        None
    }

    fn usable(&self, _: &Input, _: &Page) -> bool {
        true
    }

    fn weight(&self, _: &Page) -> usize {
        0
    }

    async fn run(&self, (): (), _: Input, stages: &Stages) -> Result<Page, JobError> {
        stages.run(StageId::Detect, Msg::text(&Text::FindingText), async { Ok(()) }).await?;
        Ok(Page { width: 1 })
    }
}

#[test]
fn failed_job_snapshot_wire_renders_label_and_error_in_requested_language() {
    i18n::set(Lang::Vi);
    let jobs = Jobs::new(FakePipeline, None, Generation::default(), CancellationToken::new());
    let owner = Owner {
        session: "s1".to_owned(),
        client: "c1".to_owned(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let id = {
        let _inside = runtime.enter();
        jobs.submit(owner.clone(), Input::local()).unwrap().id
    };
    drop(runtime);

    let snapshot = jobs.get(&owner, id).unwrap();

    i18n::set(Lang::Vi);
    let en = serde_json::to_value(snapshot.wire(Lang::En)).unwrap();
    assert_eq!(en["status"], "error");
    assert_eq!(en["label"], text::render(Lang::En, &Text::SomethingWentWrong));
    assert_eq!(
        en["error"],
        text::render(Lang::En, &Text::TaskStoppedBeforeFinishedTranslateImage)
    );

    i18n::set(Lang::Vi);
    let vi = serde_json::to_value(snapshot.wire(Lang::Vi)).unwrap();
    assert_eq!(vi["status"], "error");
    assert_eq!(vi["label"], text::render(Lang::Vi, &Text::SomethingWentWrong));
    assert_eq!(
        vi["error"],
        text::render(Lang::Vi, &Text::TaskStoppedBeforeFinishedTranslateImage)
    );
}

#[test]
fn page_result_with_msg_warnings_round_trips_and_rejects_invalid_shapes() {
    i18n::set(Lang::Vi);
    assert_eq!(CACHE_SCHEMA_VERSION, "modules-v12-rust");

    let catalog_warning = Msg::text(&Text::TextDetectionFoundNoTextYou);
    let worker_warning = Msg::capture(|| "Worker warning".to_owned());

    let input = json!({
        "regions": [],
        "warnings": [catalog_warning, worker_warning],
    });
    let page: PageResult = serde_json::from_value(input).unwrap();
    let encoded = serde_json::to_value(&page).unwrap();
    let round_tripped: PageResult = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(round_tripped, page);

    assert_eq!(
        encoded["warnings"][0]["vi"],
        text::render(Lang::Vi, &Text::TextDetectionFoundNoTextYou)
    );
    assert_eq!(
        encoded["warnings"][0]["en"],
        text::render(Lang::En, &Text::TextDetectionFoundNoTextYou)
    );
    assert_eq!(encoded["warnings"][1]["vi"], "Worker warning");
    assert_eq!(encoded["warnings"][1]["en"], "Worker warning");

    let missing_en = json!({
        "regions": [],
        "warnings": [{ "vi": "Cảnh báo thiếu tiếng Anh" }],
    });
    assert!(serde_json::from_value::<PageResult>(missing_en).is_err());

    let plain_string = json!({
        "regions": [],
        "warnings": ["Plain string warning"],
    });
    assert!(serde_json::from_value::<PageResult>(plain_string).is_err());
}

#[test]
fn serialize_in_scope_is_restored_after_use_and_after_panic() {
    let msg = Msg::text(&Text::Cancelled);

    let in_scope = i18n::serialize_in(Lang::En, || serde_json::to_value(&msg).unwrap());
    assert_eq!(in_scope, json!("Cancelled."));

    let after_use = serde_json::to_value(&msg).unwrap();
    let after_use_obj = after_use.as_object().unwrap();
    assert_eq!(after_use_obj.len(), 2);
    assert_eq!(
        after_use_obj.get("vi"),
        Some(&json!(text::render(Lang::Vi, &Text::Cancelled)))
    );
    assert_eq!(after_use_obj.get("en"), Some(&json!("Cancelled.")));

    let panicked = std::panic::catch_unwind(|| i18n::serialize_in(Lang::En, || panic!("boom")));
    assert!(panicked.is_err());

    let after_panic = serde_json::to_value(&msg).unwrap();
    let after_panic_obj = after_panic.as_object().unwrap();
    assert_eq!(after_panic_obj.len(), 2);
    assert!(after_panic_obj.contains_key("vi"));
    assert!(after_panic_obj.contains_key("en"));
}
