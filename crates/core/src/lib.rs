//! Manga Lens engine core: everything that does not need a window.
//!
//! Behavior is checked against `tests/golden`.
#![forbid(unsafe_code)]

pub mod api;
pub mod api_budget;
pub mod api_client;
pub mod api_config;
pub mod api_key;
pub mod api_mode;
pub mod cache;
pub mod contracts;
pub mod download;
pub mod fsx;
pub mod gguf;
pub mod i18n;
pub mod identity;
pub mod jobs;
pub mod jstext;
pub mod language;
pub mod langid;
pub mod migrate;
pub mod pairing;
pub mod paths;
pub mod pipeline;
pub mod preferences;
pub mod projection;
pub mod save;
pub mod seal;
pub mod server;
pub mod settings;
pub mod text;
pub mod tls;
pub mod translator;
pub mod workers;
