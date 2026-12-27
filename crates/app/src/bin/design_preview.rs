//! Design preview: renders every desktop UI state with sample data and saves a PNG
//! per state, for design review. Development tool only;
//! it is not part of the portable app.
//!
//! Usage: `design-preview <output-dir> [suffix]`
//! States marked English switch the bundled translation (`@tr`) to English.
//! Set `SLINT_SCALE_FACTOR=1.5` to render at 150 % (use the suffix to keep both sets).
// OS calls that need `unsafe` live in manga-lens-sys only.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::error::Error;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, LogicalSize, ModelRc, SharedString, Timer, VecModel};

use manga_lens_ui::{AppWindow, Choice, SaveStep, Segment, Stage, StageSetting, StageState, StepState, Tone, UninstallWindow};

type Setter = fn(&AppWindow);

/// Light or dark, as the Sáng / tối choice forces it.
#[derive(Clone, Copy)]
enum Scheme {
    Light,
    Dark,
}

struct Shot {
    name: &'static str,
    scheme: Scheme,
    english: bool,
    size: (f32, f32),
    apply: Setter,
}

const DEFAULT: (f32, f32) = (960.0, 640.0);
const MINIMUM: (f32, f32) = (820.0, 600.0);
const LARGE: (f32, f32) = (1440.0, 900.0);

fn shots() -> Vec<Shot> {
    let light = Scheme::Light;
    let dark = Scheme::Dark;
    let shot = |name: &'static str, scheme: Scheme, size: (f32, f32), apply: Setter| Shot { name, scheme, english: false, size, apply };
    let english = |name: &'static str, scheme: Scheme, apply: Setter| Shot { name, scheme, english: true, size: DEFAULT, apply };
    vec![
        shot("01-first-run", light, DEFAULT, first_run),
        shot("02-downloading", light, DEFAULT, downloading),
        shot("03-loading", light, DEFAULT, loading),
        shot("04-ready", light, DEFAULT, ready),
        shot("04-ready-dark", dark, DEFAULT, ready),
        shot("04-ready-min", light, MINIMUM, ready),
        shot("04-ready-large", light, LARGE, ready),
        shot("05-dirty", light, DEFAULT, dirty),
        shot("05-dirty-dark", dark, DEFAULT, dirty),
        shot("06-dirty-blocked", light, DEFAULT, dirty_blocked),
        shot("07-saving", light, DEFAULT, saving),
        shot("07-saving-dark", dark, DEFAULT, saving),
        shot("08-save-failed", light, DEFAULT, save_failed),
        shot("09-advanced-error", light, DEFAULT, advanced_error),
        shot("10-runtime-error", light, DEFAULT, runtime_error),
        shot("11-browser", light, DEFAULT, browser),
        shot("11-browser-dark", dark, DEFAULT, browser),
        shot("12-system", light, DEFAULT, system),
        shot("12-system-dark", dark, DEFAULT, system),
        shot("13-language", light, DEFAULT, language),
        shot("13-language-dark", dark, DEFAULT, language),
        english("13-language-en", light, language_en),
        english("13-language-en-dark", dark, language_en),
        english("04-ready-en", light, ready_en),
        Shot { name: "04-ready-min-en", scheme: light, english: true, size: MINIMUM, apply: ready_en },
        shot("14-guide-1-language", light, DEFAULT, guide_language),
        shot("14-guide-1-language-dark", dark, DEFAULT, guide_language),
        Shot { name: "14-guide-1-language-en", scheme: light, english: true, size: DEFAULT, apply: guide_language_en },
        shot("14-guide-2-model", light, DEFAULT, guide_model),
        shot("14-guide-2-model-min", light, MINIMUM, guide_model),
        shot("14-guide-2-disk-short", light, DEFAULT, guide_disk_short),
        shot("14-guide-2-downloading", light, DEFAULT, guide_downloading),
        shot("14-guide-2-chosen", light, DEFAULT, guide_chosen),
        shot("14-guide-2-loading", light, DEFAULT, guide_loading),
        shot("14-guide-2-ready", light, DEFAULT, guide_ready),
        shot("14-guide-3-browser", light, DEFAULT, guide_browser),
        shot("14-guide-3-pairing", light, DEFAULT, guide_pairing),
        shot("14-guide-4-translate", light, DEFAULT, guide_translate),
        shot("14-guide-4-done", light, DEFAULT, guide_done),
        shot("14-guide-4-done-dark", dark, DEFAULT, guide_done),
    ]
}

// ---------- sample data ----------

fn text(value: &str) -> SharedString {
    SharedString::from(value)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn devices(gpu_enabled: bool) -> ModelRc<Segment> {
    model(vec![
        Segment { label: text("Tự động"), enabled: true },
        Segment { label: text("CPU"), enabled: true },
        Segment { label: text("GPU"), enabled: gpu_enabled },
    ])
}

fn stage(name: &str, state: StageState, detail: &str) -> Stage {
    Stage { name: text(name), state, detail: text(detail) }
}

fn setting(choice: i32, device: i32, actual: &str) -> StageSetting {
    toned(choice, device, actual, Tone::Normal)
}

fn toned(choice: i32, device: i32, actual: &str, tone: Tone) -> StageSetting {
    StageSetting { choice, device, actual: text(actual), tone }
}

fn step(label: &str, state: StepState, detail: &str) -> SaveStep {
    SaveStep { label: text(label), state, detail: text(detail) }
}

/// Everything shared by all states: catalog, sample machine, browser and system pages.
fn base(app: &AppWindow) {
    app.set_page(0);
    app.set_detector_options(model(vec![
        Choice { title: text("PP-OCRv6 small"), caption: text("Mặc định. Bắt sát cả chữ nhỏ và hiệu ứng âm thanh."), enabled: true },
        Choice { title: text("CTD"), caption: text("Bộ của các bản trước. Chỉ chạy CPU."), enabled: true },
    ]));
    app.set_ocr_options(model(vec![
        Choice { title: text("NAR R16"), caption: text("Mặc định. Đọc đúng nhất, dùng được GPU. Trọng số chỉ dùng phi thương mại."), enabled: true },
        Choice { title: text("CharSpot small"), caption: text("Nhanh, nhẹ, hợp CPU. Trọng số chỉ dùng phi thương mại."), enabled: true },
        Choice { title: text("Manga OCR"), caption: text("Mặc định của các bản trước. Chỉ chạy CPU."), enabled: true },
    ]));
    app.set_translator_devices(devices(true));
    app.set_detector_devices(devices(true));
    app.set_ocr_devices(devices(true));
    app.set_restorer_devices(devices(true));
    app.set_gguf_name(text("Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf"));
    app.set_gguf_detail(text("Qwen3.5 9B · Q4_K_M · 5,63 GB"));
    app.set_downloading(false);
    app.set_download_text(text(""));
    app.set_translator(setting(0, 0, "Đang chạy: GPU · Vulkan"));
    app.set_detector(setting(0, 0, "Đang chạy: GPU · DirectML"));
    app.set_ocr(setting(0, 0, "Đang chạy: GPU · DirectML"));
    app.set_restoration(true);
    app.set_restoration_actual(text("Đang chạy: GPU · DirectML"));
    app.set_advanced_open(false);
    app.set_context_size(text("16384"));
    app.set_max_tokens(text("4096"));
    app.set_temperature(text("0,2"));
    app.set_context_error(text(""));
    app.set_max_tokens_error(text(""));
    app.set_temperature_error(text(""));
    app.set_stages(model(vec![
        stage("Tìm chữ", StageState::Running, "GPU"),
        stage("Đọc chữ", StageState::Running, "CPU"),
        stage("Dịch", StageState::Running, "GPU"),
        stage("Phục hồi", StageState::Running, "CPU"),
    ]));
    app.set_headline(text("Sẵn sàng dịch"));
    app.set_headline_is_error(false);
    app.set_recovery_action(0);
    app.set_changes(0);
    app.set_save_summary(text(""));
    app.set_save_detail(text(""));
    app.set_save_blocked(text(""));
    app.set_saving(false);
    app.set_save_failed(false);
    app.set_save_steps(model(Vec::new()));
    app.set_save_failure(text(""));
    app.set_save_label(text("Lưu và nạp lại"));
    app.set_api_address(text("Extension kết nối tới 127.0.0.1:8767"));
    app.set_queue_text(text("Không có ảnh đang dịch. Cổng này chỉ nghe trên máy này."));
    app.set_browsers(model(vec![
        Segment { label: text("Chrome"), enabled: true },
        Segment { label: text("Edge"), enabled: true },
        Segment { label: text("Brave"), enabled: true },
        Segment { label: text("Firefox"), enabled: true },
    ]));
    app.set_browser(0);
    app.set_install_steps(model(vec![
        text("Mở trang Tiện ích (chrome://extensions) và bật Chế độ dành cho nhà phát triển."),
        text("Bấm “Tải tiện ích đã giải nén” rồi chọn thư mục extension bên dưới."),
        text("Mở một trang truyện và bấm Dịch trên ảnh."),
    ]));
    app.set_extension_folder(text(r"C:\Users\you\Manga-Lens\Manga-Lens-Local\app\dist\chromium"));
    app.set_data_folder(text(r"C:\Users\you\Manga-Lens\Manga-Lens-Local\app\.runtime"));
    app.set_last_error(text(""));
    app.set_version(text("Manga Lens 1.0.0 Beta 1"));
    app.set_paired_browsers(1);
    app.set_pairing_code(text(""));
    app.set_guide_open(false);
    app.set_guide_step(0);
    app.set_guide_model_done(true);
    app.set_guide_model_caption(text("Huihui-Qwen3.5-9B-abliterated đang chạy trên GPU."));
    app.set_guide_model_tone(Tone::Normal);
    app.set_guide_translated(true);
    app.set_guide_disk(text(r"Lưu vào C:\Users\you\Manga-Lens\Manga-Lens-Local\app\.runtime\models · cần 5,6 GB · ổ C: còn 118 GB trống."));
    app.set_guide_disk_short(false);
    app.set_guide_machine(text("Máy này: RAM 32 GB · GPU Intel(R) Arc(TM) 130T GPU (16GB)."));
}

/// Bắt đầu over a first start, at `step` (0 language … 3 first page).
fn guide(app: &AppWindow, step: i32) {
    first_run(app);
    app.set_guide_open(true);
    app.set_guide_step(step);
    app.set_ui_language(0);
    app.set_paired_browsers(0);
    app.set_guide_model_done(false);
    app.set_guide_model_caption(text("Model dịch chữ trong truyện sang ngôn ngữ bạn chọn. Dùng file GGUF bạn đã có, hoặc tải model mặc định."));
    app.set_guide_translated(false);
}

fn guide_language(app: &AppWindow) {
    guide(app, 0);
}

fn guide_language_en(app: &AppWindow) {
    guide(app, 0);
    app.set_ui_language(1);
}

fn guide_model(app: &AppWindow) {
    guide(app, 1);
}

fn guide_disk_short(app: &AppWindow) {
    guide(app, 1);
    app.set_guide_disk(text(r"Lưu vào D:\Manga Lens\Manga-Lens-Local\app\.runtime\models · cần 5,6 GB · ổ D: chỉ còn 3,2 GB trống. Giải phóng ổ D: hoặc chọn file GGUF có sẵn."));
    app.set_guide_disk_short(true);
}

fn guide_downloading(app: &AppWindow) {
    guide(app, 1);
    app.set_downloading(true);
    app.set_download_text(text("Đang tải Huihui-Qwen3.5-9B-abliterated: 2,1 / 5,6 GB (38 %)"));
    app.set_guide_model_caption(text("Đang tải model mặc định. Tải xong, bấm Nạp model."));
}

fn guide_chosen(app: &AppWindow) {
    guide(app, 1);
    app.set_gguf_name(text("Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf"));
    app.set_guide_model_caption(text("Đã chọn Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf. Bấm Nạp model để nạp và thử."));
    app.set_changes(1);
}

fn guide_loading(app: &AppWindow) {
    guide_chosen(app);
    app.set_saving(true);
    app.set_guide_model_caption(text("Đang nạp và thử model…"));
    app.set_save_steps(model(vec![
        step("Kiểm model dịch", StepState::Done, "3,2 giây"),
        step("Nạp 4 model", StepState::Active, "Đang nạp model (2/4)"),
    ]));
}

fn guide_ready(app: &AppWindow) {
    guide(app, 1);
    app.set_gguf_name(text("Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf"));
    app.set_guide_model_done(true);
    app.set_guide_model_caption(text("Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf đang chạy."));
}

fn guide_browser(app: &AppWindow) {
    guide_ready(app);
    app.set_guide_step(2);
}

fn guide_pairing(app: &AppWindow) {
    guide_browser(app);
    app.set_pairing_code(text("K7QM-4XPA-9RT2"));
}

fn guide_translate(app: &AppWindow) {
    guide_ready(app);
    app.set_paired_browsers(1);
    app.set_guide_step(3);
}

fn guide_done(app: &AppWindow) {
    guide_translate(app);
    app.set_guide_translated(true);
}

fn first_run(app: &AppWindow) {
    base(app);
    app.set_gguf_name(text(""));
    app.set_gguf_detail(text(""));
    app.set_translator(setting(0, 0, ""));
    app.set_detector(setting(0, 0, "Nạp sau khi có model dịch"));
    app.set_ocr(setting(0, 0, "Nạp sau khi có model dịch"));
    app.set_restoration_actual(text("Chờ nạp"));
    app.set_stages(model(vec![
        stage("Tìm chữ", StageState::Off, ""),
        stage("Đọc chữ", StageState::Off, ""),
        stage("Dịch", StageState::Off, ""),
        stage("Phục hồi", StageState::Off, ""),
    ]));
    app.set_headline(text("Chọn model dịch để bắt đầu"));
}

fn downloading(app: &AppWindow) {
    first_run(app);
    app.set_downloading(true);
    app.set_download_text(text("Đang tải Huihui-Qwen3.5-9B-abliterated: 2,1 / 5,6 GB (38 %) · còn khoảng 6 phút"));
    app.set_headline(text("Đang tải model dịch"));
}

fn loading(app: &AppWindow) {
    base(app);
    app.set_stages(model(vec![
        stage("Tìm chữ", StageState::Running, "GPU"),
        stage("Đọc chữ", StageState::Loading, "Đang nạp…"),
        stage("Dịch", StageState::Waiting, "Chờ"),
        stage("Phục hồi", StageState::Waiting, "Chờ"),
    ]));
    app.set_ocr(setting(0, 0, "Đang nạp…"));
    app.set_translator(setting(0, 0, "Chờ nạp"));
    app.set_restoration_actual(text("Chờ nạp"));
    app.set_headline(text("Đang nạp model (1/4)"));
}

fn ready(app: &AppWindow) {
    base(app);
}

fn dirty(app: &AppWindow) {
    base(app);
    app.set_detector(toned(1, 1, "CTD chỉ chạy được CPU", Tone::Caution));
    app.set_detector_devices(devices(false));
    app.set_ocr(setting(1, 0, "Đang chạy: GPU · DirectML"));
    app.set_changes(2);
    app.set_save_summary(text("2 thay đổi chưa lưu"));
    app.set_save_detail(text("Tìm vùng chữ → CTD · Đọc chữ → CharSpot small. Lưu sẽ dừng dịch và nạp lại model."));
}

fn dirty_blocked(app: &AppWindow) {
    dirty(app);
    app.set_save_blocked(text("Đợi 2 ảnh đang dịch xong rồi lưu."));
}

fn saving(app: &AppWindow) {
    dirty(app);
    app.set_saving(true);
    app.set_stages(model(vec![
        stage("Tìm chữ", StageState::Loading, "Đang kiểm…"),
        stage("Đọc chữ", StageState::Off, "Đã dừng"),
        stage("Dịch", StageState::Off, "Đã dừng"),
        stage("Phục hồi", StageState::Off, "Đã dừng"),
    ]));
    app.set_headline(text("Đang lưu thay đổi"));
    app.set_save_steps(model(vec![
        step("Dừng model đang chạy", StepState::Done, "1,4 giây"),
        step("Kiểm bộ tìm chữ CTD", StepState::Active, "Đang thử trên ảnh mẫu…"),
        step("Kiểm bộ đọc chữ CharSpot small", StepState::Pending, ""),
        step("Nạp lại 4 model", StepState::Pending, ""),
    ]));
}

fn save_failed(app: &AppWindow) {
    dirty(app);
    app.set_save_failed(true);
    app.set_save_steps(model(vec![
        step("Dừng model đang chạy", StepState::Done, "1,4 giây"),
        step("Kiểm bộ tìm chữ CTD", StepState::Done, "2,1 giây"),
        step("Kiểm bộ đọc chữ CharSpot small", StepState::Failed, "GPU báo thiếu bộ nhớ"),
        step("Khôi phục cấu hình cũ và nạp lại", StepState::Done, "6,8 giây"),
    ]));
    app.set_save_failure(text(
        "Chưa lưu. CharSpot small không nạp được trên GPU vì thiếu bộ nhớ. Đã khôi phục cấu hình cũ, app đang chạy như trước. Chọn CPU hoặc Tự động cho Đọc chữ rồi lưu lại.",
    ));
}

fn advanced_error(app: &AppWindow) {
    base(app);
    app.set_advanced_open(true);
    app.set_context_size(text("40000"));
    app.set_context_error(text("Phải từ 2.048 đến 16.384."));
    app.set_changes(1);
    app.set_save_summary(text("1 thay đổi chưa hợp lệ"));
    app.set_save_detail(text("Ngữ cảnh 16.384 → 40.000"));
    app.set_save_blocked(text("Sửa ô Ngữ cảnh trước khi lưu."));
}

fn runtime_error(app: &AppWindow) {
    base(app);
    app.set_stages(model(vec![
        stage("Tìm chữ", StageState::Running, "GPU"),
        stage("Đọc chữ", StageState::Failed, "Lỗi"),
        stage("Dịch", StageState::Running, "GPU"),
        stage("Phục hồi", StageState::Running, "CPU"),
    ]));
    app.set_ocr(toned(0, 0, "Dừng đột ngột lúc 21:04", Tone::Alarm));
    app.set_headline(text("Bộ đọc chữ đã dừng"));
    app.set_headline_is_error(true);
    app.set_recovery_action(1);
    app.set_last_error(text("21:04 OCR worker thoát với mã 3221225477"));
}

fn browser(app: &AppWindow) {
    base(app);
    app.set_page(1);
    app.set_queue_text(text("2 ảnh đang dịch, 1 đang chờ. Cổng này chỉ nghe trên máy này."));
}

fn system(app: &AppWindow) {
    base(app);
    app.set_page(2);
}

/// The ten languages of the core, as the app lists them: the comic's language
/// (only Japanese is read for now) and the translation's.
fn languages(english: bool) -> (ModelRc<Choice>, ModelRc<Choice>) {
    let names: [(&str, &str); 10] = [
        ("Tiếng Nhật", "Japanese"),
        ("Tiếng Việt", "Vietnamese"),
        ("Tiếng Anh", "English"),
        ("Tiếng Hàn", "Korean"),
        ("Tiếng Trung", "Chinese"),
        ("Tiếng Pháp", "French"),
        ("Tiếng Đức", "German"),
        ("Tiếng Tây Ban Nha", "Spanish"),
        ("Tiếng Thái", "Thai"),
        ("Tiếng Indonesia", "Indonesian"),
    ];
    let name = |pair: &(&'static str, &'static str)| -> &'static str { if english { pair.1 } else { pair.0 } };
    let unread = if english { "Text reading does not support it yet" } else { "Bộ đọc chữ chưa đọc được" };
    let source = names
        .iter()
        .enumerate()
        .map(|(index, pair)| Choice { title: text(name(pair)), caption: text(if index == 0 { "" } else { unread }), enabled: index == 0 })
        .collect();
    let target = names.iter().skip(1).map(|pair| Choice { title: text(name(pair)), caption: SharedString::new(), enabled: true }).collect();
    (model(source), model(target))
}

fn language(app: &AppWindow) {
    base(app);
    let (source, target) = languages(false);
    app.set_source_options(source);
    app.set_target_options(target);
    app.set_source_language(0);
    app.set_target_language(0);
    app.set_ui_language(0);
    app.set_page(3);
}

/// The texts the app fills in from Rust, as they read in English.
fn english_samples(app: &AppWindow) {
    app.set_stages(model(vec![
        stage("Detect", StageState::Running, "Running"),
        stage("Read", StageState::Running, "Running"),
        stage("Translate", StageState::Running, "Running"),
        stage("Restore", StageState::Running, "Running"),
    ]));
    app.set_headline(text("Ready to translate"));
}

fn language_en(app: &AppWindow) {
    language(app);
    english_samples(app);
    let (source, target) = languages(true);
    app.set_source_options(source);
    app.set_target_options(target);
    app.set_ui_language(1);
}

fn ready_en(app: &AppWindow) {
    ready(app);
    english_samples(app);
    app.set_ui_language(1);
}

// ---------- rendering ----------

fn save_png(app: &AppWindow, path: &Path) -> Result<(), Box<dyn Error>> {
    save_window(app.window(), path)
}

fn save_window(window: &slint::Window, path: &Path) -> Result<(), Box<dyn Error>> {
    let buffer = window.take_snapshot()?;
    let file = BufWriter::new(File::create(path)?);
    let mut encoder = png::Encoder::new(file, buffer.width(), buffer.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(buffer.as_bytes())?;
    writer.finish()?;
    Ok(())
}

struct Run {
    app: AppWindow,
    shots: Vec<Shot>,
    out: PathBuf,
    suffix: String,
    next: usize,
    error: Option<String>,
}

/// Stops the event loop. `main` reports an error unless every shot was saved, so a
/// stop for any reason (including an unexpected borrow conflict) is never silent.
fn stop(run: &Rc<RefCell<Run>>, error: Option<String>) {
    if let Some(message) = error
        && let Ok(mut state) = run.try_borrow_mut()
    {
        state.error = Some(message);
    }
    if let Err(quit) = slint::quit_event_loop()
        && let Ok(mut state) = run.try_borrow_mut()
    {
        state.error.get_or_insert_with(|| quit.to_string());
    }
}

/// Applies the next state, lets the window lay out and render, then snapshots it.
fn advance(run: &Rc<RefCell<Run>>) {
    let next = run.try_borrow().ok().and_then(|state| {
        let shot = state.shots.get(state.next)?;
        Some((shot.name, apply_shot(&state.app, shot)))
    });
    let Some((name, applied)) = next else {
        stop(run, None);
        return;
    };
    if let Err(error) = applied {
        stop(run, Some(format!("{name}: {error}")));
        return;
    }

    let run = Rc::clone(run);
    Timer::single_shot(Duration::from_millis(400), move || {
        let saved = match run.try_borrow() {
            Ok(state) => save_png(&state.app, &state.out.join(format!("{name}{}.png", state.suffix))),
            Err(busy) => Err(busy.into()),
        };
        if let Err(error) = saved {
            stop(&run, Some(format!("{name}: {error}")));
            return;
        }
        match run.try_borrow_mut() {
            Ok(mut state) => state.next += 1,
            Err(busy) => {
                stop(&run, Some(format!("{name}: {busy}")));
                return;
            }
        }
        advance(&run);
    });
}

fn apply_shot(app: &AppWindow, shot: &Shot) -> Result<(), slint::SelectBundledTranslationError> {
    (shot.apply)(app);
    app.set_theme_mode(match shot.scheme {
        Scheme::Light => 1,
        Scheme::Dark => 2,
    });
    slint::select_bundled_translation(if shot.english { "en" } else { "" })?;
    app.window().set_size(LogicalSize::new(shot.size.0, shot.size.1));
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let out = PathBuf::from(args.next().ok_or("usage: design-preview <output-dir> [suffix]")?);
    let suffix = args.next().map(|value| value.to_string_lossy().into_owned()).unwrap_or_default();
    std::fs::create_dir_all(&out)?;

    let app = AppWindow::new()?;
    app.show()?;
    let run = Rc::new(RefCell::new(Run { app, shots: shots(), out, suffix, next: 0, error: None }));
    let start = Rc::clone(&run);
    Timer::single_shot(Duration::from_millis(300), move || advance(&start));
    slint::run_event_loop()?;

    let state = run.try_borrow()?;
    if let Some(error) = &state.error {
        return Err(error.clone().into());
    }
    if state.next != state.shots.len() {
        return Err(format!("preview stopped after {} of {} states", state.next, state.shots.len()).into());
    }
    state.app.hide()?;
    let (out, suffix) = (state.out.clone(), state.suffix.clone());
    drop(state);
    uninstall_shots(&out, &suffix)
}

/// Uninstall.exe's status window in its phases (texts as `uninstall.rs` sets them).
fn uninstall_shots(out: &Path, suffix: &str) -> Result<(), Box<dyn Error>> {
    let states = [
        ("uninstall-checking", 1, "Đang kiểm tra thư mục Manga Lens…", "Chưa xóa gì. Đóng cửa sổ này để hủy."),
        ("uninstall-deleting-dark", 2, "Đang gỡ Manga Lens…", "Đừng tắt máy. Cửa sổ này tự đóng khi xong, rồi Manga Lens báo kết quả."),
        ("uninstall-asking", 1, "Gỡ Manga Lens?", r"Xóa Manga Lens và mọi dữ liệu bên trong thư mục:

C:\Users\you\Manga-Lens\Manga-Lens-Local

Gồm cấu hình, cache bản dịch, log và model mặc định nếu đã tải. File GGUF bạn chọn ở ngoài thư mục này được giữ nguyên. Extension gỡ riêng trong trình duyệt.

Việc xóa có thể mất một lúc; Manga Lens báo khi xong.

Tiếp tục?"),
        ("uninstall-asking-dark-en", 2, "Uninstall Manga Lens?", r"Delete Manga Lens and everything in its folder:

C:\Users\you\Manga-Lens\Manga-Lens-Local

Continue?"),
    ];
    let window = UninstallWindow::new()?;
    window.set_keep_text("Hủy".into());
    window.set_remove_text("Gỡ Manga Lens".into());
    window.show()?;
    for (name, mode, heading, detail) in states {
        window.set_theme_mode(mode);
        window.set_heading(heading.into());
        window.set_detail(detail.into());
        window.set_asking(name.starts_with("uninstall-asking"));
        let weak = window.as_weak();
        let path = out.join(format!("{name}{suffix}.png"));
        let saved: Rc<RefCell<Option<Result<(), String>>>> = Rc::default();
        let slot = Rc::clone(&saved);
        Timer::single_shot(Duration::from_millis(400), move || {
            let result = weak.upgrade().ok_or_else(|| "window gone".to_owned()).and_then(|window| save_window(window.window(), &path).map_err(|error| error.to_string()));
            if let Ok(mut slot) = slot.try_borrow_mut() {
                *slot = Some(result);
            }
            slint::quit_event_loop().ok();
        });
        slint::run_event_loop()?;
        saved.try_borrow_mut()?.take().ok_or("no snapshot")??;
    }
    window.hide()?;
    Ok(())
}
