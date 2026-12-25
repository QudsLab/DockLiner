//! .env, the users in it, and where things are. The file format is the one DockLiner always had.
use crate::util::*;
use serde_json::{json, Value as J};
use std::{collections::HashMap, fs, io::Write, net::{SocketAddr, TcpListener}, path::{Path, PathBuf}, sync::RwLock};

pub const PREFIX: &str = "DOCKLINER_";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PORTS: &str = "50021,50023,50033,50047,50051,50053,50069,50077,50087,50093,50101,50111,50119,50123";
/// The hash of the password in the README.
const PUBLISHED_KEY: &str = "1efd93e4a37a6f5ba1ee3a6b94ec89e4cd735093deb40f5ee2c03af344bcffa2";
pub const DEFAULT_HASH: &str = "9aa0a2b0f48247f8be3983b37fdbc13a4128da84d4a68ff6690d0202d8883c926f258640f9d8fad34f4b625043195da367307f04274618e734f7b5bf5641a663";

/// The port this server listens on.
pub static IN_USE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
static VALUES: RwLock<Option<HashMap<String, String>>> = RwLock::new(None);
static USERS: RwLock<Vec<J>> = RwLock::new(Vec::new());

/// The folder DockLiner runs in: .env, projects/, logs/ and app/ are here.
pub fn root() -> PathBuf { real(".") }

pub fn note(message: &str) {
    if let Ok(mut f) = fs::OpenOptions::new().append(true).create(true).open("why_stuck.log") {
        let _ = writeln!(f, "[{}] {message}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

/// A setting without its DOCKLINER_ prefix. .env wins over the environment.
pub fn get(name: &str) -> String {
    let key = format!("{PREFIX}{name}");
    if let Some(v) = VALUES.read().unwrap().as_ref().and_then(|m| m.get(&key).cloned()) { return v; }
    std::env::var(&key).unwrap_or_default()
}
pub fn or(name: &str, default: &str) -> String { let v = get(name); if v.is_empty() { default.into() } else { v } }
pub fn num(name: &str, default: i64) -> i64 { get(name).trim().parse().unwrap_or(default) }
pub fn flag(name: &str, default: bool) -> bool {
    match get(name).trim().to_lowercase().as_str() { "" => default, "1" | "true" | "yes" | "on" | "y" | "t" => true, _ => false }
}
pub fn projects_dir() -> PathBuf { or("PROJECTS_DIR", "./projects").into() }
pub fn downloads_dir() -> PathBuf { or("DOWNLOADS_DIR", "./downloads").into() }
pub fn logs_dir() -> PathBuf { or("LOGS_DIR", "./logs").into() }

pub fn read_file() {
    let mut m = HashMap::new();
    if let Ok(text) = fs::read_to_string(".env") {
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim();
            if line.starts_with('#') { continue; }
            if let Some((k, v)) = line.split_once('=') { if k.starts_with(PREFIX) { m.insert(k.to_string(), v.to_string()); } }
        }
    }
    *VALUES.write().unwrap() = Some(m);
}

pub fn load() -> Res<()> {
    if !Path::new(".env").exists() {
        write_private(Path::new(".env"), crate::env_file::refine("").as_bytes())?;
        note(".env was missing. Created default .env from template.");
    }
    read_file();
    // The last one was in the repository until 1.0.0, so anyone could sign a login cookie with it.
    let key = get("SECRET_KEY");
    if matches!(key.as_str(), "" | "change-me") || key == PUBLISHED_KEY {
        write(&[("SECRET_KEY", random_hex(32))])?;
        note("Generated new DOCKLINER_SECRET_KEY and wrote it to .env");
    }
    *USERS.write().unwrap() = read_users();
    for d in [projects_dir(), downloads_dir(), logs_dir()] { fs::create_dir_all(d)?; }
    Ok(())
}

fn read_users() -> Vec<J> {
    let default = vec![json!({"user": "root", "hash": DEFAULT_HASH})];
    let raw = get("USERS");
    if raw.trim().is_empty() { return default; }
    match serde_json::from_str::<J>(&raw) {
        Ok(J::Array(a)) => {
            let good: Vec<J> = a.into_iter().filter(|e| e.opt("user").is_some() && e.opt("hash").is_some()).collect();
            if good.is_empty() { note("DOCKLINER_USERS has no user with a hash; falling back to default root user"); default } else { good }
        }
        _ => { note("Could not parse DOCKLINER_USERS; falling back to default root user"); default }
    }
}
pub fn users() -> Vec<J> { USERS.read().unwrap().clone() }
pub fn set_users(users: Vec<J>) -> Res<()> {
    write(&[("USERS", J::Array(users.clone()).to_string())])?;
    *USERS.write().unwrap() = users;
    Ok(())
}

/// Set variables in .env in one step. Other lines stay as they are; one that is commented out is used again.
pub fn write(values: &[(&str, String)]) -> Res<()> {
    let text = fs::read_to_string(".env").unwrap_or_default();
    let mut left: Vec<(String, String)> = values.iter().map(|(k, v)| (format!("{PREFIX}{k}"), v.clone())).collect();
    if left.iter().any(|(_, v)| v.contains(['\n', '\r']) || v != v.trim()) { return bad("A value can't start or end with a space or hold a line break"); }
    let name = |l: &str| l.trim().split('=').next().unwrap_or("").trim().to_string();
    let names: Vec<String> = text.lines().map(name).collect();
    let mut out: Vec<String> = vec![];
    for (line, n) in text.lines().zip(&names) {
        let bare = n.trim_start_matches(['#', ' ']).to_string();
        let found = left.iter().position(|(k, _)| k == n || (n.starts_with('#') && line.contains('=') && *k == bare && !names.contains(&bare)));
        match found { Some(i) => { let (k, v) = left.remove(i); out.push(format!("{k}={v}")); } None => out.push(line.to_string()) }
    }
    out.extend(left.into_iter().map(|(k, v)| format!("{k}={v}")));
    write_private(Path::new(".env"), (out.join("\n") + "\n").as_bytes())?;
    read_file();
    Ok(())
}

pub fn port_free(host: &str, port: u16) -> bool {
    let addr = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    addr.parse::<SocketAddr>().map(|a| TcpListener::bind(a).is_ok()).unwrap_or(false)
}
pub fn allowed_ports() -> Vec<u16> { or("ALLOWED_PORTS", PORTS).split(',').filter_map(|p| p.trim().parse().ok()).collect() }
pub fn hosts() -> Vec<String> {
    let h: Vec<String> = or("HOST", "0.0.0.0").split(',').map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).collect();
    if h.is_empty() { vec!["0.0.0.0".into()] } else { h }
}
/// The port to listen on. With PORT_SELECTION=auto a free one of the allowed list is taken and saved.
pub fn port() -> Res<u16> {
    let (raw, hosts) = (get("PORT"), hosts());
    let free = |p: u16| hosts.iter().all(|h| port_free(h, p));
    let auto = or("PORT_SELECTION", "strict").trim().to_lowercase() == "auto";
    if !raw.is_empty() {
        let p: u16 = raw.trim().parse().map_err(|_| Fail::new(500, format!("DOCKLINER_PORT='{raw}' is not a valid port")))?;
        // The server before this one may need a moment to let go of the port.
        for _ in 0..40 { if free(p) { return Ok(p); } if auto { break; } sleep(0.25); }
        note(&format!("DOCKLINER_PORT={p} is in use on at least one host among {hosts:?}"));
        if !auto { return Err(Fail::new(500, format!("DOCKLINER_PORT={p} is already in use on one of {}. Set DOCKLINER_PORT to a free port or set DOCKLINER_PORT_SELECTION=auto.", hosts.join(",")))); }
    } else if !auto {
        return Err(Fail::new(500, "DOCKLINER_PORT is not configured. Set DOCKLINER_PORT=<free-port> or set DOCKLINER_PORT_SELECTION=auto to let DockLiner choose a free port."));
    }
    let list = allowed_ports();
    let from = list.iter().position(|p| *p as i64 == num("PORT", 50021)).unwrap_or(0);
    let p = list[from..].iter().chain(&list[..from]).copied().find(|p| free(*p))
        .ok_or_else(|| Fail::new(500, "Could not find a free port in DOCKLINER_ALLOWED_PORTS. Free a port from the whitelist or add more ports."))?;
    write(&[("PORT", p.to_string())])?;
    println!("[DockLiner] Auto-selected free port: {p}");
    Ok(p)
}
