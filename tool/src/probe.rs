//! `cargo registry try`: installs a package in a folder of its own, starts its
//! command and says hello as Kiln does (LSP's `initialize`, or the Debug
//! Adapter Protocol's), then deletes it all. Nothing goes in Kiln's folders,
//! nor in yours: the tools have caches, and the servers a home, of their own.
use crate::install::{self, Machine, Step};
use crate::{BUILT_IN, Result, at};
use serde_json::{Map, Value as Json, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

/// For the answer to `initialize`: a JVM starting on a busy machine.
const TIMEOUT: Duration = Duration::from_secs(60);
/// For the diagnostics of `--open`'s file.
const DIAGNOSTICS: Duration = Duration::from_secs(15);

pub enum Outcome {
    Answered(String),
    Skipped(String),
}

/// A file to open once the server answers: its language id, its path.
pub struct Open {
    pub language: String,
    pub file: PathBuf,
}

/// `package` as Kiln would use it; `folder` is deleted after.
pub fn try_package(package: &Map<String, Json>, folder: &Path, caches: &Path, open: Option<&Open>) -> Result<Outcome> {
    let done = install_and_ask(package, folder, caches, open);
    end_all(folder);
    let removed = remove(folder).and_then(|()| remove(&home()));
    let outcome = done?;
    removed?;
    Ok(outcome)
}

/// The servers' home, instead of yours. In the temporary folder: a socket in it
/// (Biome's) wants a path of a hundred characters at most.
fn home() -> PathBuf {
    env::temp_dir().join(format!("kiln-try-{}", std::process::id()))
}

/// Ends what still runs from `folder`: Biome's server is not a child of what
/// was started. (On Windows, one left keeps its folder from being deleted: said.)
fn end_all(folder: &Path) {
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let started = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&started).contains(&*folder.to_string_lossy()) {
            let _ = Command::new("kill").arg("-KILL").arg(entry.file_name()).status();
        }
    }
}

pub fn remove(folder: &Path) -> Result<()> {
    if folder.exists() { fs::remove_dir_all(folder).map_err(at(folder)) } else { Ok(()) }
}

/// The servers and debug adapters it has: what it is, its section, its command.
fn commands(package: &Map<String, Json>) -> Vec<(&'static str, Json, String)> {
    let kiln = package.get("kiln").cloned().unwrap_or_default();
    let mut all = Vec::new();
    for kind in ["server", "checker", "debugger"] {
        if let Some(command) = kiln[kind]["command"].as_str() {
            all.push((kind, kiln[kind].clone(), command.to_owned()));
        }
    }
    // A plugin that comes with Kiln starts it.
    let started = BUILT_IN.iter().find(|(id, _)| kiln["needs"] == *id).map_or(&[][..], |(_, commands)| commands);
    for command in started {
        let program = command.split(' ').next().unwrap_or_default();
        if package.get("bin").is_some_and(|bin| bin.get(program).is_some()) {
            all.push(("checker", json!({}), (*command).to_owned()));
        }
    }
    all
}

fn install_and_ask(package: &Map<String, Json>, folder: &Path, caches: &Path, open: Option<&Open>) -> Result<Outcome> {
    let (here, there) = (folder.join("here"), folder.join("there"));
    let (here, there) = if cfg!(windows) {
        (Machine::windows(here), Machine::linux(there))
    } else {
        (Machine::linux(here), Machine::windows(there))
    };
    let uv = install::find_program("uv").is_some();
    let plan = match install::plan(package, &here, uv) {
        Ok(plan) => plan,
        Err(e) => return Ok(Outcome::Skipped(e)),
    };
    let missing: Vec<&str> = plan.needs.iter().filter(|n| install::find_program(n).is_none()).map(String::as_str).collect();
    if !missing.is_empty() {
        return Ok(Outcome::Skipped(format!("needs {}", missing.join(", "))));
    }
    // What the tools download stays in `caches`.
    let mut env: Vec<(String, PathBuf)> = [
        ("npm_config_cache", "npm"),
        ("UV_CACHE_DIR", "uv"),
        ("PIP_CACHE_DIR", "pip"),
        ("CARGO_TARGET_DIR", "cargo"),
        ("GOMODCACHE", "go/mod"),
        ("GOCACHE", "go/build"),
    ]
    .map(|(name, place)| (name.to_owned(), caches.join(place)))
    .into();
    env.push(("GOFLAGS".into(), "-modcacherw".into())); // else it cannot be deleted
    let start = Instant::now();
    install::run(&plan, &here, &env, false)?;
    let mut said = vec![format!("installed in {:.0} s, {} MB", start.elapsed().as_secs_f64(), size(&here.root) >> 20)];

    let commands = commands(package);
    if commands.is_empty() {
        return Ok(Outcome::Skipped("no command to start".into()));
    }
    for (kind, tool, command) in &commands {
        let answer = match *kind {
            "debugger" => ask_debugger(tool, command, &here.root),
            _ => ask_server(tool, command, &here.root, open, *kind == "checker"),
        };
        said.push(format!("{kind}: {}", answer.map_err(|e| format!("{command}: {e}"))?));
    }
    remove(&here.root)?;

    // The other system's files, as far as they can be looked at from here.
    said.push(match install::plan(package, &there, uv) {
        Err(e) => format!("{}: {e}", there.name()),
        Ok(plan) if plan.steps.iter().any(|s| matches!(s, Step::Fetch { .. })) => {
            install::run(&plan, &there, &[], true).map_err(|e| format!("{}: {e}", there.name()))?;
            format!("{}: its files are there", there.name())
        }
        Ok(plan) => format!("{}: through {}", there.name(), plan.needs.join(", ")),
    });
    Ok(Outcome::Answered(said.join("; ")))
}

fn size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries.flatten().map(|e| if e.file_type().is_ok_and(|t| t.is_dir()) { size(&e.path()) } else { e.metadata().map_or(0, |m| m.len()) }).sum()
}

// ------------------------------------------------------------------- processes

/// A program started from the package's bin folder; killed with its children.
struct Running {
    child: Child,
    errors: Arc<Mutex<Vec<u8>>>, // what it wrote on stderr, so far
}

impl Running {
    fn start(command: &str, root: &Path, from: &Path, piped: bool) -> Result<Self> {
        let mut parts = command.split_whitespace();
        let program = root.join("bin").join(parts.next().unwrap_or_default());
        let program = if cfg!(windows) { program.with_added_extension("cmd") } else { program };
        let home = home();
        for dir in [&home, from] {
            fs::create_dir_all(dir).map_err(at(dir))?;
        }
        let mut path = vec![root.join("bin")];
        path.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
        let mut start = Command::new(&program);
        start.args(parts).current_dir(from).env("PATH", env::join_paths(path).map_err(|e| e.to_string())?);
        for name in ["HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"] {
            start.env(name, &home);
        }
        let pipe = || if piped { Stdio::piped() } else { Stdio::null() };
        start.stdin(pipe()).stdout(pipe()).stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut start, 0);
        let mut child = start.spawn().map_err(at(&program))?;
        let errors = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut from) = child.stderr.take() {
            let errors = errors.clone();
            thread::spawn(move || {
                let mut chunk = [0; 4096];
                while let Ok(n @ 1..) = from.read(&mut chunk) {
                    errors.lock().unwrap().extend(&chunk[..n]);
                }
            });
        }
        Ok(Self { child, errors })
    }

    /// Ends it, if it has not; the last lines it wrote on stderr.
    fn stop(&mut self) -> String {
        if self.child.try_wait().is_ok_and(|ended| ended.is_some()) && cfg!(windows) {
            return self.said();
        }
        let id = self.child.id().to_string();
        let kill: [&str; 4] = if cfg!(windows) { ["taskkill", "/T", "/F", "/PID"] } else { ["kill", "-s", "KILL", "--"] };
        let target = if cfg!(windows) { id } else { format!("-{id}") }; // its process group
        let _ = Command::new(kill[0]).args(&kill[1..]).arg(target).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.said()
    }

    fn said(&self) -> String {
        let said = String::from_utf8_lossy(&self.errors.lock().unwrap()).into_owned();
        let lines: Vec<&str> = said.trim_end().lines().collect();
        lines[lines.len().saturating_sub(8)..].join("\n")
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------------- messages

/// Messages with a Content-Length header: LSP's and DAP's.
struct Wire {
    out: Box<dyn Write>,
    messages: Receiver<Json>,
}

impl Wire {
    fn new(out: impl Write + 'static, from: impl Read + Send + 'static) -> Self {
        let (send, messages) = channel();
        thread::spawn(move || {
            let mut from = BufReader::new(from);
            while let Some(message) = read_message(&mut from) {
                if send.send(message).is_err() {
                    break;
                }
            }
        });
        Self { out: Box::new(out), messages }
    }

    fn send(&mut self, message: &Json) -> Result<()> {
        let text = message.to_string();
        write!(self.out, "Content-Length: {}\r\n\r\n{text}", text.len()).and_then(|()| self.out.flush()).map_err(|e| format!("it stopped ({e})"))
    }

    fn next(&self, until: Instant) -> Result<Json> {
        self.messages.recv_timeout(until.saturating_duration_since(Instant::now())).map_err(|e| match e {
            RecvTimeoutError::Timeout => "no answer in time".into(),
            RecvTimeoutError::Disconnected => "it stopped without an answer".into(),
        })
    }
}

fn read_message(from: &mut impl BufRead) -> Option<Json> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        if from.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok()?;
            }
        } else if line.trim().is_empty() && length > 0 {
            break;
        }
    }
    let mut body = vec![0; length];
    from.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

// ------------------------------------------------------------------- LSP

fn uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/").replace(' ', "%20");
    if path.starts_with('/') { format!("file://{path}") } else { format!("file:///{path}") }
}

/// What Kiln says it can do (its src/lsp/lsp.cpp), the parts servers look at.
/// It does not ask for diagnostics (textDocument/diagnostic): a server must send them.
fn capabilities() -> Json {
    json!({
        "general": { "positionEncodings": ["utf-32", "utf-16"] },
        "window": { "workDoneProgress": true, "showMessage": {} },
        "workspace": { "workspaceFolders": true, "configuration": true, "symbol": {}, "applyEdit": true,
            "workspaceEdit": { "documentChanges": true }, "executeCommand": {} },
        "textDocument": {
            "synchronization": { "didSave": true, "willSave": false },
            "completion": { "completionItem": { "snippetSupport": true, "documentationFormat": ["markdown", "plaintext"] }, "contextSupport": true },
            "hover": { "contentFormat": ["markdown", "plaintext"] },
            "definition": { "linkSupport": true },
            "references": {}, "rename": { "prepareSupport": true }, "formatting": {}, "rangeFormatting": {}, "signatureHelp": {},
            "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
            "codeAction": { "codeActionLiteralSupport": { "codeActionKind": { "valueSet": ["", "quickfix", "refactor", "source"] } } },
            "publishDiagnostics": { "relatedInformation": false },
        },
    })
}

/// The answer to a server's request, as Kiln gives it. (null: nothing to say)
fn reply(request: &Json, settings: &Json) -> Json {
    if request["method"] != "workspace/configuration" {
        return Json::Null;
    }
    let items = request["params"]["items"].as_array().cloned().unwrap_or_default();
    let of = |item: &Json| {
        let section = item["section"].as_str().unwrap_or_default();
        section.split('.').filter(|key| !key.is_empty()).try_fold(settings, |v, key| v.get(key)).cloned().unwrap_or_else(|| json!({}))
    };
    items.iter().map(of).collect()
}

const FEATURES: [(&str, &str); 7] = [
    ("completionProvider", "completion"),
    ("hoverProvider", "hover"),
    ("definitionProvider", "definition"),
    ("renameProvider", "rename"),
    ("documentFormattingProvider", "formatting"),
    ("documentSymbolProvider", "symbols"),
    ("codeActionProvider", "code actions"),
];

fn ask_server(tool: &Json, command: &str, root: &Path, open: Option<&Open>, checker: bool) -> Result<String> {
    let start = Instant::now();
    let project = root.join("project");
    let opened = open.and_then(|o| o.file.parent()).unwrap_or(&project);
    // Kiln runs a server from the project, a checker from a folder of its own.
    let mut running = Running::start(command, root, if checker { &project } else { opened }, true)?;
    let mut wire = Wire::new(running.child.stdin.take().ok_or("no stdin")?, running.child.stdout.take().ok_or("no stdout")?);
    let done = talk(&mut wire, tool, opened, open, start);
    if done.is_ok() {
        // Politely, for those that started others.
        let _ = wire.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }));
        let until = Instant::now() + Duration::from_secs(5);
        while wire.next(until).is_ok_and(|m| m["id"] != 2 || !m["method"].is_null()) {}
        let _ = wire.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
        thread::sleep(Duration::from_millis(300));
    }
    let errors = running.stop();
    done.map_err(|e| format!("{e}\n{errors}"))
}

fn talk(wire: &mut Wire, tool: &Json, folder: &Path, open: Option<&Open>, start: Instant) -> Result<String> {
    wire.send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "processId": std::process::id(), "clientInfo": { "name": "Kiln" }, "rootUri": uri(folder), "rootPath": folder,
        "workspaceFolders": [{ "uri": uri(folder), "name": "project" }], "capabilities": capabilities(),
    }}))?;
    let mut answer = wait_for(wire, tool, start + TIMEOUT, |m| m["id"] == 1 && m["method"].is_null())?;
    let took = start.elapsed().as_secs_f64();
    if let Some(e) = answer["error"]["message"].as_str() {
        return Err(e.into());
    }
    let result = answer["result"].take();
    let can = result["capabilities"].as_object().ok_or("its answer has no capabilities")?;
    let has: Vec<&str> =
        FEATURES.iter().filter(|(key, _)| can.get(*key).is_some_and(|v| !v.is_null() && *v != false)).map(|(_, name)| *name).collect();
    let mut said = format!("answered in {took:.1} s ({})", if has.is_empty() { "diagnostics only".into() } else { has.join(", ") });
    wire.send(&json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))?;
    if let Some(open) = open {
        let text = fs::read_to_string(&open.file).map_err(at(&open.file))?;
        let uri = uri(&open.file);
        wire.send(&json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
            "textDocument": { "uri": uri, "languageId": open.language, "version": 1, "text": text } } }))?;
        // The last ones it sends: the first may come before it has read the project.
        let mut found = None;
        let until = Instant::now() + DIAGNOSTICS;
        // (Its URI may be written another way: "C%3A" for "C:".)
        let name = uri.rsplit('/').next().unwrap_or_default();
        let ours = |m: &Json| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"].as_str().is_some_and(|u| u.ends_with(name));
        while let Ok(m) = wait_for(wire, tool, until, ours) {
            found = m["params"]["diagnostics"].as_array().cloned();
        }
        match found {
            None => said += &format!("; {}: it sent no diagnostics", open.language),
            Some(all) => {
                said += &format!("; {}: {} diagnostics", open.language, all.len());
                for d in all.iter().take(8) {
                    said += &format!("\n    line {}: {}", d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1, d["message"].as_str().unwrap_or_default());
                }
            }
        }
    }
    Ok(said)
}

/// The next message that is `wanted`, the server's own requests answered.
fn wait_for(wire: &mut Wire, tool: &Json, until: Instant, wanted: impl Fn(&Json) -> bool) -> Result<Json> {
    loop {
        let message = wire.next(until)?;
        if wanted(&message) {
            return Ok(message);
        }
        if message["method"].is_string() && !message["id"].is_null() {
            wire.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": reply(&message, &tool["settings"]) }))?;
        }
    }
}

// ------------------------------------------------------------------- DAP

fn ask_debugger(tool: &Json, command: &str, root: &Path) -> Result<String> {
    let start = Instant::now();
    let until = start + TIMEOUT;
    // A port nobody listens on, for the adapters that want one.
    let port = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map_err(|e| e.to_string())?.port();
    let over_tcp = command.contains("{port}");
    let mut running = Running::start(&command.replace("{port}", &port.to_string()), root, &root.join("project"), !over_tcp)?;
    let hello = |wire: &mut Wire| -> Result<Json> {
        wire.send(&json!({ "seq": 1, "type": "request", "command": "initialize", "arguments": {
            "clientID": "kiln", "clientName": "Kiln", "adapterID": tool["types"][0], "pathFormat": "path",
            "linesStartAt1": true, "columnsStartAt1": true, "supportsRunInTerminalRequest": true,
        }}))?;
        loop {
            let message = wire.next(until)?;
            if message["type"] == "response" && message["command"] == "initialize" {
                return Ok(message);
            }
        }
    };
    let answer = if over_tcp {
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => break stream.try_clone().map_err(|e| e.to_string()).and_then(|from| hello(&mut Wire::new(stream, from))),
                Err(_) if Instant::now() < until && running.child.try_wait().is_ok_and(|ended| ended.is_none()) => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => break Err(format!("nothing on its port: {e}")),
            }
        }
    } else {
        hello(&mut Wire::new(running.child.stdin.take().ok_or("no stdin")?, running.child.stdout.take().ok_or("no stdout")?))
    };
    let took = start.elapsed().as_secs_f64();
    let errors = running.stop();
    let answer = answer.map_err(|e| format!("{e}\n{errors}"))?;
    if answer["success"] != true {
        return Err(format!("it refused: {}", answer["message"]));
    }
    Ok(format!("answered in {took:.1} s over {}", if over_tcp { "TCP" } else { "stdin and stdout" }))
}
