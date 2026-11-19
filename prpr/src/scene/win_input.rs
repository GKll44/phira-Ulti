//! Windows input dialog backend backed by a single long-lived PowerShell host.
//!
//! The stock `inputbox` Windows backend spawns a fresh `powershell.exe` and
//! loads WinForms again for every dialog, so the form only shows up around a
//! second after the click. This backend pays that cost once in the background
//! at startup and afterwards feeds the waiting host one JSON request per line.

use std::{
    io::{self, BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{mpsc, Mutex},
    thread,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use inputbox::{backend::Backend, InputBox, InputMode, DEFAULT_CANCEL_LABEL, DEFAULT_OK_LABEL};
use serde_json::json;

const PS_SCRIPT: &str = include_str!("win_input.ps1");

/// `CREATE_NO_WINDOW`: the console-subsystem host must not flash a console.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type Callback = Box<dyn FnOnce(io::Result<Option<String>>) + Send>;

static TX: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);
static BACKEND: WarmInputBox = WarmInputBox;

pub fn backend() -> &'static dyn Backend {
    &BACKEND
}

/// Starts the host ahead of the first dialog so it shows up without delay.
pub fn warmup() {
    let _ = sender();
}

fn sender() -> mpsc::Sender<Job> {
    let mut guard = TX.lock().unwrap();
    guard
        .get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel();
            let _ = thread::Builder::new().name("input-host".to_owned()).spawn(move || run(rx));
            tx
        })
        .clone()
}

struct Job {
    request: String,
    callback: Callback,
}

fn run(rx: mpsc::Receiver<Job>) {
    let mut host = Host::start().ok();
    for Job { request, callback } in rx {
        let mut result = dispatch(&mut host, &request);
        if result.is_err() {
            // The host died between requests; retry once on a fresh one.
            host = None;
            result = dispatch(&mut host, &request);
        }
        callback(result);
    }
}

fn dispatch(host: &mut Option<Host>, request: &str) -> io::Result<Option<String>> {
    match host {
        Some(h) => h.request(request),
        None => {
            let mut h = Host::start()?;
            let result = h.request(request);
            *host = Some(h);
            result
        }
    }
}

struct Host {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Host {
    fn start() -> io::Result<Self> {
        let encoded = BASE64.encode(PS_SCRIPT.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>());
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NoLogo",
            "-NonInteractive",
            "-Sta",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ]);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Ok(Self { child, stdin, stdout })
    }

    fn request(&mut self, request: &str) -> io::Result<Option<String>> {
        self.stdin.write_all(request.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "input host exited"));
        }
        Self::decode(line.trim_end())
    }

    fn decode(line: &str) -> io::Result<Option<String>> {
        if line == "cancel" {
            return Ok(None);
        }
        let (kind, payload) = line.split_once(':').unwrap_or((line, ""));
        let text = || {
            BASE64
                .decode(payload)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
                .and_then(|bytes| String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)))
        };
        match kind {
            "ok" => Ok(Some(text()?)),
            "err" => Err(io::Error::other(text()?)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, format!("unexpected input host reply: {line}"))),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct WarmInputBox;

impl Backend for WarmInputBox {
    fn execute_async(&self, input: &InputBox, callback: Callback) -> io::Result<()> {
        let mode = match input.mode {
            InputMode::Text => "text",
            InputMode::Password => "password",
            InputMode::Multiline => "multiline",
        };
        let request = json!({
            "title": input.title,
            "prompt": input.prompt,
            "default": input.default,
            "mode": mode,
            "width": input.width,
            "height": input.height,
            "cancel_label": input.cancel_label.as_deref().unwrap_or(DEFAULT_CANCEL_LABEL),
            "ok_label": input.ok_label.as_deref().unwrap_or(DEFAULT_OK_LABEL),
            "auto_wrap": input.auto_wrap,
            "scroll_to_end": input.scroll_to_end,
        })
        .to_string();
        if let Err(err) = sender().send(Job { request, callback }) {
            (err.0.callback)(Err(io::Error::other("input host unavailable")));
        }
        Ok(())
    }
}
