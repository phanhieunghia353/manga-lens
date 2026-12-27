//! A stand-in for the Python workers and llama-server, for supervisor tests only.
//! It is never part of a release (`cargo build -p manga-lens-app` does not build it).
//!
//!   --port N               serve /health (and /v1/chat/completions with --llama)
//!   --model M --device D   reported as detector/ocr model and requested device
//!   --ready-after-ms N     answer "not ready" until then
//!   --ready-when-file F    answer "not ready" until file F exists
//!   --exit-after-ms N      exit without warning, like a crashed worker
//!   --exit-when-file F     exit without warning as soon as file F exists
//!   --exit-message TEXT    with --exit-after-ms or --exit-when-file: write TEXT to stderr first, as a Python worker does
//!   --child-port N         start a grandchild that listens on N
//!   --sleep-port N         (grandchild) listen on N and do nothing else
//!   --llama --api-key-file F   check the `Authorization` bearer key against file F
//!   --restoration-failed   report the restoration model as not loaded
//!   --no-proof             answer /health without the proof (an impostor)
//!   --serve-in-child       let a child process serve the port (not the started one)
//!   --record-auth F        append a line to F for every request carrying `Authorization`
//!   --read-model F         read file F fully at startup, before serving health
//!   --model-read-file S    after --read-model succeeds, create file S (the model is loaded)
//!   --stderr-hex HEX       write these bytes (hex) to stderr at startup: the worker's log, as llama-server's load lines
//!   --stderr-filler-mib N  write N MiB of device-free ASCII lines to stderr right after --stderr-hex
//!   --stderr-hex-after HEX write these bytes (hex) to stderr after --stderr-filler-mib
//!   --execution D          the `execution.device` reported by /health (default "cpu"); --execution-none omits it
//!   --execution-file F     when file F exists, /health reports its content as `execution.device` instead
//! Python mode checks `X-Manga-Worker-Secret` against `MANGA_LENS_WORKER_SECRET`
//! on requests, and proves the secret on `/health` like `reader/service.py`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

struct Options {
    values: HashMap<String, String>,
    flags: Vec<String>,
}

impl Options {
    fn parse() -> Self {
        let mut values = HashMap::new();
        let mut flags = Vec::new();
        let mut args = std::env::args().skip(1).peekable();
        while let Some(arg) = args.next() {
            let Some(name) = arg.strip_prefix("--") else { continue };
            match args.peek() {
                Some(next) if !next.starts_with("--") => {
                    values.insert(name.to_owned(), next.clone());
                    args.next();
                }
                _ => flags.push(name.to_owned()),
            }
        }
        Self { values, flags }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    fn number(&self, name: &str) -> Option<u64> {
        self.get(name).and_then(|value| value.parse().ok())
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|flag| flag == name)
    }
}

fn main() -> ExitCode {
    let options = Options::parse();
    if let Some(port) = options.number("sleep-port") {
        return sleep_forever(port);
    }
    if options.flag("serve-in-child") {
        let Ok(program) = std::env::current_exe() else { return ExitCode::from(2) };
        let args: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--serve-in-child").collect();
        return match Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status() {
            Ok(_) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(2),
        };
    }
    let Some(port) = options.number("port").and_then(|port| u16::try_from(port).ok()) else { return ExitCode::from(2) };
    if let Some(model) = options.get("read-model")
        && let Err(error) = std::fs::read(model)
    {
        if std::io::stderr().write_all(format!("error loading model: {error}\n").as_bytes()).is_err() {
            return ExitCode::from(4);
        }
        return ExitCode::from(5);
    }
    if let Some(signal) = options.get("model-read-file")
        && std::fs::write(signal, b"").is_err()
    {
        return ExitCode::from(6);
    }
    if let Some(hex) = options.get("stderr-hex") {
        let Some(bytes) = decode_hex(hex) else { return ExitCode::from(7) };
        if std::io::stderr().write_all(&bytes).and_then(|()| std::io::stderr().flush()).is_err() {
            return ExitCode::from(4);
        }
    }
    if let Some(mib) = options.number("stderr-filler-mib") {
        const LINE: &[u8] = b"0.00.000.000 I filler_padding_line_without_keywords_0123456789a\n";
        let chunk = LINE.repeat(1024);
        let Some(chunks) = usize::try_from(mib).ok().and_then(|n| n.checked_mul(16)) else {
            return ExitCode::from(7);
        };
        let mut stderr = std::io::stderr().lock();
        for _ in 0..chunks {
            if stderr.write_all(&chunk).is_err() {
                return ExitCode::from(4);
            }
        }
        if stderr.flush().is_err() {
            return ExitCode::from(4);
        }
    }
    if let Some(hex) = options.get("stderr-hex-after") {
        let Some(bytes) = decode_hex(hex) else { return ExitCode::from(7) };
        if std::io::stderr().write_all(&bytes).and_then(|()| std::io::stderr().flush()).is_err() {
            return ExitCode::from(4);
        }
    }
    let mut grandchild = None;
    if let Some(child_port) = options.get("child-port") {
        let Ok(program) = std::env::current_exe() else { return ExitCode::from(2) };
        match Command::new(program).args(["--sleep-port", child_port]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(child) => grandchild = Some(child),
            Err(_) => return ExitCode::from(2),
        }
    }
    let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else { return ExitCode::from(3) };
    if listener.set_nonblocking(true).is_err() {
        return ExitCode::from(3);
    }
    let started = Instant::now();
    let exit_after = options.number("exit-after-ms").map(Duration::from_millis);
    let exit_file = options.get("exit-when-file").map(std::path::Path::new);
    let mut last_file_check: Option<Instant> = None;
    loop {
        let should_exit_on_file = exit_file.is_some_and(|path| {
            let due = last_file_check.is_none_or(|last| last.elapsed() >= Duration::from_millis(20));
            if due {
                last_file_check = Some(Instant::now());
                path.exists()
            } else {
                false
            }
        });
        if exit_after.is_some_and(|after| started.elapsed() >= after) || should_exit_on_file {
            if let Some(message) = options.get("exit-message") {
                // The worker's stderr is its log file; nothing to do if it is gone.
                if std::io::stderr().write_all(format!("{message}
").as_bytes()).is_err() {
                    return ExitCode::from(4);
                }
            }
            // Leave the grandchild running, as a crashed process would.
            drop(grandchild);
            // End at once, as a crash does: nothing is dropped, so the port is
            // closed by Windows as it ends the process, never before. A closed
            // port then means the process is ending.
            std::process::exit(1);
        }
        match listener.accept() {
            Ok((stream, _)) => serve(stream, &options, started),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len()).step_by(2).map(|at| hex.get(at..at + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok())).collect()
}

/// The device /health reports, as the options and the switch file say.
fn execution(options: &Options) -> Option<String> {
    if options.flag("execution-none") {
        return None;
    }
    if let Some(file) = options.get("execution-file")
        && let Ok(device) = std::fs::read_to_string(file)
    {
        return Some(device.trim().to_owned());
    }
    Some(options.get("execution").unwrap_or("cpu").to_owned())
}

fn sleep_forever(port: u64) -> ExitCode {
    let Ok(port) = u16::try_from(port) else { return ExitCode::from(2) };
    let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else { return ExitCode::from(3) };
    for stream in listener.incoming() {
        drop(stream);
    }
    ExitCode::SUCCESS
}

fn serve(stream: TcpStream, options: &Options, started: Instant) {
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    // A recorder that cannot record must not look like "nothing seen": it
    // answers 500, which the control test turns into a failure.
    let recorded = match options.get("record-auth") {
        Some(record) if headers.contains_key("authorization") => std::fs::OpenOptions::new().create(true).append(true).open(record).and_then(|mut file| writeln!(file, "{method} {path}")).is_ok(),
        _ => true,
    };
    let (status, reply) = if recorded { answer(&method, &path, &headers, options, started) } else { ("500 Internal Server Error", r#"{"error":"recorder failed"}"#.to_owned()) };
    let secret = std::env::var("MANGA_LENS_WORKER_SECRET").unwrap_or_default();
    let proof = match headers.get("x-manga-worker-nonce") {
        Some(nonce) if path == "/health" && !secret.is_empty() && !options.flag("no-proof") => {
            format!("X-Manga-Worker-Proof: {}\r\n", manga_lens_core::workers::proof::sign(&secret, nonce))
        }
        _ => String::new(),
    };
    let mut stream = reader.into_inner();
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{proof}Connection: close\r\n\r\n{reply}", reply.len());
    if stream.write_all(response.as_bytes()).is_err() {
        // The test client went away; nothing to report to.
    }
}

fn authorized(headers: &HashMap<String, String>, options: &Options) -> bool {
    if options.flag("llama") {
        let key = options.get("api-key-file").and_then(|file| std::fs::read_to_string(file).ok()).unwrap_or_default();
        return headers.get("authorization").is_some_and(|value| *value == format!("Bearer {}", key.trim()));
    }
    let secret = std::env::var("MANGA_LENS_WORKER_SECRET").unwrap_or_default();
    !secret.is_empty() && headers.get("x-manga-worker-secret") == Some(&secret)
}

fn answer(method: &str, path: &str, headers: &HashMap<String, String>, options: &Options, started: Instant) -> (&'static str, String) {
    // Like the real workers, /health needs no secret; it proves the secret instead.
    if path != "/health" && !authorized(headers, options) {
        return ("403 Forbidden", r#"{"error":"Local module requests only."}"#.to_owned());
    }
    let ready_after = options.number("ready-after-ms").is_none_or(|after| started.elapsed() >= Duration::from_millis(after));
    let ready_file = options.get("ready-when-file").is_none_or(|path| std::path::Path::new(path).exists());
    let ready = ready_after && ready_file;
    match (method, path) {
        ("GET", "/health") if !ready => ("503 Service Unavailable", r#"{"ready":false}"#.to_owned()),
        ("GET", "/health") if options.flag("llama") => ("200 OK", r#"{"status":"ok"}"#.to_owned()),
        ("GET", "/health") => {
            let (model, device) = (options.get("model").unwrap_or("none"), options.get("device").unwrap_or("auto"));
            let execution = execution(options).map_or_else(String::new, |device| format!(r#","execution":{{"device":"{device}"}}"#));
            let section = format!(r#"{{"model":"{model}","requestedDevice":"{device}"{execution}}}"#);
            let restoration = !options.flag("restoration-failed");
            ("200 OK", format!(r#"{{"ready":true,"detector":{section},"ocr":{section},"restoration":{{"ready":{restoration}{execution}}}}}"#))
        }
        ("POST", "/v1/chat/completions") if options.flag("llama") => {
            let content = r#"{\"translations\":{\"sample_1\":\"Xin chào. Hôm nay trời đẹp nhỉ.\",\"sample_2\":\"Cảm ơn. Mai gặp lại!\"}}"#;
            ("200 OK", format!(r#"{{"choices":[{{"finish_reason":"stop","message":{{"content":"{content}"}}}}]}}"#))
        }
        _ => ("404 Not Found", r#"{"error":"Not found."}"#.to_owned()),
    }
}
