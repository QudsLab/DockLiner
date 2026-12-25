//! The Docker CLI, with short caches and errors a person can act on.
use crate::{jobs::{self, Done}, logs, util::*};
use serde_json::{json, Value as J};
use std::{collections::HashMap, path::{Path, PathBuf}, process::Command, sync::Mutex, time::Instant};

static CACHE: Mutex<Option<HashMap<String, (Instant, J)>>> = Mutex::new(None);
fn cached(key: &str, seconds: f64) -> Option<J> { CACHE.lock().unwrap().as_ref()?.get(key).filter(|e| e.0.elapsed().as_secs_f64() < seconds).map(|e| e.1.clone()) }
fn keep(key: &str, v: J) -> J { CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(key.into(), (Instant::now(), v.clone())); v }
pub fn clear() { if let Some(m) = CACHE.lock().unwrap().as_mut() { m.retain(|k, _| k == "exe" || k == "version"); } }

pub fn which(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    std::env::split_paths(&std::env::var_os("PATH")?).flat_map(|d| exts.iter().map(move |e| d.join(format!("{name}{e}")))).find(|p| p.is_file())
}
pub fn exe() -> Option<String> {
    if let Some(v) = cached("exe", 60.0) { return v.as_str().map(Into::into); }
    let set = crate::config::get("DOCKER_EXECUTABLE");
    let mut found = (!set.is_empty() && Path::new(&set).exists()).then_some(set).or_else(|| which("docker").map(show));
    if found.is_none() && cfg!(windows) {
        let p = std::env::var("ProgramFiles").unwrap_or(r"C:\Program Files".into());
        found = [r"Docker\Docker\resources\bin\docker.exe", r"Docker\Docker\resources\docker.exe"].iter().map(|x| Path::new(&p).join(x)).find(|x| x.exists()).map(show);
    }
    keep("exe", json!(found));
    found
}
pub fn installed() -> bool { exe().is_some() }

pub fn diagnose(err: &str) -> String {
    let l = err.to_lowercase();
    let win = cfg!(windows);
    if win && (l.contains("cannot find the file specified") || l.contains("npipe") || l.contains("named pipe")) { return "Docker Desktop is not running or the Windows named pipe is not available. Start Docker Desktop and make sure it is set to Linux containers.".into(); }
    if l.contains("dockerdesktoplinuxengine") { return "Docker Desktop is using the wrong engine context. Switch to Linux containers or set DOCKER_HOST to the default pipe.".into(); }
    if l.contains("permission denied") && l.contains("docker") && l.contains("sock") { return if win { "Permission denied accessing Docker. Run the terminal as Administrator." } else { "Permission denied accessing Docker. Add your user to the `docker` group or use sudo." }.into(); }
    if l.contains("is the docker daemon running") { return "Docker daemon is not reachable. Start Docker and try again.".into(); }
    if err.trim().is_empty() { "Docker command failed.".into() } else { err.trim().into() }
}

pub fn cmd(args: &[&str]) -> Vec<String> { std::iter::once(exe().unwrap_or("docker".into())).chain(args.iter().map(|a| a.to_string())).collect() }
/// Run docker. Only a stop by the user comes as an error; everything else is in the result.
pub fn try_run(args: &[&str], cwd: Option<&Path>, timeout: f64) -> Res<Done> {
    if !installed() {
        let m = "Docker is not installed. Install Docker Desktop (Windows/Mac) or docker-ce (Linux) and restart DockLiner.";
        return Ok(Done::failed(m));
    }
    let mut d = match jobs::run(&cmd(args), cwd, timeout) { Ok(d) => d, Err(e) if e.is_stop() => return Err(e), Err(e) => Done::failed(e.text()) };
    if !d.ok() {
        d.err = diagnose(&d.err);
        logs::system("docker", "error", &format!("docker {}: rc={}", cut(&args.join(" "), 300), d.rc), &cut(&d.err, 4000), None);
    }
    Ok(d)
}
pub fn run(args: &[&str], cwd: Option<&Path>, timeout: f64) -> Done { try_run(args, cwd, timeout).unwrap_or_else(|_| Done::failed("Stopped")) }
/// Exit code and what to show.
pub fn act(args: &[&str], timeout: f64) -> (i32, String) { let d = run(args, None, timeout); clear(); (d.rc, if d.ok() { d.out } else { d.all() }) }

pub fn running() -> bool {
    if let Some(v) = cached("running", 5.0) { return v == true; }
    let d = run(&["info", "--format", "{{.ServerVersion}}"], None, 8.0);
    keep("running", json!(d.ok())) == true
}
pub fn version() -> String {
    if let Some(v) = cached("version", 600.0) { return v.as_str().unwrap_or("").into(); }
    let d = run(&["version", "--format", "{{.Client.Version}}"], None, 8.0);
    if !d.ok() { return "unknown".into(); }
    keep("version", json!(d.out.trim())).as_str().unwrap_or("").into()
}
fn list(key: &str, args: &[&str], seconds: f64) -> Vec<J> {
    if let Some(v) = cached(key, seconds) { return v.as_array().cloned().unwrap_or_default(); }
    let d = run(args, None, 60.0);
    if key != "stats" { keep("running", json!(d.ok())); }
    if !d.ok() { return vec![]; }
    let rows: Vec<J> = d.out.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    keep(key, J::Array(rows.clone()));
    rows
}
pub fn containers() -> Vec<J> { list("ps", &["ps", "-a", "--format", "{{json .}}"], 2.0) }
pub fn images() -> Vec<J> { list("images", &["images", "--format", "{{json .}}"], 2.0) }
pub fn networks() -> Vec<J> { list("networks", &["network", "ls", "--format", "{{json .}}"], 2.0) }
pub fn volumes() -> Vec<J> { list("volumes", &["volume", "ls", "--format", "{{json .}}"], 2.0) }
pub fn stats() -> Vec<J> { list("stats", &["stats", "--no-stream", "--format", "{{json .}}"], 3.0) }
pub fn info() -> J { if let Some(v) = cached("info", 5.0) { return v; } let d = run(&["info", "--format", "{{json .}}"], None, 15.0); serde_json::from_str(d.out.trim()).ok().filter(|_| d.ok()).map(|v| keep("info", v)).unwrap_or(json!({})) }
pub fn inspect(ids: &[&str]) -> Vec<J> {
    if ids.is_empty() { return vec![]; }
    let d = run(&[&["inspect"], ids].concat(), None, 30.0);
    serde_json::from_str(&d.out).unwrap_or_default()
}
pub fn ports(cid: &str) -> Vec<J> {
    let mut out = vec![];
    for c in inspect(&[cid]) { if let Some(m) = c["NetworkSettings"]["Ports"].as_object() { for (k, v) in m {
        match v.as_array().filter(|a| !a.is_empty()) {
            Some(a) => out.extend(a.iter().map(|b| json!({"container_port": k, "host_ip": b.s("HostIp"), "host_port": b.s("HostPort")}))),
            None => out.push(json!({"container_port": k, "host_ip": "", "host_port": ""})),
        }
    } } }
    out
}
pub fn logs_of(cid: &str, tail: i64) -> String {
    let d = run(&["logs", "--tail", &tail.to_string(), cid], None, 30.0);
    if d.ok() { d.all() } else { format!("Docker error: {}", d.err) }
}
pub fn compose_args<'a>(file: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut v = vec!["compose"];
    if !file.trim().is_empty() { v.extend(["-f", file.trim()]); }
    v.extend(rest);
    v
}
pub fn compose_logs(path: &Path, file: &str, tail: i64) -> String {
    let d = run(&compose_args(file, &["logs", "--tail", &tail.to_string()]), Some(path), 60.0);
    if d.ok() { d.all() } else { format!("Docker error: {}", d.err) }
}

pub fn daemon(start: bool) -> (i32, String) {
    let word = if start { "start" } else { "stop" };
    let r = if cfg!(windows) {
        let app = Path::new(&std::env::var("ProgramFiles").unwrap_or(r"C:\Program Files".into())).join(r"Docker\Docker\Docker Desktop.exe");
        let desk = run(&["desktop", word], None, 60.0);
        if desk.ok() { (0, format!("Docker Desktop {word} command sent.")) }
        else if start && app.exists() && Command::new(&app).spawn().is_ok() {
            let up = (0..15).any(|_| { sleep(2.0); clear(); running() });
            if up { (0, "Docker Desktop started".into()) } else { (1, "Docker Desktop start timed out. Check the system tray.".into()) }
        } else { (1, format!("Could not {word} Docker Desktop. Use its icon in the system tray.")) }
    } else {
        let mut c: Vec<String> = ["systemctl", word, "docker"].map(String::from).to_vec();
        #[cfg(unix)] if unsafe { libc::geteuid() } != 0 { c.insert(0, "sudo".into()); c.insert(1, "-n".into()); }
        if !start { c.push("docker.socket".into()); }
        jobs::run(&c, None, 60.0).map(|d| (d.rc, d.all())).unwrap_or_else(|e| (1, e.text()))
    };
    clear();
    logs::system("daemon", if r.0 == 0 { "info" } else { "error" }, &format!("{word} Docker: rc={}", r.0), &r.1, None);
    r
}
