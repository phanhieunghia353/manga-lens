//! Compiles the Slint UI into Rust code at build time.
//!
//! Every `@tr` string is written in Vietnamese, the source language; the other
//! languages come from `translations/<lang>/LC_MESSAGES/manga-lens-ui.po` and are
//! bundled into the exe (`slint::select_bundled_translation`). Strings carry no
//! context, so one Vietnamese sentence has one translation wherever it appears.

fn main() -> Result<(), slint_build::CompileError> {
    // Element debug info lets the UI keyboard tests (crates/app/tests/ui_keyboard.rs)
    // find elements; only dev and test builds carry it, the release exe does not.
    let debug_build = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
    let config = slint_build::CompilerConfiguration::new()
        .with_debug_info(debug_build)
        .with_style("fluent".into())
        .with_edition((1, 19))
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config)
}
