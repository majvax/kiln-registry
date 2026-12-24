//! Installs a package as Kiln does (its plugin/mason decides the steps, its
//! packages library runs them), into any folder: for `cargo registry try`.
//! What Kiln cannot install is an error here too.
use crate::{Result, at};
use serde_json::{Map, Value as Json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

/// The system a package is installed on.
pub struct Machine {
    pub root: PathBuf,
    pub targets: &'static [&'static str], // Mason's names for it, the most precise first
    pub windows: bool,
}

pub const LINUX: &[&str] = &["linux_x64_gnu", "linux_x64", "linux", "unix"];
pub const WINDOWS: &[&str] = &["win_x64", "win"];

impl Machine {
    pub fn linux(root: PathBuf) -> Self {
        Self { root, targets: LINUX, windows: false }
    }
    pub fn windows(root: PathBuf) -> Self {
        Self { root, targets: WINDOWS, windows: true }
    }
    pub fn name(&self) -> &'static str {
        if self.windows { "Windows" } else { "Linux" }
    }
    fn python(&self) -> &'static str {
        if self.windows { "python" } else { "python3" }
    }
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Fetch { url: String, file: PathBuf },
    Extract { archive: PathBuf, folder: PathBuf }, // then deletes the archive
    Run { folder: PathBuf, argv: Vec<String> },
    Move { from: PathBuf, to: PathBuf },
    Link { program: String, target: PathBuf },
    Wrap { program: String, argv: Vec<String> }, // a script that runs it
}

pub struct Plan {
    pub steps: Vec<Step>,
    pub needs: Vec<String>, // programs that must be there: npm, go, java...
    pub env: Vec<(String, PathBuf)>,
}

// ------------------------------------------------------------------- purl

/// "pkg:kind/namespace/name@version?key=value#subpath"
struct Purl {
    kind: String,
    name: String, // with its namespace
    version: String,
    qualifiers: Vec<(String, String)>,
    subpath: String,
}

fn percent_decoded(s: &str) -> String {
    let mut parts = s.split('%');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        match part.get(..2).and_then(|digits| u8::from_str_radix(digits, 16).ok()) {
            Some(byte) => out = out + &char::from(byte).to_string() + &part[2..],
            None => out = out + "%" + part,
        }
    }
    out
}

impl Purl {
    fn parse(id: &str) -> Option<Self> {
        let rest = id.strip_prefix("pkg:")?;
        let (rest, subpath) = rest.split_once('#').unwrap_or((rest, ""));
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (kind, rest) = rest.split_once('/')?;
        let (name, version) = rest.rsplit_once('@')?;
        Some(Self {
            kind: kind.into(),
            name: percent_decoded(name),
            version: percent_decoded(version),
            qualifiers: query.split('&').filter_map(|q| q.split_once('=')).map(|(k, v)| (k.into(), percent_decoded(v))).collect(),
            subpath: subpath.into(),
        })
    }
    fn qualifier(&self, key: &str) -> Option<&str> {
        self.qualifiers.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

// ------------------------------------------------------------------- templates

/// `text` with its "{{ ... }}" replaced: version, a path in the source
/// ("source.asset.bin"), a string, then filters after "|".
fn render(text: &str, version: &str, source: &Json, targets: &[&str]) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("{{") {
        let (expression, after) = after.split_once("}}").ok_or_else(|| format!("{text}: no end to its template"))?;
        out += before;
        let mut value = String::new();
        for part in expression.split('|').map(str::trim).filter(|p| !p.is_empty()) {
            value = filter(part, value, version, source, targets).ok_or_else(|| format!("cannot evaluate {{{{{expression}}}}}"))?;
        }
        out += &value;
        rest = after;
    }
    Ok(out + rest)
}

fn quoted(s: &str) -> Option<&str> {
    let s = s.trim();
    ['"', '\''].iter().find_map(|q| s.strip_prefix(*q)?.strip_suffix(*q))
}

fn filter(part: &str, value: String, version: &str, source: &Json, targets: &[&str]) -> Option<String> {
    if let Some(text) = quoted(part) {
        return Some(text.into());
    }
    if part == "version" {
        return Some(version.into());
    }
    if let Some(prefix) = part.strip_prefix("strip_prefix") {
        return Some(value.strip_prefix(quoted(prefix)?).unwrap_or(&value).into());
    }
    if let Some(path) = part.strip_prefix("source.") {
        let found = path.split('.').try_fold(source, |v, key| v.get(key))?;
        return found.as_str().map(str::to_owned);
    }
    // take_if(is_platform("win"), "text"), take_if_not(...): the text, or the value.
    let (name, arguments) = part.strip_suffix(')')?.split_once('(')?;
    let (platform, other) = arguments.trim().strip_prefix("is_platform(")?.split_once(')')?;
    let here = targets.contains(&quoted(platform)?);
    let wanted = match name.trim() {
        "take_if" => here,
        "take_if_not" => !here,
        _ => return None,
    };
    let text = match other.trim().strip_prefix(',') {
        Some(text) => quoted(text)?.into(),
        None => value,
    };
    Some(if wanted { text } else { String::new() })
}

fn render_all(v: &Json, version: &str, source: &Json, targets: &[&str]) -> Result<Json> {
    Ok(match v {
        Json::String(s) => render(s, version, source, targets)?.into(),
        Json::Array(a) => a.iter().map(|x| render_all(x, version, source, targets)).collect::<Result<Vec<_>>>()?.into(),
        Json::Object(o) => {
            let all: Result<Map<_, _>> = o.iter().map(|(k, x)| Ok((k.clone(), render_all(x, version, source, targets)?))).collect();
            all?.into()
        }
        other => other.clone(),
    })
}

// ------------------------------------------------------------------- the plan

fn strings(v: Option<&Json>) -> Vec<String> {
    match v {
        Some(Json::String(s)) => vec![s.clone()],
        Some(Json::Array(a)) => a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

/// The first of `list` (or `list` itself) made for this system.
fn pick<'a>(list: Option<&'a Json>, targets: &[&str]) -> Result<&'a Json> {
    let made_for = |v: &Json| v.get("target").is_none_or(|t| strings(Some(t)).iter().any(|t| targets.contains(&t.as_str())));
    match list {
        Some(Json::Array(all)) => all.iter().find(|v| made_for(v)),
        Some(one) if made_for(one) => Some(one),
        _ => None,
    }
    .ok_or_else(|| "nothing prebuilt for this system".into())
}

const ARCHIVES: [&str; 14] =
    [".zip", ".vsix", ".nupkg", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tbz", ".tar.zst", ".tzst", ".gz"];

/// `spec`: "file", "file:folder/" (in that folder), or "file:name" (renamed).
fn download(steps: &mut Vec<Step>, url: String, spec: &str, to: &Path) {
    let (file, place) = spec.split_once(':').unwrap_or((spec, ""));
    let path = match place {
        "" => to.join(file),
        _ if place.ends_with('/') => to.join(place.trim_end_matches('/')).join(file),
        _ => to.join(place),
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    steps.push(Step::Fetch { url, file: path.clone() });
    if ARCHIVES.iter().any(|ext| name.ends_with(ext)) {
        steps.push(Step::Extract { folder: path.parent().unwrap_or(to).into(), archive: path });
    }
}

/// What installing `package` on `machine` takes.
pub fn plan(package: &Map<String, Json>, machine: &Machine, uv: bool) -> Result<Plan> {
    let name = package.get("name").and_then(Json::as_str).unwrap_or_default();
    let mut source = package.get("source").ok_or("no source")?.clone();
    let purl = source["id"].as_str().and_then(Purl::parse).ok_or("no source.id")?;
    let version = purl.version.as_str();
    let targets = machine.targets;
    let supported = strings(source.get("supported_platforms"));
    if !supported.is_empty() && !supported.iter().any(|t| targets.contains(&t.as_str())) {
        return Err("not for this system".into());
    }
    if source.get("build").is_some() {
        return Err("built by scripts: Kiln cannot".into());
    }
    let folder = machine.root.join(name);
    let staging = machine.root.join(".staging").join(name); // moved to its folder once complete
    let text = |p: &Path| p.to_string_lossy().into_owned();
    let mut plan = Plan { steps: Vec::new(), needs: Vec::new(), env: Vec::new() };
    let steps = &mut plan.steps;
    let run = |folder: &Path, argv: Vec<String>| Step::Run { folder: folder.into(), argv };
    let venv = folder.join(if machine.windows { "venv/Scripts" } else { "venv/bin" });
    let exe = |name: &str| if machine.windows { format!("{name}.exe") } else { name.to_owned() };
    let mut moved = true;
    match purl.kind.as_str() {
        "github" => {
            let asset = render_all(pick(source.get("asset"), targets)?, version, &source, targets)?;
            for spec in strings(asset.get("file")) {
                let file = spec.split(':').next().unwrap_or_default();
                download(steps, format!("https://github.com/{}/releases/download/{version}/{file}", purl.name), &spec, &staging);
            }
            source["asset"] = asset;
        }
        "generic" => {
            let download_ = render_all(pick(source.get("download"), targets)?, version, &source, targets)?;
            for (file, url) in download_["files"].as_object().ok_or("no file to download")? {
                download(steps, url.as_str().ok_or("a URL is not text")?.into(), file, &staging);
            }
            source["download"] = download_;
        }
        "openvsx" => {
            let download_ = render_all(pick(source.get("download"), targets)?, version, &source, targets)?;
            for file in strings(download_.get("file")) {
                download(steps, format!("https://open-vsx.org/api/{}/{version}/file/{file}", purl.name), &file, &staging);
            }
            source["download"] = download_;
        }
        "npm" => {
            plan.needs.push("npm".into());
            let to = text(&staging);
            let mut argv: Vec<String> =
                ["npm", "install", "--prefix", &to, "--no-save", "--no-audit", "--no-fund", "--loglevel=error"].map(str::to_owned).into();
            argv.push(format!("{}@{version}", purl.name));
            argv.extend(strings(source.get("extra_packages")));
            steps.push(run(&staging, argv));
        }
        "pypi" => {
            moved = false; // a virtual environment holds its own path: made where it stays
            let extra = purl.qualifier("extra").map(|e| format!("[{e}]")).unwrap_or_default();
            let mut wanted = vec![format!("{}{extra}=={version}", purl.name)];
            wanted.extend(strings(source.get("extra_packages")));
            let python = text(&venv.join(exe("python")));
            let to = text(&folder.join("venv"));
            let tool = if uv { "uv" } else { machine.python() };
            plan.needs.push(tool.into());
            let make: &[&str] = if uv { &["uv", "venv", "--quiet", &to] } else { &[tool, "-m", "venv", &to] };
            steps.push(run(&machine.root, make.iter().map(|s| (*s).to_owned()).collect()));
            for what in &wanted {
                let install: &[&str] = if uv {
                    &["uv", "pip", "install", "--quiet", "--python", &python, what]
                } else {
                    &[&python, "-m", "pip", "install", "--disable-pip-version-check", "-q", what]
                };
                steps.push(run(&folder, install.iter().map(|s| (*s).to_owned()).collect()));
            }
        }
        "cargo" => {
            plan.needs.push("cargo".into());
            let mut argv: Vec<String> = ["cargo", "install", "--root", &text(&staging)].map(str::to_owned).into();
            match purl.qualifier("repository_url") {
                Some(repository) => {
                    let by = if purl.qualifier("rev") == Some("true") { "--rev" } else { "--tag" };
                    argv.extend(["--git", repository, by, version].map(str::to_owned));
                }
                None => argv.extend(["--version", version].map(str::to_owned)),
            }
            if purl.qualifier("locked") != Some("false") {
                argv.push("--locked".into());
            }
            if let Some(features) = purl.qualifier("features") {
                argv.extend(["--features", features].map(str::to_owned));
            }
            argv.push(purl.name.clone());
            steps.push(run(&staging, argv));
        }
        "golang" => {
            plan.needs.push("go".into());
            plan.env.push(("GOBIN".into(), staging.clone()));
            let module = if purl.subpath.is_empty() { purl.name.clone() } else { format!("{}/{}", purl.name, purl.subpath) };
            steps.push(run(&staging, vec!["go".into(), "install".into(), format!("{module}@{version}")]));
        }
        other => return Err(format!("Kiln cannot install {other} packages")),
    }
    if moved {
        steps.push(Step::Move { from: staging, to: folder.clone() });
    }
    for (program, value) in package.get("bin").and_then(Json::as_object).into_iter().flatten() {
        let value = render(value.as_str().unwrap_or_default(), version, &source, targets)?;
        // "path", or "kind:path".
        let (kind, path) = match value.split_once(':') {
            Some((kind, path)) if kind.len() > 1 => (kind, path),
            _ => ("", value.as_str()),
        };
        let target = match kind {
            "" | "exec" => folder.join(path),
            "npm" => folder.join("node_modules/.bin").join(if machine.windows { format!("{path}.cmd") } else { path.into() }),
            "pypi" => venv.join(exe(path)),
            "cargo" => folder.join("bin").join(exe(path)),
            "golang" => folder.join(exe(path)),
            _ => {
                let file = text(&folder.join(path));
                let argv: Vec<String> = match kind {
                    "pyvenv" => vec![text(&venv.join(exe("python"))), "-m".into(), path.into()],
                    "java-jar" => vec!["java".into(), "-jar".into(), file],
                    "python" => vec![machine.python().into(), file],
                    "node" | "php" | "ruby" | "dotnet" => vec![kind.into(), file],
                    _ => return Err(format!("Kiln cannot run its {kind} programs")),
                };
                if kind != "pyvenv" && !plan.needs.contains(&argv[0]) {
                    plan.needs.push(argv[0].clone());
                }
                plan.steps.push(Step::Wrap { program: program.clone(), argv });
                continue;
            }
        };
        plan.steps.push(Step::Link { program: program.clone(), target });
    }
    Ok(plan)
}

// ------------------------------------------------------------------- running it

/// `program` in PATH: on Windows, npm is npm.cmd.
pub fn find_program(program: &str) -> Option<PathBuf> {
    let extensions: &[&str] = if cfg!(windows) { &["exe", "cmd", "bat"] } else { &[""] };
    env::split_paths(&env::var_os("PATH")?)
        .flat_map(|dir| extensions.iter().map(move |ext| dir.join(program).with_added_extension(ext)))
        .find(|path| path.is_file())
}

/// Runs `argv` to its end; its last words when it fails.
fn execute(argv: &[String], folder: &Path, env: &[(String, PathBuf)]) -> Result<()> {
    fs::create_dir_all(folder).map_err(at(folder))?;
    let program = if Path::new(&argv[0]).is_absolute() { Some(argv[0].clone().into()) } else { find_program(&argv[0]) };
    let program = program.ok_or_else(|| format!("{} is not installed", argv[0]))?;
    let out = Command::new(program)
        .args(&argv[1..])
        .current_dir(folder)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", argv[0]))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = said.trim_end().lines().collect();
    Err(format!("{} failed ({}): {}", argv[0], out.status, lines[lines.len().saturating_sub(6)..].join("\n")))
}

fn extract(archive: &Path, folder: &Path) -> Result<()> {
    let name = archive.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let zip = [".zip", ".vsix", ".nupkg"].iter().any(|ext| name.ends_with(ext));
    if name.ends_with(".gz") && !name.ends_with(".tar.gz") {
        // One file, not an archive.
        let mut from = flate2::read::MultiGzDecoder::new(fs::File::open(archive).map_err(at(archive))?);
        let to = folder.join(archive.file_stem().unwrap_or_default());
        std::io::copy(&mut from, &mut fs::File::create(&to).map_err(at(&to))?).map_err(at(archive))?;
        return Ok(());
    }
    let (a, f) = (archive.to_string_lossy(), folder.to_string_lossy());
    let argv: Vec<String> = if zip && !cfg!(windows) {
        ["unzip", "-q", "-o", &a, "-d", &f].map(str::to_owned).into()
    } else {
        // Windows' own tar reads .zip files too; another one in PATH may not.
        let system = env::var("SystemRoot").map(|root| format!("{root}\\System32\\tar.exe"));
        [system.as_deref().unwrap_or("tar"), "-xf", &a, "-C", &f].map(str::to_owned).into()
    };
    execute(&argv, folder, &[])
}

/// Runs the steps. On another system than this one (`only_files`), what is
/// downloaded is unpacked and its programs must be there: nothing is run.
pub fn run(plan: &Plan, machine: &Machine, env: &[(String, PathBuf)], only_files: bool) -> Result<()> {
    let bin = machine.root.join("bin");
    fs::create_dir_all(&bin).map_err(at(&bin))?;
    let env: Vec<(String, PathBuf)> = env.iter().chain(&plan.env).cloned().collect();
    for step in &plan.steps {
        match step {
            Step::Fetch { url, file } => {
                let parent = file.parent().unwrap_or(&bin);
                let to = file.to_string_lossy();
                let argv = ["curl", "-fsSL", "--retry", "2", "--connect-timeout", "30", "-o", &to, url].map(str::to_owned);
                execute(&argv, parent, &[]).map_err(|e| format!("{url}: {e}"))?;
            }
            Step::Extract { archive, folder } => {
                extract(archive, folder)?;
                fs::remove_file(archive).map_err(at(archive))?;
            }
            Step::Run { .. } if only_files => {}
            Step::Run { folder, argv } => execute(argv, folder, &env)?,
            Step::Move { from, to } => fs::rename(from, to).map_err(at(from))?,
            Step::Link { program, target } => {
                if !target.is_file() {
                    return Err(format!("{program}: {} was not installed", target.display()));
                }
                if !only_files {
                    link(target, &bin.join(program))?;
                }
            }
            Step::Wrap { program, argv } => {
                if !only_files {
                    wrap(argv, &bin.join(program))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link(target: &Path, program: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(target).map_err(at(target))?.permissions().mode();
    fs::set_permissions(target, fs::Permissions::from_mode(mode | 0o111)).map_err(at(target))?;
    std::os::unix::fs::symlink(target, program).map_err(at(program))
}

#[cfg(unix)]
fn wrap(argv: &[String], program: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let quoted: Vec<String> = argv.iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect();
    fs::write(program, format!("#!/bin/sh\nexec {} \"$@\"\n", quoted.join(" "))).map_err(at(program))?;
    fs::set_permissions(program, fs::Permissions::from_mode(0o755)).map_err(at(program))
}

#[cfg(windows)]
fn link(target: &Path, program: &Path) -> Result<()> {
    wrap(&[target.to_string_lossy().into_owned()], program)
}

#[cfg(windows)]
fn wrap(argv: &[String], program: &Path) -> Result<()> {
    let quoted: Vec<String> = argv.iter().map(|a| format!("\"{}\"", a.replace('%', "%%").replace('/', "\\"))).collect();
    let script = program.with_added_extension("cmd");
    fs::write(&script, format!("@{} %*\r\n", quoted.join(" "))).map_err(at(&script))
}
