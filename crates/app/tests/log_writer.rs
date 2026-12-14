//! Tests for `manga_lens_app::log`: English-only log lines, level filter,
//! UTC ISO-8601 timestamps, home folder redaction, newline escaping, 2 KiB
//! line cap, rotation, bounded queue dropping, enable/disable, delete,
//! `is_off`/`set_off` marker persistence, and write-error handling.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use manga_lens_app::log::{self, LogConfig, Logger, Switch};
use manga_lens_core::i18n::{self, Lang, Msg};

struct TrError;

impl fmt::Display for TrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match i18n::current() {
            Lang::Vi => "Lỗi tiếng Việt",
            Lang::En => "English error text",
        };
        f.write_str(text)
    }
}

#[test]
fn log_writes_english_while_i18n_is_vietnamese_and_filters_debug() {
    let dir = tempfile::tempdir().unwrap();
    i18n::set(Lang::Vi);

    let (logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();
    tracing::subscriber::with_default(logger, || {
        tracing::debug!(target: "manga_lens_app::tests", "debug hidden");
        tracing::info!(target: "manga_lens_app::tests", "info visible");
        tracing::warn!(target: "manga_lens_app::tests", error = %TrError, "warn visible");
        tracing::error!(target: "manga_lens_app::tests", "error visible");
    });

    assert_eq!(i18n::current(), Lang::Vi);
    assert!(handle.flush(Duration::from_secs(5)));

    let content = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
    assert!(!content.contains("debug hidden"));
    assert!(content.contains("info visible"));
    assert!(content.contains("warn visible"));
    assert!(content.contains("error visible"));
    assert!(content.contains("English error text"));
    assert!(!content.contains("Lỗi tiếng Việt"));

    // Verify ISO-8601 UTC timestamp with Z on each line.
    for line in content.lines() {
        let ts = line.split(' ').next().unwrap_or("");
        assert!(ts.ends_with('Z'), "timestamp must end with Z: {line}");
        assert!(ts.contains('T'), "timestamp must be ISO-8601: {line}");
        assert!(ts.len() >= 20, "timestamp too short: {line}");
    }
}

#[test]
fn log_redacts_home_folder_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = LogConfig::new(dir.path().to_path_buf());
    cfg.home = Some(PathBuf::from(r"C:\Users\TestUser"));

    let (logger, handle) = Logger::new(cfg).unwrap();
    tracing::subscriber::with_default(logger, || {
        tracing::info!(target: "manga_lens_app::tests", path = r"C:\Users\TestUser\Documents\a.gguf", "exact case");
        tracing::info!(target: "manga_lens_app::tests", path = r"c:\users\testuser\Downloads\b.gguf", "different case");
    });

    assert!(handle.flush(Duration::from_secs(5)));
    let content = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
    assert!(content.contains("%USERPROFILE%"));
    assert!(!content.contains("TestUser"));
    assert!(!content.contains("testuser"));
}

#[test]
fn log_escapes_newlines_and_caps_line_length_to_2_kib() {
    let dir = tempfile::tempdir().unwrap();
    let (logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();
    let long_value = "x".repeat(4096);

    tracing::subscriber::with_default(logger, || {
        tracing::info!(target: "manga_lens_app::tests", detail = "line1\nline2\r\nline3", "multiline");
        tracing::info!(target: "manga_lens_app::tests", big = %long_value, "oversized");
    });

    assert!(handle.flush(Duration::from_secs(5)));
    let content = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2);

    let first = lines.first().copied().unwrap_or("");
    assert!(first.contains("multiline"));
    assert!(first.contains("line1"));
    assert!(first.contains("line2"));
    assert!(first.contains("line3"));

    for line in lines {
        assert!(line.len() <= 2048, "line exceeded 2 KiB: {} bytes", line.len());
    }
}

#[test]
fn log_rotates_and_keeps_only_current_and_previous_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = LogConfig::new(dir.path().to_path_buf());
    cfg.max_bytes = 4096;

    let (logger, handle) = Logger::new(cfg).unwrap();
    let payload = "a".repeat(120);
    tracing::subscriber::with_default(logger, || {
        for i in 0..100 {
            tracing::info!(target: "manga_lens_app::tests", seq = i, data = %payload, "rotation entry");
        }
    });

    assert!(handle.flush(Duration::from_secs(5)));

    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["manga-lens.log", "manga-lens.log.1"]);

    for name in &names {
        let bytes = std::fs::metadata(dir.path().join(name)).unwrap().len();
        assert!(
            bytes <= 4096 + 2048,
            "{name} exceeded max_bytes + one line: {bytes} bytes",
        );
    }
}

#[test]
fn log_bounded_queue_drops_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = LogConfig::new(dir.path().to_path_buf());
    cfg.queue = 1;

    let (logger, handle) = Logger::new(cfg).unwrap();
    let payload = "q".repeat(200);
    let start = Instant::now();

    tracing::subscriber::with_default(logger, || {
        for i in 0..500 {
            tracing::info!(target: "manga_lens_app::tests", seq = i, data = %payload, "burst event");
        }
    });

    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(handle.flush(Duration::from_secs(5)));

    let content = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
    assert!(
        handle.dropped() > 0 || content.contains("dropped"),
        "expected dropped lines with queue=1 burst",
    );
}

#[test]
fn log_enable_disable_and_delete_app_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = LogConfig::new(dir.path().to_path_buf());
    cfg.max_bytes = 1024;

    let (logger, handle) = Logger::new(cfg).unwrap();
    assert!(handle.enabled());

    tracing::subscriber::with_default(logger, || {
        tracing::info!(target: "manga_lens_app::tests", "before off");
        assert!(handle.flush(Duration::from_secs(5)));

        handle.set_enabled(false);
        assert!(!handle.enabled());
        tracing::info!(target: "manga_lens_app::tests", "while off");
        assert!(handle.flush(Duration::from_secs(5)));

        let content_while_off = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
        assert!(content_while_off.contains("before off"));
        assert!(!content_while_off.contains("while off"));

        handle.set_enabled(true);
        assert!(handle.enabled());
        let pad = "r".repeat(300);
        for i in 0..10 {
            tracing::info!(target: "manga_lens_app::tests", seq = i, data = %pad, "after on");
        }
        assert!(handle.flush(Duration::from_secs(5)));
    });

    let worker_log = dir.path().join("translator.stderr.log");
    std::fs::write(&worker_log, "worker output").unwrap();
    assert!(dir.path().join("manga-lens.log").exists());
    assert!(dir.path().join("manga-lens.log.1").exists());

    handle.delete().unwrap();
    assert!(!dir.path().join("manga-lens.log").exists());
    assert!(!dir.path().join("manga-lens.log.1").exists());
    assert!(worker_log.exists());
}

#[test]
fn log_off_marker_persists_across_calls() {
    let runtime = tempfile::tempdir().unwrap();
    assert!(!log::is_off(runtime.path()));

    log::set_off(runtime.path(), true).unwrap();
    assert!(log::is_off(runtime.path()));

    log::set_off(runtime.path(), false).unwrap();
    assert!(!log::is_off(runtime.path()));
}

#[test]
fn log_write_error_sets_failed_without_panicking() {
    let temp = tempfile::tempdir().unwrap();
    let file_path = temp.path().join("not-a-directory");
    std::fs::write(&file_path, "occupy path").unwrap();

    let (logger, handle) = Logger::new(LogConfig::new(file_path)).unwrap();
    tracing::subscriber::with_default(logger, || {
        tracing::error!(target: "manga_lens_app::tests", "should not panic on write error");
    });

    assert!(!handle.flush(Duration::from_secs(5)));
    assert!(handle.failed());
}

#[test]
fn log_writes_captured_msg_in_english_when_made_in_vietnamese() {
    let dir = tempfile::tempdir().unwrap();
    i18n::set(Lang::Vi);
    let msg = Msg::capture(|| {
        match i18n::current() {
            Lang::Vi => "Lỗi đã giữ tiếng Việt",
            Lang::En => "Kept English error",
        }
        .to_owned()
    });
    assert_eq!(msg.get(), "Lỗi đã giữ tiếng Việt");

    let (logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();
    tracing::subscriber::with_default(logger, || {
        tracing::warn!(target: "manga_lens_app::tests", error = %msg, "kept msg logged");
    });

    assert_eq!(i18n::current(), Lang::Vi);
    assert!(handle.flush(Duration::from_secs(5)));

    let content = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
    assert!(content.contains("kept msg logged"));
    assert!(content.contains("Kept English error"));
    assert!(!content.contains("Lỗi đã giữ tiếng Việt"));
}

#[test]
fn log_writes_only_manga_lens_targets() {
    let dir = tempfile::tempdir().unwrap();
    let (logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();

    tracing::subscriber::with_default(logger, || {
        tracing::info!(target: "hyper::proto::h1", "dependency line");
        tracing::warn!(target: "reqwest::connect", "dependency warn");
        tracing::error!(target: "hyper::error", "dependency error");
        tracing::info!(target: "manga_lens_core::server", "own line");
        tracing::info!(target: "MangaLens", "app binary line");
        tracing::info!(target: "Uninstall", "uninstall binary line");
    });

    assert!(handle.flush(Duration::from_secs(5)));
    let content = std::fs::read_to_string(dir.path().join("manga-lens.log")).unwrap();
    assert!(!content.contains("dependency line"));
    assert!(!content.contains("dependency warn"));
    assert!(!content.contains("dependency error"));
    assert!(content.contains("own line"));
    assert!(content.contains("app binary line"));
    assert!(content.contains("uninstall binary line"));
}

#[test]
fn log_switch_applies_latest_choice() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let (_logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();
    let switch = Switch::new(handle.clone(), runtime.path().to_path_buf());

    switch.want(true);
    switch.want(false);
    assert!(!switch.apply().unwrap());
    assert!(log::is_off(runtime.path()));
    assert!(!handle.enabled());

    switch.want(false);
    switch.want(true);
    assert!(switch.apply().unwrap());
    assert!(switch.apply().unwrap());
    assert!(!log::is_off(runtime.path()));
    assert!(handle.enabled());
}

#[test]
fn log_switch_concurrent_want_and_apply_converges_to_final_choice() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let (_logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();
    let switch = std::sync::Arc::new(Switch::new(handle.clone(), runtime.path().to_path_buf()));

    let mut threads = Vec::with_capacity(8);
    for i in 0..8usize {
        let sw = std::sync::Arc::clone(&switch);
        let x = i % 2 == 0;
        threads.push(std::thread::spawn(move || {
            sw.want(x);
            sw.apply().unwrap();
        }));
    }
    for t in threads {
        t.join().unwrap();
    }

    switch.want(false);
    assert!(!switch.apply().unwrap());
    assert!(log::is_off(runtime.path()));
    assert!(!handle.enabled());

    switch.want(true);
    assert!(switch.apply().unwrap());
    assert!(!log::is_off(runtime.path()));
    assert!(handle.enabled());
}

#[test]
fn log_respects_max_bytes_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("manga-lens.log"), vec![b'x'; 4090]).unwrap();

    let mut cfg = LogConfig::new(dir.path().to_path_buf());
    cfg.max_bytes = 4096;
    let (logger, handle) = Logger::new(cfg).unwrap();

    let payload = "b".repeat(160);
    tracing::subscriber::with_default(logger, || {
        tracing::info!(target: "manga_lens_app::tests", data = %payload, "restart line");
    });

    assert!(handle.flush(Duration::from_secs(5)));
    let current_len = std::fs::metadata(dir.path().join("manga-lens.log")).unwrap().len();
    assert!(current_len <= 4096, "manga-lens.log exceeded 4096 bytes: {current_len}");
    assert!(dir.path().join("manga-lens.log.1").exists());
}

#[test]
fn log_failed_rotation_stops_all_writing() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("manga-lens.log.1");
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("keep"), b"non-empty").unwrap();

    let mut cfg = LogConfig::new(dir.path().to_path_buf());
    cfg.max_bytes = 1024;
    let (logger, handle) = Logger::new(cfg).unwrap();

    let payload = "c".repeat(200);
    tracing::subscriber::with_default(logger, || {
        for i in 0..20 {
            tracing::info!(target: "manga_lens_app::tests", seq = i, data = %payload, "fill before failed rotation");
        }
        let _flushed = handle.flush(Duration::from_secs(5));
        assert!(handle.failed());

        let len_after_fail = std::fs::metadata(dir.path().join("manga-lens.log")).unwrap().len();
        assert!(
            len_after_fail <= 1024,
            "manga-lens.log exceeded 1024 bytes on failed rotation: {len_after_fail}",
        );
        for i in 0..10 {
            tracing::info!(target: "manga_lens_app::tests", seq = i, data = %payload, "after failed rotation");
        }
        let _flushed = handle.flush(Duration::from_secs(5));
        let len_later = std::fs::metadata(dir.path().join("manga-lens.log")).unwrap().len();
        assert_eq!(len_later, len_after_fail);
    });
}

#[test]
fn log_delete_removes_previous_even_when_main_fails() {
    let dir = tempfile::tempdir().unwrap();
    let main_dir = dir.path().join("manga-lens.log");
    std::fs::create_dir(&main_dir).unwrap();
    std::fs::write(main_dir.join("keep"), b"non-empty").unwrap();

    let prev_file = dir.path().join("manga-lens.log.1");
    std::fs::write(&prev_file, b"previous log").unwrap();

    let (_logger, handle) = Logger::new(LogConfig::new(dir.path().to_path_buf())).unwrap();
    assert!(handle.delete().is_err());
    assert!(!prev_file.exists());
    assert!(main_dir.exists());
}
