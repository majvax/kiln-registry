//! Keeps the registry: see README.md. Run from the repository's root.
mod install;
mod probe;

use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::{fs, process};

type Result<T> = std::result::Result<T, String>;

const MASON: &str = "https://github.com/mason-org/mason-registry/releases/latest/download/registry.json.zip";
/// The sources Kiln's installer handles (plugin/mason in Kiln).
const SOURCES: [&str; 7] = ["github", "generic", "openvsx", "npm", "pypi", "cargo", "golang"];
/// Plugins that come with Kiln and start their tools themselves: a package may
/// need them. With the commands they run, for `try`.
const BUILT_IN: [(&str, &[&str]); 1] = [("kiln.grammar", &["harper-ls --stdio", "ltex-ls-plus"])];
/// The language ids Kiln gives files: src/editor/languages.cpp, the first id of
/// each syntax in plugin/languages/syntaxes, and those of its typst and
/// markdown plugins. A tool for another language would never run.
const LANGUAGES: &str = "bat bibtex c cmake cpp csharp css csv dart diff dockerfile elixir glsl go go.mod graphql haskell hlsl html \
    ignore ini java javascript javascriptreact json kotlin latex less log lua makefile markdown nim nix objective-c objective-cpp \
    ocaml odin perl php plaintext powershell proto python r ruby rust scala scss shellscript swift terraform toml tsv typescript \
    typescriptreact typst xml yaml zig";
const MAX_PLUGIN: u64 = 64 << 20; // unpacked, in all

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args.as_slice() {
        ["add", names @ ..] if !names.is_empty() => add(names),
        ["sync"] => sync(),
        ["pack", dir, out] => pack(Path::new(dir), Path::new(out)),
        ["try", rest @ ..] => try_packages(rest),
        ["check"] => load().map(|r| {
            r.notes.iter().for_each(|note| println!("{note}"));
            println!("{} packages, {} plugins: ok", r.packages.len(), r.plugins.len());
        }),
        ["build"] => build(),
        _ => Err("usage: cargo registry add <package>... | sync | try [--open <language>=<file>] [<package>...] | pack <signed plugin folder> <file.kiln> | check | build".into()),
    };
    if let Err(e) = done {
        eprintln!("{e}");
        process::exit(1);
    }
}

fn at<E: std::fmt::Display>(path: &Path) -> impl Fn(E) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

// ------------------------------------------------------------------- Mason

fn mason() -> Result<BTreeMap<String, Map<String, Json>>> {
    let out = process::Command::new("curl").args(["-fsSL", "--max-time", "60", MASON]).output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("Mason's registry: {}", String::from_utf8_lossy(&out.stderr)));
    }
    let mut zip = zip::ZipArchive::new(Cursor::new(out.stdout)).map_err(|e| e.to_string())?;
    let file = zip.by_name("registry.json").map_err(|e| e.to_string())?;
    let all: Vec<Map<String, Json>> = serde_json::from_reader(file).map_err(|e| e.to_string())?;
    Ok(all.into_iter().filter_map(|p| Some((p.get("name")?.as_str()?.to_owned(), p))).collect())
}

fn write_package(path: &Path, package: &Map<String, Json>) -> Result<()> {
    fs::write(path, serde_yaml_ng::to_string(package).map_err(|e| e.to_string())?).map_err(at(path))
}

fn add(names: &[&str]) -> Result<()> {
    let mason = mason()?;
    for name in names {
        let package = mason.get(*name).ok_or_else(|| format!("Mason has no package {name}"))?;
        let dir = Path::new("packages").join(name);
        let path = dir.join("package.yaml");
        if path.exists() {
            return Err(format!("{} exists already", path.display()));
        }
        fs::create_dir_all(&dir).map_err(at(&dir))?;
        write_package(&path, package)?;
        println!("{name}: now give it a kiln section (README.md)");
    }
    Ok(())
}

/// Mason's part of every package, as it is now; the kiln section is kept.
fn sync() -> Result<()> {
    let mason = mason()?;
    for dir in folders("packages")? {
        let path = dir.join("package.yaml");
        let old = read_package(&path)?;
        let name = file_name(&dir);
        let Some(new) = mason.get(&name) else {
            eprintln!("{name}: no longer in Mason's registry, left as it is");
            continue;
        };
        // The kiln section comes last, and stays as it was written.
        let text = fs::read_to_string(&path).map_err(at(&path))?;
        let kiln = text.find("\nkiln:").map_or("", |start| &text[start + 1..]);
        let masons = old.iter().filter(|(key, _)| *key != "kiln");
        if !masons.eq(new.iter()) {
            write_package(&path, new)?;
            fs::write(&path, fs::read_to_string(&path).map_err(at(&path))? + kiln).map_err(at(&path))?;
            println!("{name}: {} -> {}", source_id(&old), source_id(new));
            if old["kiln"].get("source").is_some() {
                println!("{name}: has a source of its own (kiln.source): is it still needed?");
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------- try

/// Installs each package (all of them without a name), says hello to its
/// server, and deletes it. In target/: /tmp is often in memory.
fn try_packages(mut names: &[&str]) -> Result<()> {
    let mut open = None;
    if let ["--open", what, rest @ ..] = names {
        let (language, file) = what.split_once('=').ok_or("--open <language>=<file>")?;
        open = Some(probe::Open { language: language.into(), file: fs::canonicalize(file).map_err(at(Path::new(file)))? });
        names = rest;
    }
    let mut packages = Vec::new();
    for dir in folders("packages")? {
        packages.push(as_published(read_package(&dir.join("package.yaml"))?));
    }
    let name_of = |p: &Map<String, Json>| p.get("name").and_then(Json::as_str).unwrap_or_default().to_owned();
    if let Some(unknown) = names.iter().find(|n| !packages.iter().any(|p| name_of(p) == **n)) {
        return Err(format!("no package {unknown} in packages/"));
    }
    packages.retain(|p| names.is_empty() || names.contains(&name_of(p).as_str()));
    let root = std::env::current_dir().map_err(|e| e.to_string())?.join("target/try").join(process::id().to_string());
    let caches = root.join("caches");
    let mut failed = Vec::new();
    for package in &packages {
        let name = name_of(package);
        match probe::try_package(package, &root.join(&name), &caches, open.as_ref()) {
            Ok(probe::Outcome::Answered(how)) => println!("ok       {name}: {how}"),
            Ok(probe::Outcome::Skipped(why)) => println!("skipped  {name}: {why}"),
            Err(e) => {
                println!("FAILED   {name}: {e}");
                failed.push(name);
            }
        }
    }
    probe::remove(&root)?;
    if failed.is_empty() { Ok(()) } else { Err(format!("{} of {} failed: {}", failed.len(), packages.len(), failed.join(", "))) }
}

// ------------------------------------------------------------------- reading

struct Registry {
    packages: Vec<Map<String, Json>>,
    plugins: Vec<Json>,
    files: Vec<(PathBuf, String)>, // each .kiln, and its name in dist/
    notes: Vec<String>,            // worth knowing, not wrong
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn folders(dir: &str) -> Result<Vec<PathBuf>> {
    let dir = Path::new(dir);
    let mut all = Vec::new();
    for entry in fs::read_dir(dir).map_err(at(dir))? {
        let path = entry.map_err(at(dir))?.path();
        if path.is_dir() {
            all.push(path);
        }
    }
    all.sort();
    Ok(all)
}

fn read_package(path: &Path) -> Result<Map<String, Json>> {
    serde_yaml_ng::from_str(&fs::read_to_string(path).map_err(at(path))?).map_err(at(path))
}

/// The package as Kiln gets it: its kiln section may have a source to use
/// instead of Mason's.
fn as_published(mut package: Map<String, Json>) -> Map<String, Json> {
    if let Some(source) = package.get_mut("kiln").and_then(Json::as_object_mut).and_then(|kiln| kiln.shift_remove("source")) {
        package.insert("source".into(), source);
    }
    package
}

fn source_id(p: &Map<String, Json>) -> &str {
    p.get("source").and_then(|s| s.get("id")).and_then(Json::as_str).unwrap_or("")
}

/// Everything, checked: all that is wrong at once.
fn load() -> Result<Registry> {
    let mut r = Registry { packages: Vec::new(), plugins: Vec::new(), files: Vec::new(), notes: Vec::new() };
    let mut problems = Vec::new();
    let keys = public_keys()?;
    let mut ids = BTreeSet::new();
    let mut plugin = |path: &Path, r: &mut Registry| -> Result<Json> {
        let info = read_plugin(path, &keys).map_err(at(path))?;
        let id = info["id"].as_str().unwrap_or_default().to_owned();
        if !ids.insert(id.clone()) {
            return Err(format!("{}: another plugin is {id} too", path.display()));
        }
        r.files.push((path.to_owned(), info["file"].as_str().unwrap_or_default().to_owned()));
        Ok(info)
    };
    for dir in folders("plugins")? {
        match plugin(&dir.join("plugin.kiln"), &mut r) {
            Ok(info) => r.plugins.push(info),
            Err(e) => problems.push(e),
        }
    }
    let marketplace: BTreeSet<String> = r.plugins.iter().filter_map(|p| p["id"].as_str().map(str::to_owned)).collect();
    let mut ranks: BTreeMap<(String, u64), String> = BTreeMap::new();
    for dir in folders("packages")? {
        let path = dir.join("package.yaml");
        let mut package = match read_package(&path) {
            Ok(p) => as_published(p),
            Err(e) => {
                problems.push(e);
                continue;
            }
        };
        problems.extend(check_package(&package, &file_name(&dir), &marketplace).into_iter().map(|e| format!("{}: {e}", path.display())));
        // Kiln must be able to install it on one of its systems at least.
        let systems = [install::Machine::linux("/".into()), install::Machine::windows("/".into())];
        let cannot: Vec<String> =
            systems.iter().filter_map(|m| install::plan(&package, m, true).err().map(|e| format!("{}: {e}", m.name()))).collect();
        match cannot.as_slice() {
            [] => {}
            [one] => r.notes.push(format!("{}: {one}", file_name(&dir))),
            _ => problems.push(format!("{}: {}", path.display(), cannot.join("; "))),
        }
        // Two servers of the same rank for a language: which is its default?
        let server = &package.get("kiln").cloned().unwrap_or_default()["server"];
        for language in server["languages"].as_array().into_iter().flatten().filter_map(Json::as_str) {
            let rank = server["rank"].as_u64().unwrap_or(1);
            if let Some(other) = ranks.insert((language.to_owned(), rank), file_name(&dir)) {
                problems.push(format!("{}: {other} has rank {rank} for {language} too", path.display()));
            }
        }
        let own = dir.join("plugin.kiln");
        if own.exists() {
            match plugin(&own, &mut r) {
                Ok(info) => {
                    if let Some(kiln) = package.get_mut("kiln").and_then(Json::as_object_mut) {
                        kiln.insert("plugin".into(), info);
                    }
                }
                Err(e) => problems.push(e),
            }
        }
        r.packages.push(package);
    }
    if problems.is_empty() { Ok(r) } else { Err(problems.join("\n")) }
}

fn check_package(p: &Map<String, Json>, folder: &str, marketplace: &BTreeSet<String>) -> Vec<String> {
    let mut bad = Vec::new();
    if p.get("name").and_then(Json::as_str) != Some(folder) {
        bad.push("its name is not its folder's".into());
    }
    let kind = source_id(p).strip_prefix("pkg:").and_then(|s| s.split('/').next()).unwrap_or("");
    if !SOURCES.contains(&kind) || p["source"].get("build").is_some() {
        bad.push(format!("Kiln cannot install it (source \"{}\")", source_id(p)));
    }
    let Some(kiln) = p.get("kiln").and_then(Json::as_object) else {
        bad.push("no kiln section: how does Kiln use it?".into());
        return bad;
    };
    for (key, value) in kiln {
        match key.as_str() {
            "server" | "checker" | "debugger" => check_tool(key, value, p, &mut bad),
            "needs" => match value.as_str() {
                Some(id) if BUILT_IN.iter().any(|(built_in, _)| *built_in == id) || marketplace.contains(id) => {}
                _ => bad.push(format!("needs: no plugin {value} in plugins/, nor in Kiln")),
            },
            _ => bad.push(format!("kiln.{key}: not a key (server, checker, debugger, needs)")),
        }
    }
    if !["server", "checker", "debugger", "needs"].iter().any(|key| kiln.contains_key(*key)) {
        bad.push("kiln: neither a server, nor a checker, nor a debugger, nor a plugin that uses it".into());
    }
    bad
}

fn check_tool(kind: &str, tool: &Json, p: &Map<String, Json>, bad: &mut Vec<String>) {
    let Some(tool) = tool.as_object() else {
        bad.push(format!("kiln.{kind} is not a table"));
        return;
    };
    let list = |v: &Json| v.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|s| s.as_str().is_some_and(|s| !s.is_empty() && !s.contains([',', '|']))));
    let program = tool.get("command").and_then(Json::as_str).and_then(|c| c.split_whitespace().next()).unwrap_or("");
    if p.get("bin").and_then(|b| b.get(program)).is_none() {
        bad.push(format!("kiln.{kind}.command: the package has no program \"{program}\""));
    }
    if !tool.get("languages").is_some_and(list) {
        bad.push(format!("kiln.{kind}.languages: a list of language ids"));
    }
    for language in tool.get("languages").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str) {
        if !LANGUAGES.split_whitespace().any(|known| known == language) {
            bad.push(format!("kiln.{kind}.languages: Kiln gives no file the language \"{language}\" (LANGUAGES, in tool/src/main.rs)"));
        }
    }
    for (key, value) in tool {
        let ok = match (kind, key.as_str()) {
            (_, "command" | "languages") => true, // above
            ("server", "project") => list(value),
            ("server", "rank") => value.as_u64().is_some_and(|n| n > 0),
            ("checker", "title") => value.is_string(),
            ("debugger", "types") => list(value),
            ("checker", "settings") => value.is_object(),
            _ => false,
        };
        if !ok {
            bad.push(format!("kiln.{kind}.{key}: not a key of a {kind}, or not its type"));
        }
    }
    for (of, key) in [("checker", "title"), ("debugger", "types")] {
        if kind == of && !tool.contains_key(key) {
            bad.push(format!("kiln.{kind}.{key} is missing"));
        }
    }
}

// ------------------------------------------------------------------- plugins

struct Key {
    id: String,
    publisher: String,
    key: VerifyingKey,
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (s.len() % 2 == 0 && s.is_ascii()).then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect())?
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// keys/*.pub: whose plugins are official.
fn public_keys() -> Result<Vec<Key>> {
    let mut keys = Vec::new();
    for entry in fs::read_dir("keys").map_err(at(Path::new("keys")))? {
        let path = entry.map_err(at(Path::new("keys")))?.path();
        if path.extension().is_some_and(|e| e == "pub") {
            let text = fs::read_to_string(&path).map_err(at(&path))?;
            let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')).unwrap_or("").trim().to_owned();
            let bytes: [u8; 32] = unhex(&field("key")).and_then(|b| b.try_into().ok()).ok_or_else(|| format!("{}: not a public key", path.display()))?;
            let id = hex(&Sha512::digest(bytes)[..8]);
            if !text.starts_with("forge-public-key 1") || id != field("id") {
                return Err(format!("{}: not a Forge public key", path.display()));
            }
            keys.push(Key { id, publisher: field("publisher"), key: VerifyingKey::from_bytes(&bytes).map_err(at(&path))? });
        }
    }
    Ok(keys)
}

/// The files of a .kiln, by path.
fn unzip(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut files = BTreeMap::new();
    let mut left = MAX_PLUGIN;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_owned();
        let plain = !name.contains(['\\', ':']) && name.split('/').all(|part| !matches!(part, "" | "." | ".."));
        if !plain || !entry.is_file() || entry.is_symlink() {
            return Err(format!("\"{name}\" does not belong in a plugin"));
        }
        let mut data = Vec::new();
        entry.take(left + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
        left = left.checked_sub(data.len() as u64).ok_or("too large")?;
        if files.insert(name.clone(), data).is_some() {
            return Err(format!("\"{name}\" is there twice"));
        }
    }
    Ok(files)
}

/// Verifies forge.sig as Forge does (its docs/signing.md); the signing key.
fn verify<'a>(files: &BTreeMap<String, Vec<u8>>, keys: &'a [Key]) -> Result<&'a Key> {
    let text = std::str::from_utf8(files.get("forge.sig").ok_or("not signed (no forge.sig)")?).map_err(|e| e.to_string())?;
    let start = text.rfind("\nsignature ").ok_or("forge.sig has no signature")? + 1;
    let (signed, last) = text.split_at(start);
    let id = signed.lines().find_map(|l| l.strip_prefix("key ")).unwrap_or("");
    let key = keys.iter().find(|k| k.id == id).ok_or_else(|| format!("signed by {id}, which is not in keys/"))?;
    let bytes: [u8; 64] = unhex(last["signature ".len()..].trim_end()).and_then(|b| b.try_into().ok()).ok_or("forge.sig: bad signature")?;
    key.key.verify_strict(signed.as_bytes(), &Signature::from_bytes(&bytes)).map_err(|_| "the signature does not match")?;
    let mut expected = format!("forge-signature 1\nkey {id}\n");
    for (name, data) in files.iter().filter(|(name, _)| *name != "forge.sig") {
        expected += &format!("file {} {} {name}\n", data.len(), hex(&Sha512::digest(data)));
    }
    if expected != signed { Err("its files are not those that were signed".into()) } else { Ok(key) }
}

/// A .kiln, verified: its entry in the index.
fn read_plugin(path: &Path, keys: &[Key]) -> Result<Json> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let files = unzip(&bytes)?;
    let key = verify(&files, keys)?;
    let manifest = files.get("forge.toml").ok_or("no forge.toml")?;
    let manifest: toml::Table = std::str::from_utf8(manifest).map_err(|e| e.to_string())?.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let plugin = manifest.get("plugin").and_then(toml::Value::as_table).ok_or("forge.toml has no [plugin]")?;
    let text = |name: &str| plugin.get(name).and_then(toml::Value::as_str).unwrap_or("");
    let (id, version) = (text("id"), text("version"));
    let simple = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c));
    if !simple(id) || !simple(version) {
        return Err("forge.toml: a bad id or version".into());
    }
    if text("publisher") != key.publisher {
        return Err(format!("published by \"{}\", signed by {}", text("publisher"), key.publisher));
    }
    Ok(json!({
        "id": id, "version": version, "name": text("name"), "description": text("description"), "publisher": key.publisher,
        "api": manifest.get("compatibility").and_then(|c| c.get("api")).and_then(toml::Value::as_str).unwrap_or("*"),
        "file": format!("{id}-{version}.kiln"), "size": bytes.len(), "sha256": hex(&Sha256::digest(&bytes)),
    }))
}

fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(at(dir))? {
        let entry = entry.map_err(at(dir))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(at(&path))?;
        if kind.is_dir() {
            collect(root, &path, files)?;
        } else if kind.is_file() {
            let name = path.strip_prefix(root).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
            files.insert(name, fs::read(&path).map_err(at(&path))?);
        } else {
            return Err(format!("{}: not a regular file", path.display()));
        }
    }
    Ok(())
}

/// A signed Forge package (Kiln's build/plugin/<id>) as one file, the same
/// bytes each time. Refused unless a key of keys/ signed it.
fn pack(dir: &Path, out: &Path) -> Result<()> {
    let mut files = BTreeMap::new();
    collect(dir, dir, &mut files)?;
    verify(&files, &public_keys()?).map_err(at(dir))?;
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).last_modified_time(zip::DateTime::default());
    for (name, data) in &files {
        zip.start_file(name.as_str(), options).map_err(|e| e.to_string())?;
        zip.write_all(data).map_err(|e| e.to_string())?;
    }
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(at(parent))?;
    }
    fs::write(out, zip.finish().map_err(|e| e.to_string())?.into_inner()).map_err(at(out))
}

// ------------------------------------------------------------------- dist

/// dist/: registry.json (the packages, a list as Mason's), plugins.json (the
/// marketplace) and every .kiln.
fn build() -> Result<()> {
    let r = load()?;
    let dist = Path::new("dist");
    if dist.exists() {
        fs::remove_dir_all(dist).map_err(at(dist))?;
    }
    fs::create_dir_all(dist).map_err(at(dist))?;
    let write = |name: &str, bytes: Vec<u8>| fs::write(dist.join(name), bytes).map_err(at(dist));
    write("registry.json", serde_json::to_vec(&r.packages).map_err(|e| e.to_string())?)?;
    write("plugins.json", serde_json::to_vec(&r.plugins).map_err(|e| e.to_string())?)?;
    for (from, name) in &r.files {
        fs::copy(from, dist.join(name)).map_err(at(from))?;
    }
    println!("dist/: {} packages, {} plugins", r.packages.len(), r.files.len());
    Ok(())
}
