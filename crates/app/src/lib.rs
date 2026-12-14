//! Desktop application library target: exposes the engine, window, view and OS
//! modules so integration tests can drive the scheduling loop in their own
//! process without racing process-wide `i18n` state against unit tests.
// OS calls that need `unsafe` live in manga-lens-sys only.
#![forbid(unsafe_code)]

pub mod engine;
pub mod log;
pub mod os;
pub mod preferences_writer;
pub mod view;
pub mod window;
