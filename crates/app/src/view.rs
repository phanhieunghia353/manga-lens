//! What the window shows, as plain data: the form's fields to and from a core
//! [`Draft`], and the texts of the Save bar and the status strip. No Slint
//! types here, so every rule is unit-tested without opening a window.

use serde_json::Value;
use manga_lens_core::text::{Text, arg, say};
use std::path::PathBuf;

use manga_lens_core::api_budget::{BudgetError, Usage};
use manga_lens_core::api_config::{ApiDraft, KeyIntent, Mode, Provider};
use manga_lens_core::api_key::ApiUrl;
use manga_lens_core::gguf::Header;
use manga_lens_core::i18n::{self, Msg};
use manga_lens_core::identity::Actual;
use manga_lens_core::language::Language;
use manga_lens_core::preferences::{Interface, READABLE, Theme};
use manga_lens_core::settings::{Changes, Detector, Device, Draft, Field, Issue, Ocr, Stage, TranslatorOptions};
use manga_lens_core::workers::{Load, TranslatorDevice, WorkerId};

/// Segment order of every device control: Tự động, CPU, GPU.
pub const DEVICES: [Device; 3] = [Device::Auto, Device::Cpu, Device::Gpu];
/// Order of the detector list.
pub const DETECTORS: [Detector; 2] = [Detector::PpOcrV6Small, Detector::Ctd];
/// Order of the OCR list.
pub const OCRS: [Ocr; 3] = [Ocr::NarR16, Ocr::CharSpotSmall, Ocr::MangaOcr];
/// Segment order of the two translation modes.
const MODES: [Mode; 2] = [Mode::Local, Mode::Api];
/// Form codes for an unchanged, replaced or removed key.
const KEY_INTENTS: [KeyIntent; 3] = [KeyIntent::Keep, KeyIntent::Replace, KeyIntent::Forget];

fn index_of<T: PartialEq>(list: &[T], item: &T) -> i32 {
    list.iter().position(|candidate| candidate == item).and_then(|index| i32::try_from(index).ok()).unwrap_or(0)
}

fn at<T: Copy>(list: &[T], index: i32) -> Option<T> {
    usize::try_from(index).ok().and_then(|index| list.get(index).copied())
}

/// The provider selected at this index in the form.
#[must_use]
pub fn provider_at(index: i32) -> Option<Provider> {
    at(&Provider::ALL, index)
}

/// The editable fields exactly as the window holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    pub translator_device: i32,
    pub detector: i32,
    pub detector_device: i32,
    pub ocr: i32,
    pub ocr_device: i32,
    pub restoration: bool,
    pub restorer_device: i32,
    pub context_size: String,
    pub max_tokens: String,
    pub temperature: String,
    /// Selected translation mode.
    pub translator_mode: i32,
    /// Provider list index, in `Provider::ALL` order.
    pub api_provider: i32,
    /// Chat completions address as entered.
    pub api_url: String,
    /// Model ID as entered.
    pub api_model: String,
    /// Maximum output tokens for one API request as entered.
    pub api_max_tokens: String,
    /// Optional daily token cap as entered.
    pub api_cap: String,
    /// The intended operation on the key, without its value.
    pub api_key_intent: i32,
}

/// A whole number typed by the user (dots and spaces as thousands separators allowed).
fn whole(text: &str) -> Option<u32> {
    let digits: String = text.chars().filter(|c| !matches!(c, '.' | ' ' | '\u{a0}')).collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A decimal typed with a comma (Vietnamese) or a dot.
fn decimal(text: &str) -> Option<f64> {
    let value: f64 = text.trim().replace(',', ".").parse().ok()?;
    value.is_finite().then_some(value)
}

/// `0.2` shown as `0,2` in Vietnamese, `0.2` in English.
#[must_use]
pub fn show_decimal(value: f64) -> String {
    format!("{value}").replace('.', &i18n::decimal_separator().to_string())
}

impl Form {
    /// Formats saved choices as editable fields.
    #[must_use]
    pub fn from_draft(draft: &Draft) -> Self {
        let options = draft.translator;
        Self {
            translator_device: index_of(&DEVICES, &options.device),
            detector: index_of(&DETECTORS, &draft.detector.model),
            detector_device: index_of(&DEVICES, &draft.detector.device),
            ocr: index_of(&OCRS, &draft.ocr.model),
            ocr_device: index_of(&DEVICES, &draft.ocr.device),
            restoration: draft.restoration,
            restorer_device: index_of(&DEVICES, &draft.restorer_device),
            context_size: options.context_size.to_string(),
            max_tokens: options.max_tokens.to_string(),
            temperature: show_decimal(options.temperature),
            translator_mode: index_of(&MODES, &draft.mode),
            api_provider: index_of(&Provider::ALL, &draft.api.provider),
            api_url: draft.api.url.clone(),
            api_model: draft.api.model.clone(),
            api_max_tokens: draft.api.max_tokens.to_string(),
            api_cap: draft.api.daily_cap.map(|cap| cap.to_string()).unwrap_or_default(),
            api_key_intent: index_of(&KEY_INTENTS, &draft.api.key),
        }
    }

    /// The draft these fields describe, plus problems to show under the fields.
    /// A field that does not parse keeps the saved value in the draft and gets an issue.
    #[must_use]
    pub fn to_draft(&self, gguf: Option<PathBuf>, fallback: &Draft) -> (Draft, Vec<Issue>) {
        let mode = at(&MODES, self.translator_mode).unwrap_or(fallback.mode);
        let mut parse_issues = Vec::new();
        let mut issue = |field, text: Text| parse_issues.push(Issue { field, message: Msg::text(&text) });
        let old = fallback.translator;
        let context_size = whole(&self.context_size).unwrap_or_else(|| {
            issue(Field::ContextSize, Text::EnterWholeNumberExample);
            old.context_size
        });
        let max_tokens = whole(&self.max_tokens).unwrap_or_else(|| {
            issue(Field::MaxTokens, Text::EnterWholeNumberExample2);
            old.max_tokens
        });
        let temperature = decimal(&self.temperature).unwrap_or_else(|| {
            issue(Field::Temperature, Text::EnterNumberExample);
            old.temperature
        });
        // A field of the hidden tab that does not parse is an unsaved edit there:
        // it blocks Save with one message under the mode switch, never silently.
        let hidden_local_unparsed = mode == Mode::Api && !parse_issues.is_empty();
        if mode == Mode::Api {
            parse_issues.clear();
        }
        let mut hidden_api_unparsed = false;
        let cap = self.api_cap.trim();
        let daily_cap = match cap.parse::<u64>() {
            _ if cap.is_empty() => None,
            Ok(value) if value > 0 && !cap.starts_with('+') => Some(value),
            _ => {
                if mode == Mode::Api {
                    parse_issues.push(Issue {
                        field: Field::ApiCap,
                        message: Msg::text(&Text::EnterWholeNumberExampleLeaveEmpty),
                    });
                } else {
                    hidden_api_unparsed = true;
                }
                fallback.api.daily_cap
            }
        };
        let api_max_tokens = whole(&self.api_max_tokens).unwrap_or_else(|| {
            if mode == Mode::Api {
                parse_issues.push(Issue {
                    field: Field::ApiMaxTokens,
                    message: Msg::text(&Text::EnterWholeNumberExample),
                });
            } else {
                hidden_api_unparsed = true;
            }
            fallback.api.max_tokens
        });
        let draft = Draft {
            mode,
            api: ApiDraft {
                provider: provider_at(self.api_provider).unwrap_or(fallback.api.provider),
                url: self.api_url.clone(),
                model: self.api_model.clone(),
                max_tokens: api_max_tokens,
                daily_cap,
                key: at(&KEY_INTENTS, self.api_key_intent).unwrap_or(fallback.api.key),
            },
            gguf,
            translator: TranslatorOptions {
                device: at(&DEVICES, self.translator_device).unwrap_or(old.device),
                context_size,
                max_tokens,
                temperature,
            },
            detector: Stage {
                model: at(&DETECTORS, self.detector).unwrap_or(fallback.detector.model),
                device: at(&DEVICES, self.detector_device).unwrap_or(fallback.detector.device),
            },
            ocr: Stage { model: at(&OCRS, self.ocr).unwrap_or(fallback.ocr.model), device: at(&DEVICES, self.ocr_device).unwrap_or(fallback.ocr.device) },
            restoration: self.restoration,
            restorer_device: at(&DEVICES, self.restorer_device).unwrap_or(fallback.restorer_device),
        };
        let mut issues = draft.issues();
        // A field that did not parse reports that, not a range problem about the old value.
        issues.retain(|issue| !parse_issues.iter().any(|parsed| parsed.field == issue.field));
        issues.extend(parse_issues);
        if hidden_local_unparsed || hidden_api_unparsed {
            issues.push(Issue { field: Field::Mode, message: hidden_tab_unparsed(mode) });
        }
        (draft, issues)
    }
}

/// The issue [`Form::to_draft`] adds for a field of the hidden tab that does not parse.
#[must_use]
pub fn is_hidden_tab_unparsed(issue: &Issue) -> bool {
    issue.field == Field::Mode && (issue.message == hidden_tab_unparsed(Mode::Api) || issue.message == hidden_tab_unparsed(Mode::Local))
}

fn hidden_tab_unparsed(mode: Mode) -> Msg {
    match mode {
        Mode::Api => Msg::text(&Text::LocalModelTabHasFieldNot),
        Mode::Local => Msg::text(&Text::YourApiTabHasFieldNot),
    }
}

/// Today's API usage caption and whether it should be shown in caution tone.
#[must_use]
pub fn api_usage(usage: Usage) -> (String, bool) {
    let n = usage.used;
    // Budget::usage represents an unreadable ledger with this sentinel.
    if n == u64::MAX && usage.estimated && usage.held == 0 {
        return (BudgetError::Unreadable.to_string(), true);
    }
    let caption = if usage.estimated {
        say(&Text::AboutTokensUsedToday { n: arg(&n) })
    } else {
        say(&Text::TokensUsedToday { n: arg(&n) })
    };
    (caption, false)
}

/// The message to show under one field, if any.
#[must_use]
pub fn message(issues: &[Issue], field: Field) -> String {
    issues.iter().find(|issue| issue.field == field).map(|issue| issue.message.get().to_owned()).unwrap_or_default()
}

/// The Save bar, in words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveBar {
    pub changes: i32,
    pub summary: String,
    pub detail: String,
    pub blocked: String,
    pub label: String,
}

/// What may be saved now. `stale_gguf`: the saved GGUF changed on disk, so a Save
/// is needed even with an unchanged form. `pending`: images still being translated.
/// `saved_api`: the saved configuration is already in API mode.
#[must_use]
pub fn save_bar(mode: Mode, changes: Changes, issues: &[Issue], first_run: bool, stale_gguf: bool, pending: usize, saved_api: bool) -> SaveBar {
    let needs_gguf = mode == Mode::Local && issues.iter().any(|issue| issue.field == Field::Gguf);
    let stale_gguf = stale_gguf && mode == Mode::Local;
    let count = changes.count();
    // First run without a GGUF: nothing can be saved yet, so no bar (the empty
    // translator row already says what to do).
    let nothing_to_save = first_run && needs_gguf;
    let shown = if nothing_to_save {
        0
    } else if count == 0 && stale_gguf {
        1
    } else {
        i32::try_from(count).unwrap_or(i32::MAX)
    };
    // Nothing saved yet: every field "changed", but the user only picked a model.
    let summary = match count {
        _ if first_run => say(&Text::ConfigurationNotSavedYet),
        0 if stale_gguf => say(&Text::TranslationModelFileChangedSinceLast),
        1 => say(&Text::Change),
        n => say(&Text::Changes { n: arg(&n) }),
    };
    let mut parts = Vec::new();
    if mode == Mode::Local && (changes.translator() || stale_gguf) {
        parts.push(say(&Text::TranslationModel));
    }
    if changes.detector() {
        parts.push(say(&Text::TextDetection));
    }
    if changes.ocr() {
        parts.push(say(&Text::TextReading));
    }
    if changes.restorer() {
        parts.push(say(&Text::BackgroundRestoration));
    }
    let detail = if mode == Mode::Api
        && changes.translator()
        && saved_api
        && !changes.detector()
        && !changes.ocr()
        && !changes.restorer()
    {
        say(&Text::TestsApiConnectionThenSavesImage)
    } else if mode == Mode::Api && changes.translator() {
        say(&Text::LoadsImageProcessingModelsTestsApi)
    } else if first_run {
        say(&Text::LoadsChosenModelsTriesThemBefore)
    } else if parts.is_empty() {
        String::new()
    } else {
        say(&Text::ReloadsTriesBeforeUse { parts: arg(&parts.join(", ")) })
    };
    let blocked = if needs_gguf {
        say(&Text::ChooseGgufFileTranslationModelBefore)
    } else if !issues.is_empty() {
        say(&Text::FixFieldWithErrorBeforeSaving)
    } else if pending > 0 {
        say(&Text::TranslatingImageSYouCanSave { pending: arg(&pending) })
    } else {
        String::new()
    };
    let label = match mode {
        Mode::Api => say(&Text::Save),
        Mode::Local if first_run => say(&Text::SaveLoadModels),
        Mode::Local => say(&Text::SaveReload),
    };
    SaveBar { changes: shown, summary, detail, blocked, label }
}

/// Position of a worker in the status strip.
#[must_use]
pub const fn strip_index(id: WorkerId) -> usize {
    match id {
        WorkerId::Detector => 0,
        WorkerId::Ocr => 1,
        WorkerId::Translator => 2,
        WorkerId::Restorer => 3,
    }
}

/// Labels of the status strip, in [`strip_index`] order.
#[must_use]
pub fn strip() -> [String; 4] {
    [say(&Text::Detect), say(&Text::Read), say(&Text::Translate), say(&Text::Restore)]
}

/// The detail a screen reader says for a status chip.
#[must_use]
pub fn load_detail(load: Load) -> String {
    match load {
        Load::Off => say(&Text::NotRunning),
        Load::Waiting => say(&Text::WaitingLoad),
        Load::Loading => say(&Text::Loading),
        Load::Ready => say(&Text::Running),
        Load::Failed => say(&Text::Error),
    }
}

/// The headline before the first Save.
#[must_use]
pub fn choose_model() -> String {
    say(&Text::ChooseTranslationModelStart)
}

/// The Connection row of the Browser page.
#[must_use]
pub fn api_address(port: Option<u16>) -> String {
    match port {
        Some(port) => say(&Text::ExtensionConnects { port: arg(&port) }),
        None => say(&Text::ConnectionPortNotOpen),
    }
}

/// The queue line of the Browser page.
#[must_use]
pub fn queue_text(pending: usize) -> String {
    if pending == 0 {
        say(&Text::NoImageBeingTranslatedPortListens)
    } else {
        say(&Text::TranslatingImageSPortListensComputer { pending: arg(&pending) })
    }
}

/// A language's name in the interface language.
#[must_use]
pub fn language_name(language: Language) -> String {
    match language {
        Language::Ja => say(&Text::Japanese),
        Language::Vi => say(&Text::Vietnamese),
        Language::En => say(&Text::English),
        Language::Ko => say(&Text::Korean),
        Language::Zh => say(&Text::Chinese),
        Language::Fr => say(&Text::French),
        Language::De => say(&Text::German),
        Language::Es => say(&Text::Spanish),
        Language::Th => say(&Text::Thai),
        Language::Id => say(&Text::Indonesian),
    }
}

/// One entry of a language list: its name, why it cannot be chosen, and whether it can.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageChoice {
    pub language: Language,
    pub name: String,
    pub caption: String,
    pub enabled: bool,
}

/// The comic's languages: every language, only those the text reader reads enabled.
#[must_use]
pub fn source_choices() -> Vec<LanguageChoice> {
    Language::ALL
        .into_iter()
        .map(|language| {
            let readable = READABLE.contains(&language);
            let caption = if readable { String::new() } else { say(&Text::TextReadingDoesNotSupportYet) };
            LanguageChoice { language, name: language_name(language), caption, enabled: readable }
        })
        .collect()
}

/// The translation's languages: every language but the comic's.
#[must_use]
pub fn target_choices(source: Language) -> Vec<LanguageChoice> {
    Language::ALL
        .into_iter()
        .filter(|language| *language != source)
        .map(|language| LanguageChoice { language, name: language_name(language), caption: String::new(), enabled: true })
        .collect()
}

/// Where `language` sits in `choices` (0 when it is not there).
#[must_use]
pub fn choice_index(choices: &[LanguageChoice], language: Language) -> i32 {
    choices.iter().position(|choice| choice.language == language).and_then(|index| i32::try_from(index).ok()).unwrap_or(0)
}

/// The language at `index` of `choices`, if it can be chosen.
#[must_use]
pub fn choice_at(choices: &[LanguageChoice], index: i32) -> Option<Language> {
    usize::try_from(index).ok().and_then(|index| choices.get(index)).filter(|choice| choice.enabled).map(|choice| choice.language)
}

/// Segment order of Ngôn ngữ giao diện and Sáng / tối.
pub const INTERFACES: [Interface; 2] = Interface::ALL;
pub const THEMES: [Theme; 3] = Theme::ALL;

#[must_use]
pub fn interface_index(interface: Interface) -> i32 {
    index_of(&INTERFACES, &interface)
}

#[must_use]
pub fn interface_at(index: i32) -> Option<Interface> {
    at(&INTERFACES, index)
}

#[must_use]
pub fn theme_index(theme: Theme) -> i32 {
    index_of(&THEMES, &theme)
}

#[must_use]
pub fn theme_at(index: i32) -> Option<Theme> {
    at(&THEMES, index)
}

/// The headline for the current loads, `None` when another message (an error) should stay.
#[must_use]
pub fn headline(loads: &[Load]) -> Option<String> {
    let (ready, total) = progress(loads)?;
    if ready == total {
        return Some(say(&Text::ReadyTranslate));
    }
    Some(say(&Text::LoadingModels { n: arg(&(ready + 1)), total: arg(&total) }))
}

/// Stages ready and stages to run, while the models start or run; `None` when
/// nothing runs or a required stage stopped.
fn progress(loads: &[Load]) -> Option<(usize, usize)> {
    let active: Vec<Load> = loads.iter().copied().filter(|load| *load != Load::Off).collect();
    if active.is_empty() {
        return None;
    }
    // Finding, reading and translating are all needed; only restoration may be
    // off. A required stage that stopped keeps the message that says why.
    if loads.iter().take(3).any(|load| *load == Load::Off) {
        return None;
    }
    if active.contains(&Load::Failed) {
        return None;
    }
    Some((active.iter().filter(|load| **load == Load::Ready).count(), active.len()))
}

/// Every needed stage runs: a page can be translated.
#[must_use]
pub fn ready(loads: &[Load]) -> bool {
    progress(loads).is_some_and(|(ready, total)| ready == total)
}

/// What the window knows when it draws step 1 of Bắt đầu.
pub struct GuideInput<'a> {
    /// The translation choice being edited.
    pub translator: GuideTranslator<'a>,
    pub downloading: bool,
    /// The form differs from what runs (a GGUF picked but not saved yet).
    pub unsaved: bool,
    pub saving: bool,
    /// A Save or a stage that failed, in the words shown elsewhere.
    pub failure: &'a str,
    pub loads: &'a [Load],
}

/// The guide's selected translation mode and the evidence available for it.
#[derive(Clone, Copy)]
pub enum GuideTranslator<'a> {
    /// The chosen GGUF's file name, empty when none.
    Local(&'a str),
    /// Whether the running translator is an active API connection.
    Api { running: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideTone {
    Normal,
    Caution,
    Alarm,
}

/// Step 1 of Bắt đầu: what to do next, or what runs.
#[derive(Debug, PartialEq, Eq)]
pub struct GuideModel {
    pub caption: String,
    pub tone: GuideTone,
    pub done: bool,
}

/// The next action and completion state of the guide's translator step.
#[must_use]
pub fn guide_model(input: &GuideInput<'_>) -> GuideModel {
    let line = |caption: String, tone: GuideTone, done: bool| GuideModel { caption, tone, done };
    if input.saving {
        return line(say(&Text::LoadingTestingModels), GuideTone::Normal, false);
    }
    if !input.failure.is_empty() {
        return line(input.failure.to_owned(), GuideTone::Alarm, false);
    }
    let gguf = match input.translator {
        GuideTranslator::Api { running: true } if ready(input.loads) && !input.unsaved => {
            return line(say(&Text::YourApiReadyTranslate), GuideTone::Normal, true);
        }
        GuideTranslator::Api { .. } if input.unsaved => {
            return line(say(&Text::EnterConnectionDetailsThenClickSave), GuideTone::Normal, false);
        }
        GuideTranslator::Api { .. } => {
            return match headline(input.loads) {
                Some(loading) if !ready(input.loads) => line(loading, GuideTone::Normal, false),
                _ => line(say(&Text::ApiNotRunning), GuideTone::Caution, false),
            };
        }
        GuideTranslator::Local(gguf) => gguf,
    };
    if input.downloading {
        return line(say(&Text::DownloadingDefaultModelOnceDoneClick), GuideTone::Normal, false);
    }
    if gguf.is_empty() {
        return line(
            say(&Text::ModelTranslatesComicSTextInto),
            GuideTone::Normal,
            false,
        );
    }
    if input.unsaved {
        return line(say(&Text::ChosenClickLoadModelsLoadTest { name: arg(&gguf) }), GuideTone::Normal, false);
    }
    if ready(input.loads) {
        return line(say(&Text::Running2 { name: arg(&gguf) }), GuideTone::Normal, true);
    }
    match headline(input.loads) {
        Some(loading) => line(loading, GuideTone::Normal, false),
        None => line(say(&Text::ModelsNotRunning2), GuideTone::Caution, false),
    }
}

/// The interface language for a first start, from the Windows display language
/// (`GetUserDefaultUILanguage`): Vietnamese on a Vietnamese system or when it
/// cannot be read (0), English on any other.
#[must_use]
pub const fn interface_for_system(language_id: u16) -> Interface {
    const VIETNAMESE: u16 = 0x2A;
    if language_id == 0 || language_id & 0x3FF == VIETNAMESE { Interface::Vi } else { Interface::En }
}

/// `118 000 000 000` → `118 GB`; below 10 GB with one decimal (`3,2 GB`).
fn free_gb(bytes: u64) -> String {
    let tenths = bytes / 100_000_000;
    if tenths >= 100 { format!("{} GB", tenths / 10) } else { format!("{}{}{} GB", tenths / 10, i18n::decimal_separator(), tenths % 10) }
}

/// Installed memory as people name it: 31,7 GiB of usable RAM is "32 GB".
fn binary_gb(bytes: u64) -> u64 {
    bytes.saturating_add(1 << 29) >> 30
}

/// Where the default model goes and whether its drive has room, before the
/// download. `free` is `None` when the system cannot tell; nothing is then
/// blocked. The second value is true when the drive is too small.
#[must_use]
pub fn guide_disk(folder: &std::path::Path, free: Option<u64>, needed: u64) -> (String, bool) {
    let drive = match folder.components().next() {
        Some(std::path::Component::Prefix(prefix)) => prefix.as_os_str().to_string_lossy().into_owned(),
        _ => String::new(),
    };
    let place = say(&Text::SavedNeeds { folder: arg(&folder.display()), size: arg(&gigabytes(needed)) });
    match free {
        None => (format!("{place}."), false),
        Some(free) if free < needed => (
            say(&Text::DriveHasOnlyFreeFreeUp { place: arg(&place), drive: arg(&drive), free: arg(&free_gb(free)) }),
            true,
        ),
        Some(free) => (say(&Text::DriveHasFree { place: arg(&place), drive: arg(&drive), free: arg(&free_gb(free)) }), false),
    }
}

/// This computer's memory and graphics adapters, as measured.
#[must_use]
pub fn guide_machine(memory: Option<u64>, gpus: &[manga_lens_sys::Gpu]) -> String {
    let mut parts = Vec::new();
    if let Some(memory) = memory {
        parts.push(say(&Text::GbRam { size: arg(&binary_gb(memory)) }));
    }
    if gpus.is_empty() {
        parts.push(say(&Text::NoGpuFound));
    }
    for gpu in gpus {
        // A card has memory of its own and says how much. An integrated GPU
        // borrows the system's, a share Windows sets (often half the RAM) that
        // says little; its driver name often gives a size already.
        if gpu.dedicated >= 1 << 30 {
            parts.push(say(&Text::GpuGbOwn { name: arg(&gpu.name), size: arg(&binary_gb(gpu.dedicated)) }));
        } else {
            parts.push(format!("GPU {}", gpu.name));
        }
    }
    say(&Text::Computer { parts: arg(&parts.join(" · ")) })
}

/// The information shown for the active translator.
#[derive(Clone, Copy)]
pub enum TranslatorCaption<'a> {
    /// The selected device and the device llama-server actually used.
    Local {
        /// Device reported by llama-server, if available.
        device: Option<&'a TranslatorDevice>,
        /// The user's device choice.
        chosen: Device,
    },
    /// The validated API address, of which only the host is displayed.
    Api(&'a ApiUrl),
}

/// The active API host or llama device, and whether it needs attention.
#[must_use]
pub fn translator_caption(translator: TranslatorCaption<'_>) -> (String, bool) {
    let (device, chosen) = match translator {
        TranslatorCaption::Local { device, chosen } => (device, chosen),
        TranslatorCaption::Api(url) => return (say(&Text::Api { host: arg(&url.host()) }), false),
    };
    match device {
        Some(device) if device.offloaded == 0 => match chosen {
            Device::Cpu => (say(&Text::RunningCpu), false),
            Device::Auto | Device::Gpu => (say(&Text::RunningCpuNoUsableGpu), true),
        },
        Some(device) if chosen != Device::Cpu => {
            let gpu = device.name.as_deref().map_or_else(|| "GPU".to_owned(), |name| format!("GPU {name}"));
            if device.offloaded >= device.layers {
                (say(&Text::Running3 { gpu: arg(&gpu) }), false)
            } else {
                (say(&Text::RunningLayersRestCpu { gpu: arg(&gpu), done: arg(&device.offloaded), all: arg(&device.layers) }), false)
            }
        }
        _ => (say(&Text::RunningCouldNotTellGpuCpu), true),
    }
}

/// Why a detector that could use a GPU runs on the CPU, and whether that needs
/// the user's attention. CTD has no GPU path at all, so CPU is expected there.
#[must_use]
pub fn detector_cpu_note(model: Detector) -> (String, bool) {
    match model {
        Detector::Ctd => (say(&Text::CtdRunsCpuOnly), false),
        Detector::PpOcrV6Small => (say(&Text::NoUsableGpu), true),
    }
}

/// Why an OCR model runs on the CPU, and whether that needs the user's
/// attention. Manga OCR runs there by design ([`Ocr::supports_gpu`]).
#[must_use]
pub fn ocr_cpu_note(model: Ocr) -> (String, bool) {
    match model {
        Ocr::MangaOcr => (say(&Text::MangaOcrRunsCpuOnly), false),
        Ocr::CharSpotSmall | Ocr::NarR16 => (say(&Text::NoUsableGpu), true),
    }
}

/// The OCR caption: as [`stage_caption`], and under Tự động `CharSpot` on
/// `DirectML` says that a page over its GPU limit is read on the CPU (only that
/// decoder reads a page again on the CPU; NAR cuts the text instead): the
/// caption names the main device only.
#[must_use]
pub fn ocr_caption(reported: &str, chosen: Device, model: Ocr) -> (String, bool) {
    let (text, attention) = stage_caption(reported, chosen, &ocr_cpu_note(model));
    let lower = reported.trim().to_ascii_lowercase();
    let base = lower.split_once(':').map_or(lower.as_str(), |(prefix, _)| prefix);
    let directml = matches!(base, "dml" | "directml") && Actual::parse(reported) == Actual::Gpu;
    if model == Ocr::CharSpotSmall && chosen == Device::Auto && directml {
        return (say(&Text::PageOverGpuLimitReadCpu { text: arg(&text) }), attention);
    }
    (text, attention)
}

/// What a Python worker's `execution` report says it runs on, as [`stage_caption`]
/// reads it: the backend of a GPU when it is known, otherwise the device.
#[must_use]
pub fn running_on(execution: Option<&Value>) -> String {
    let text = |key| execution.and_then(|execution| execution.get(key)).and_then(Value::as_str).unwrap_or_default();
    let on = match (text("device"), text("backend")) {
        ("gpu", "directml") => "directml",
        ("gpu", "cuda-native") => "cuda",
        (device, _) => device,
    };
    on.to_owned()
}

/// The caption of a worker whose GPU failed while the app was open.
#[must_use]
pub fn lost_gpu_caption() -> (String, bool) {
    (say(&Text::RunningCpu2 { why: arg(&say(&Text::GpuStoppedReopenApp)) }), true)
}

/// The background restoration caption: it has a GPU path on every machine.
#[must_use]
pub fn restorer_caption(reported: &str, chosen: Device) -> (String, bool) {
    stage_caption(reported, chosen, &(say(&Text::NoUsableGpu), true))
}

/// What a detector, OCR or restoration worker really runs on (its health report) and
/// whether that needs attention: "Tự động" that ended on the CPU says why
/// (a CPU fallback under Tự động is announced).
#[must_use]
pub fn stage_caption(reported: &str, chosen: Device, cpu_note: &(String, bool)) -> (String, bool) {
    match Actual::parse(reported) {
        Actual::Cpu => match chosen {
            Device::Cpu => (say(&Text::RunningCpu), false),
            Device::Auto | Device::Gpu => (say(&Text::RunningCpu2 { why: arg(&cpu_note.0) }), cpu_note.1),
        },
        Actual::Gpu => {
            let lower = reported.trim().to_ascii_lowercase();
            let base = lower.split_once(':').map_or(lower.as_str(), |(prefix, _)| prefix);
            match base {
                "cuda" => (say(&Text::RunningGpuCuda), false),
                "dml" | "directml" => (say(&Text::RunningGpuDirectml), false),
                "vulkan" => (say(&Text::RunningGpuVulkan), false),
                _ => (say(&Text::RunningGpu), false),
            }
        }
        Actual::Unknown => (say(&Text::RunningCouldNotTellGpuCpu), true),
    }
}

/// The file name and a short description of a chosen GGUF.
#[must_use]
pub fn gguf_text(path: &std::path::Path, header: Option<&Header>) -> (String, String) {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    // Format: "Qwen3.5 9B · Q4_K_M · 5,68 GB".
    let detail = header.map_or_else(String::new, |header| {
        let size = hundredths_of_gb(header.bytes);
        [Some(header.name.as_str()), header.quantization, Some(size.as_str())].into_iter().flatten().collect::<Vec<_>>().join(" · ")
    });
    (name, detail)
}

/// `5 680 522 464` → `5,68 GB`.
fn hundredths_of_gb(bytes: u64) -> String {
    let hundredths = bytes.saturating_add(5_000_000) / 10_000_000;
    format!("{}{}{:02} GB", hundredths / 100, i18n::decimal_separator(), hundredths % 100)
}

/// `5 680 522 464` → `5,7`, in gigabytes with one decimal.
fn tenths_of_gb(bytes: u64) -> String {
    let tenths = bytes.saturating_add(50_000_000) / 100_000_000;
    format!("{}{}{}", tenths / 10, i18n::decimal_separator(), tenths % 10)
}

/// `5 680 522 464` → `5,7 GB`.
#[must_use]
pub fn gigabytes(bytes: u64) -> String {
    format!("{} GB", tenths_of_gb(bytes))
}

/// The progress line while the default model downloads.
#[must_use]
pub fn download_text(name: &str, done: u64, total: u64) -> String {
    // Every byte is there: what remains is the sha256 check.
    if total > 0 && done >= total {
        return say(&Text::CheckingBeforeUse { name: arg(&name) });
    }
    let percent = done.saturating_mul(100).checked_div(total).unwrap_or(0);
    say(&Text::Downloading { name: arg(&name), done: arg(&tenths_of_gb(done)), total: arg(&gigabytes(total)), percent: arg(&percent) })
}

#[cfg(test)]
mod tests {
    use manga_lens_core::settings::Change;

    use super::*;

    fn guide(gguf: &str, loads: &[Load]) -> GuideModel {
        guide_model(&GuideInput { translator: GuideTranslator::Local(gguf), downloading: false, unsaved: false, saving: false, failure: "", loads })
    }

    #[test]
    fn the_guide_says_what_to_do_next_and_ticks_only_when_models_run() {
        let running = [Load::Ready; 4];
        assert!(!guide("", &[Load::Off; 4]).done);
        assert!(guide("", &[Load::Off; 4]).caption.contains("tải model mặc định"));
        let picked = guide_model(&GuideInput { translator: GuideTranslator::Local("m.gguf"), downloading: false, unsaved: true, saving: false, failure: "", loads: &[Load::Off; 4] });
        assert!(!picked.done && picked.caption.contains("m.gguf") && picked.caption.contains("Nạp model"));
        let loading = guide("m.gguf", &[Load::Ready, Load::Loading, Load::Waiting, Load::Waiting]);
        assert_eq!((loading.done, loading.caption.as_str()), (false, "Đang nạp model (2/4)"));
        assert_eq!(guide("m.gguf", &running), GuideModel { caption: "m.gguf đang chạy.".to_owned(), tone: GuideTone::Normal, done: true });
        // Restoration off is still ready; a stopped stage is not.
        assert!(guide("m.gguf", &[Load::Ready, Load::Ready, Load::Ready, Load::Off]).done);
        assert_eq!(guide("m.gguf", &[Load::Ready, Load::Failed, Load::Ready, Load::Ready]).tone, GuideTone::Caution);
        let failed = guide_model(&GuideInput { translator: GuideTranslator::Local("m.gguf"), downloading: false, unsaved: true, saving: false, failure: "OCR không nạp được", loads: &running });
        assert_eq!((failed.tone, failed.done, failed.caption.as_str()), (GuideTone::Alarm, false, "OCR không nạp được"));
    }

    #[test]
    fn a_first_start_speaks_the_language_of_windows() {
        assert_eq!(interface_for_system(0x042A), Interface::Vi);
        assert_eq!(interface_for_system(0x0409), Interface::En, "English (US)");
        assert_eq!(interface_for_system(0x0411), Interface::En, "Japanese: English, the other interface language");
        assert_eq!(interface_for_system(0), Interface::Vi, "unknown");
    }

    #[test]
    fn the_disk_line_blocks_the_download_only_when_the_drive_is_too_small() {
        let folder = std::path::Path::new(r"C:\Manga Lens\app\.runtime\models");
        let (line, short) = guide_disk(folder, Some(118_400_000_000), 5_627_045_248);
        assert!(!short);
        assert!(line.ends_with("cần 5,6 GB · ổ C: còn 118 GB trống."), "{line}");
        let (line, short) = guide_disk(folder, Some(3_240_000_000), 5_627_045_248);
        assert!(short && line.contains("chỉ còn 3,2 GB trống"), "{line}");
        // Unknown free space: say where, block nothing.
        assert_eq!(guide_disk(folder, None, 5_627_045_248), (r"Lưu vào C:\Manga Lens\app\.runtime\models · cần 5,6 GB.".to_owned(), false));
    }

    #[test]
    fn the_machine_line_names_memory_and_each_gpu() {
        let arc = manga_lens_sys::Gpu { name: "Intel(R) Arc(TM) 130T GPU (16GB)".to_owned(), dedicated: 128 << 20, shared: 18 << 30 };
        let card = manga_lens_sys::Gpu { name: "NVIDIA GeForce RTX 4060".to_owned(), dedicated: 8 << 30, shared: 16 << 30 };
        assert_eq!(guide_machine(Some(32 << 30), &[arc, card]), "Máy này: RAM 32 GB · GPU Intel(R) Arc(TM) 130T GPU (16GB) · GPU NVIDIA GeForce RTX 4060 (8 GB riêng).");
        assert_eq!(guide_machine(None, &[]), "Máy này: không thấy GPU.");
    }

    fn saved() -> Draft {
        Draft { gguf: Some(PathBuf::from(r"C:\m.gguf")), ..Draft::default() }
    }

    #[test]
    fn a_draft_survives_the_form_round_trip() {
        let mut draft = saved();
        draft.translator = TranslatorOptions { device: Device::Cpu, context_size: 8192, max_tokens: 2048, temperature: 0.25 };
        draft.detector = Stage { model: Detector::Ctd, device: Device::Cpu };
        draft.ocr = Stage { model: Ocr::NarR16, device: Device::Gpu };
        draft.restoration = false;
        draft.restorer_device = Device::Gpu;
        let form = Form::from_draft(&draft);
        assert_eq!(form.temperature, "0,25");
        let (back, issues) = form.to_draft(draft.gguf.clone(), &saved());
        assert_eq!(back, draft);
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn the_api_form_builds_a_draft_without_a_gguf_or_key_text() {
        let base = Draft::default();
        let mut form = Form::from_draft(&base);
        form.translator_mode = 1;
        form.api_provider = 5;
        form.api_url = "https://api.example.com/v1/chat/completions".to_owned();
        form.api_model = "provider/model".to_owned();
        form.api_cap = " 200000 ".to_owned();
        for (index, intent) in [(0, KeyIntent::Keep), (1, KeyIntent::Replace), (2, KeyIntent::Forget)] {
            form.api_key_intent = index;
            let (draft, issues) = form.to_draft(None, &base);
            assert_eq!(draft.mode, Mode::Api);
            assert_eq!(draft.api, ApiDraft {
                provider: Provider::Custom,
                url: form.api_url.clone(),
                model: form.api_model.clone(),
                max_tokens: manga_lens_core::api_config::API_MAX_TOKENS_DEFAULT,
                daily_cap: Some(200_000),
                key: intent,
            });
            assert!(issues.is_empty(), "{issues:?}");
            let bar = save_bar(Mode::Api, Changes::between(None, &draft), &issues, true, false, 0, false);
            assert_eq!(bar.blocked, "");
        }
    }

    #[test]
    fn the_api_cap_accepts_only_blank_or_a_positive_whole_number() {
        let mut base = Draft { mode: Mode::Api, ..Draft::default() };
        base.api.model = "gpt-4o-mini".to_owned();
        base.api.daily_cap = Some(42);
        let mut form = Form::from_draft(&base);
        for (cap, want) in [("   ", None), ("1", Some(1)), ("18446744073709551615", Some(u64::MAX))] {
            form.api_cap = cap.to_owned();
            let (draft, issues) = form.to_draft(None, &base);
            assert_eq!(draft.api.daily_cap, want);
            assert!(issues.is_empty(), "{issues:?}");
        }
        for cap in ["abc", "0", "-1", "+1", "1.2", "18446744073709551616"] {
            form.api_cap = cap.to_owned();
            let (draft, issues) = form.to_draft(None, &base);
            assert_eq!(draft.api.daily_cap, base.api.daily_cap);
            assert_eq!(issues, [Issue {
                field: Field::ApiCap,
                message: Msg::text(&Text::EnterWholeNumberExampleLeaveEmpty),
            }]);
        }
    }

    #[test]
    fn the_api_max_tokens_parses_in_api_mode_and_is_ignored_in_local_mode() {
        let mut base = Draft { mode: Mode::Api, ..Draft::default() };
        base.api.model = "gpt-4o-mini".to_owned();
        let mut form = Form::from_draft(&base);
        assert_eq!(form.api_max_tokens, "8192");
        for (raw, want) in [("  12000 ", 12000), ("32.768", 32768), ("8 192", 8192), ("8\u{a0}192", 8192)] {
            form.api_max_tokens = raw.to_owned();
            let (draft, issues) = form.to_draft(None, &base);
            assert_eq!(draft.api.max_tokens, want, "{raw}");
            assert!(issues.is_empty(), "{raw}: {issues:?}");
        }

        for bad in ["abc", "", "  ", "+8192", "-1"] {
            form.api_max_tokens = bad.to_owned();
            let (draft, issues) = form.to_draft(None, &base);
            assert_eq!(draft.api.max_tokens, base.api.max_tokens, "{bad}");
            assert_eq!(issues, [Issue {
                field: Field::ApiMaxTokens,
                message: Msg::text(&Text::EnterWholeNumberExample),
            }], "{bad}");
        }

        let local = saved();
        let mut local_form = Form::from_draft(&local);
        local_form.api_max_tokens = "abc".to_owned();
        let (draft, issues) = local_form.to_draft(local.gguf.clone(), &local);
        assert_eq!(draft.api.max_tokens, local.api.max_tokens);
        // Not a field error in the hidden tab, but Save is held with one message
        // under the mode switch instead of dropping the edit.
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues.first().map(|issue| issue.field), Some(Field::Mode), "{issues:?}");
    }

    #[test]
    fn toggling_modes_preserves_local_choices_and_the_guide_checks_the_active_translator() {
        let base = saved();
        let mut form = Form::from_draft(&base);
        form.translator_device = 1;
        form.context_size = "8192".to_owned();
        form.max_tokens = "2048".to_owned();
        form.temperature = "0,25".to_owned();
        form.api_model = "gpt-4o-mini".to_owned();
        let (local, _) = form.to_draft(base.gguf.clone(), &base);
        form.translator_mode = 1;
        let (api, issues) = form.to_draft(base.gguf.clone(), &base);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(api.gguf, local.gguf);
        assert_eq!(api.translator.device, local.translator.device);
        assert_eq!(api.translator.context_size, local.translator.context_size);
        assert_eq!(api.translator.max_tokens, local.translator.max_tokens);
        assert_eq!(api.translator.temperature.to_bits(), local.translator.temperature.to_bits());
        form.translator_mode = 0;
        assert_eq!(form.to_draft(base.gguf.clone(), &base).0, local);

        let mut input = GuideInput {
            translator: GuideTranslator::Api { running: false },
            downloading: false,
            unsaved: false,
            saving: false,
            failure: "",
            loads: &[Load::Ready; 4],
        };
        assert!(!guide_model(&input).done, "a running GGUF is insufficient");
        input.translator = GuideTranslator::Api { running: true };
        assert!(guide_model(&input).done);
    }

    #[test]
    fn typed_numbers_accept_local_formats_and_report_bad_input_by_field() {
        let mut form = Form::from_draft(&saved());
        form.context_size = "8.192".to_owned();
        form.temperature = "0.3".to_owned();
        let (draft, issues) = form.to_draft(saved().gguf, &saved());
        assert_eq!((draft.translator.context_size, draft.translator.temperature), (8192, 0.3));
        assert!(issues.iter().all(|issue| issue.field != Field::ContextSize), "{issues:?}");

        form.context_size = "nhiều".to_owned();
        form.temperature = "nóng".to_owned();
        let (_, issues) = form.to_draft(saved().gguf, &saved());
        assert_eq!(message(&issues, Field::ContextSize), "Nhập một số nguyên, ví dụ 8192.");
        assert_eq!(message(&issues, Field::Temperature), "Nhập một số, ví dụ 0,2.");
    }

    #[test]
    fn the_save_bar_says_what_reloads_and_why_it_waits() {
        let base = saved();
        let mut draft = base.clone();
        draft.detector.model = Detector::Ctd;
        draft.restoration = false;
        let bar = save_bar(Mode::Local, Changes::between(Some(&base), &draft), &[], false, false, 0, false);
        assert_eq!((bar.changes, bar.summary.as_str(), bar.label.as_str()), (2, "2 thay đổi", "Lưu và nạp lại"));
        assert_eq!(bar.detail, "Nạp lại tìm vùng chữ, phục hồi nền rồi thử trước khi dùng.");
        assert_eq!(bar.blocked, "");

        let busy = save_bar(Mode::Local, Changes::between(Some(&base), &draft), &[], false, false, 3, false);
        assert_eq!(busy.blocked, "Đang dịch 3 ảnh. Lưu được sau khi xong.");
        let stale = save_bar(Mode::Local, Changes::default(), &[], false, true, 0, false);
        assert_eq!((stale.changes, stale.summary.as_str()), (1, "File model dịch đã đổi kể từ lần lưu"));
        let empty = save_bar(Mode::Local, Changes::between(None, &Draft::default()), &Draft::default().issues(), true, false, 0, false);
        assert_eq!(empty.changes, 0, "first run without a GGUF shows no Save bar");
        let first = save_bar(Mode::Local, Changes::between(None, &saved()), &saved().issues(), true, false, 0, false);
        assert_eq!((first.changes, first.label.as_str(), first.blocked.as_str()), (11, "Lưu và nạp model", ""));
        assert_eq!((first.summary.as_str(), first.detail.as_str()), ("Chưa lưu cấu hình", "Nạp các model đã chọn rồi thử trước khi dùng."));

        let api_only = Changes::default().with(Change::ApiModel);
        let light = save_bar(Mode::Api, api_only, &[], false, false, 0, true);
        assert_eq!(light.detail, "Thử kết nối API rồi lưu; thường không cần nạp lại model xử lý ảnh.");
        let switch = save_bar(Mode::Api, api_only, &[], false, false, 0, false);
        assert_eq!(switch.detail, "Nạp model xử lý ảnh và thử kết nối API trước khi dùng.");
        let mixed = save_bar(Mode::Api, api_only.with(Change::DetectorModel), &[], false, false, 0, true);
        assert_eq!(mixed.detail, "Nạp model xử lý ảnh và thử kết nối API trước khi dùng.");
    }

    #[test]
    fn the_translator_caption_says_the_real_device() {
        fn caption(device: Option<&TranslatorDevice>, chosen: Device) -> (String, bool) {
            translator_caption(TranslatorCaption::Local { device, chosen })
        }

        let gpu = TranslatorDevice { offloaded: 33, layers: 33, name: Some("Intel(R) Arc(TM) 130T GPU (16GB)".to_owned()) };
        assert_eq!(caption(Some(&gpu), Device::Auto), ("Đang chạy: GPU Intel(R) Arc(TM) 130T GPU (16GB)".to_owned(), false));
        let partial = TranslatorDevice { offloaded: 20, ..gpu.clone() };
        assert_eq!(caption(Some(&partial), Device::Gpu).0, "Đang chạy: GPU Intel(R) Arc(TM) 130T GPU (16GB) cho 20/33 lớp, phần còn lại CPU");
        let cpu = TranslatorDevice { offloaded: 0, layers: 33, name: None };
        assert_eq!(caption(Some(&cpu), Device::Cpu), ("Đang chạy: CPU".to_owned(), false));
        // "Tự động" that ends on the CPU is announced.
        assert_eq!(caption(Some(&cpu), Device::Auto), ("Đang chạy: CPU (không có GPU dùng được)".to_owned(), true));
        assert!(caption(None, Device::Auto).1);
    }

    #[test]
    fn the_api_translator_caption_shows_only_the_host() {
        let url = ApiUrl::parse("http://127.0.0.1:11434/v1/chat/completions").unwrap();
        assert_eq!(translator_caption(TranslatorCaption::Api(&url)), ("API: 127.0.0.1".to_owned(), false));
    }

    #[test]
    fn headline_counts_the_workers_that_load() {
        assert_eq!(headline(&[Load::Off; 4]), None);
        assert_eq!(headline(&[Load::Ready, Load::Loading, Load::Waiting, Load::Off]).as_deref(), Some("Đang nạp model (2/3)"));
        assert_eq!(headline(&[Load::Ready, Load::Ready, Load::Ready, Load::Off]).as_deref(), Some("Sẵn sàng dịch"));
        assert_eq!(headline(&[Load::Ready, Load::Failed, Load::Off, Load::Off]), None);
        // The translator stopped (crash, restart) while the others still run.
        assert_eq!(headline(&[Load::Ready, Load::Ready, Load::Off, Load::Ready]), None);
    }

    #[test]
    fn a_cpu_fallback_under_auto_says_why() {
        // Manga OCR has no GPU path in the app: CPU is what was chosen.
        let manga_ocr = || ocr_cpu_note(Ocr::MangaOcr);
        assert_eq!(stage_caption("cpu", Device::Auto, &manga_ocr()), ("Đang chạy: CPU (Manga OCR chỉ chạy CPU)".to_owned(), false));
        assert_eq!(stage_caption("cpu", Device::Cpu, &manga_ocr()), ("Đang chạy: CPU".to_owned(), false));
        assert_eq!(stage_caption("cuda:0", Device::Auto, &manga_ocr()), ("Đang chạy: GPU (CUDA)".to_owned(), false));
        assert_eq!(stage_caption("cpu", Device::Auto, &ocr_cpu_note(Ocr::NarR16)), ("Đang chạy: CPU (không có GPU dùng được)".to_owned(), true));
        assert_eq!(stage_caption("DirectML", Device::Auto, &detector_cpu_note(Detector::PpOcrV6Small)), ("Đang chạy: GPU (DirectML)".to_owned(), false));
        assert_eq!(stage_caption("gpu", Device::Auto, &detector_cpu_note(Detector::PpOcrV6Small)), ("Đang chạy: GPU".to_owned(), false));
        assert_eq!(stage_caption("cpu", Device::Auto, &detector_cpu_note(Detector::PpOcrV6Small)), ("Đang chạy: CPU (không có GPU dùng được)".to_owned(), true));
        // CTD has no GPU path: CPU is what was chosen, not a fallback.
        assert_eq!(stage_caption("cpu", Device::Auto, &detector_cpu_note(Detector::Ctd)), ("Đang chạy: CPU (CTD chỉ chạy CPU)".to_owned(), false));
        // A device the worker does not report is unknown, and says so.
        assert_eq!(stage_caption("", Device::Auto, &detector_cpu_note(Detector::Ctd)), ("Đang chạy; chưa đọc được GPU hay CPU".to_owned(), true));
    }

    #[test]
    fn ocr_caption_notes_cpu_fallback_only_for_char_spot_on_directml_under_auto() {
        for reported in ["dml", "DirectML", "dml:0"] {
            let (caption, warn) = ocr_caption(reported, Device::Auto, Ocr::CharSpotSmall);
            assert!(caption.contains("GPU") && caption.contains("CPU"), "{reported}: {caption}");
            assert!(!warn, "{reported}: {caption}");
        }
        assert_eq!(ocr_caption("cuda", Device::Auto, Ocr::CharSpotSmall), stage_caption("cuda", Device::Auto, &ocr_cpu_note(Ocr::CharSpotSmall)));
        for reported in ["gpu", "dml"] {
            assert_eq!(ocr_caption(reported, Device::Auto, Ocr::NarR16), stage_caption(reported, Device::Auto, &ocr_cpu_note(Ocr::NarR16)));
        }
        assert_eq!(ocr_caption("cuda", Device::Auto, Ocr::MangaOcr), stage_caption("cuda", Device::Auto, &ocr_cpu_note(Ocr::MangaOcr)));
        assert_eq!(ocr_caption("dml", Device::Gpu, Ocr::CharSpotSmall), stage_caption("dml", Device::Gpu, &ocr_cpu_note(Ocr::CharSpotSmall)));
        assert_eq!(ocr_caption("cpu", Device::Auto, Ocr::CharSpotSmall), stage_caption("cpu", Device::Auto, &ocr_cpu_note(Ocr::CharSpotSmall)));
    }

    #[test]
    fn sizes_and_progress_read_naturally() {
        assert_eq!(gigabytes(5_680_522_464), "5,7 GB");
        assert_eq!(gigabytes(0), "0,0 GB");
        // The default model size (Huihui), as on its download button.
        assert_eq!(gigabytes(5_627_045_248), "5,6 GB");
        assert_eq!(download_text("Qwen3.5-9B", 2_100_000_000, 5_680_522_464), "Đang tải Qwen3.5-9B: 2,1 / 5,7 GB (36 %)");
        assert_eq!(download_text("Qwen3.5-9B", 5_680_522_464, 5_680_522_464), "Đang kiểm tra Qwen3.5-9B trước khi dùng…");
        assert_eq!(hundredths_of_gb(5_680_522_464), "5,68 GB");
        assert_eq!(hundredths_of_gb(5_627_045_248), "5,63 GB");
        assert_eq!(hundredths_of_gb(1_005_000_000), "1,01 GB");
    }
}
