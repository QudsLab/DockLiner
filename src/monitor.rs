//! What the server and its containers used, over the last month.
//!
//! A thread measures the server every 5 seconds. The last 10 minutes stay in memory for the live view;
//! every minute the average and the peak are written down. Containers and the busiest processes are
//! measured every two minutes, the disks every ten. store.rs says where the numbers go.
use crate::{config, docker, jobs, owners, store::{self, CONTAINER, HOST}, util::*, web::wrong};
use serde_json::{json, Value as J};
use std::{collections::{HashMap, HashSet, VecDeque}, io::{BufRead, BufReader}, path::{Path, PathBuf}, process::{Child, Stdio}, sync::{Mutex, OnceLock}, time::{Duration, Instant}};
use sysinfo::{Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind, Users};

const TICK: i64 = 5;
pub const CONTAINER_EVERY: i64 = 120;
pub const DISK_EVERY: i64 = 600;
const TOP: usize = 8;  // programs written down each time, by processor and again by memory
const MAX_POINTS: i64 = 360;
pub const RANGES: [(&str, i64); 6] = [("10m", 600), ("1h", 3600), ("6h", 21600), ("24h", 86400), ("7d", 7 * 86400), ("30d", 30 * 86400)];
pub fn span(name: &str) -> Res<i64> { RANGES.iter().find(|r| r.0 == name).map(|r| r.1).ok_or_else(|| { let mut f = wrong("query", "range", ""); f.detail = json!("range must be one of 10m, 1h, 6h, 24h, 7d, 30d"); f }) }

static LIVE: Mutex<VecDeque<(i64, J)>> = Mutex::new(VecDeque::new());

// ---------- measuring ----------

/// Turns counters that only grow into bytes per second.
#[derive(Default)]
struct Rates(HashMap<String, (Instant, f64)>);
impl Rates {
    fn of(&mut self, key: String, v: Option<f64>) -> Option<f64> {
        let (v, now) = (v?, Instant::now());
        let (t, old) = self.0.insert(key, (now, v))?;
        let s = (now - t).as_secs_f64();
        (v >= old && s > 0.0).then(|| (v - old) / s)  // else the counter began again
    }
}
/// Total and used bytes of the disk a folder is on, and how full it is for normal use.
pub fn usage(p: &Path) -> (u64, u64, f64) {
    #[cfg(unix)] unsafe {
        let c = std::ffi::CString::new(p.to_string_lossy().as_bytes()).unwrap_or_default();
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 { return (0, 0, 0.0); }
        let b = s.f_frsize as u64;
        let (total, used, free) = (s.f_blocks as u64 * b, (s.f_blocks - s.f_bfree) as u64 * b, s.f_bavail as u64 * b);
        return (total, used, if used + free == 0 { 0.0 } else { round(100.0 * used as f64 / (used + free) as f64, 1) });
    }
    #[cfg(not(unix))] { let (total, free) = disk_space(p); (total, total - free, if total == 0 { 0.0 } else { round(100.0 * (total - free) as f64 / total as f64, 1) }) }
}
fn main_disk() -> PathBuf { if cfg!(windows) { real(config::projects_dir()).ancestors().last().unwrap().into() } else { "/".into() } }
/// Bytes all disks read and wrote since the server started.
fn disk_io() -> Option<(f64, f64)> {
    #[cfg(target_os = "linux")] {
        let t = std::fs::read_to_string("/proc/diskstats").ok()?;
        return Some(t.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).filter(|c| c.len() > 9 && !["loop", "ram", "dm-", "zram", "md"].iter().any(|x| c[2].starts_with(x)) && Path::new("/sys/block").join(c[2]).exists())
            .fold((0.0, 0.0), |a, c| (a.0 + c[5].parse::<f64>().unwrap_or(0.0) * 512.0, a.1 + c[9].parse::<f64>().unwrap_or(0.0) * 512.0)));
    }
    #[cfg(not(target_os = "linux"))] Some(sysinfo::Disks::new_with_refreshed_list().iter().map(|d| d.usage()).fold((0.0, 0.0), |a, u| (a.0 + u.total_read_bytes as f64, a.1 + u.total_written_bytes as f64)))
}
pub fn memory() -> (u64, u64, f64) { let mut s = System::new(); s.refresh_memory(); let (t, u) = (s.total_memory(), s.total_memory() - s.available_memory()); (t, u, if t == 0 { 0.0 } else { round(100.0 * u as f64 / t as f64, 1) }) }
fn swap() -> (u64, u64, f64) { let mut s = System::new(); s.refresh_memory(); let (t, u) = (s.total_swap(), s.used_swap()); (t, u, if t == 0 { 0.0 } else { round(100.0 * u as f64 / t as f64, 1) }) }
pub fn cores() -> usize { static N: OnceLock<usize> = OnceLock::new(); *N.get_or_init(|| { let mut s = System::new(); s.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing()); s.cpus().len().max(1) }) }

fn watch_host() {
    let (mut sys, mut rate, mut minute, mut seen, mut pruned) = (System::new(), Rates::default(), now() / 60, Vec::<J>::new(), None::<Instant>);
    sys.refresh_cpu_usage();  // the first answer means nothing
    loop {
        sleep(TICK as f64);
        sys.refresh_cpu_usage();
        let (net, io) = (Networks::new_with_refreshed_list(), disk_io());
        let sum = |f: fn(&sysinfo::NetworkData) -> u64| Some(net.iter().map(|n| f(n.1) as f64).sum::<f64>());
        let m = json!({"cpu": round(sys.global_cpu_usage() as f64, 1), "ram": memory().2, "disk": usage(&main_disk()).2, "swap": swap().2, "load": System::load_average().one,
            "net_in": rate.of("in".into(), sum(|n| n.total_received())), "net_out": rate.of("out".into(), sum(|n| n.total_transmitted())), "disk_read": rate.of("r".into(), io.map(|x| x.0)), "disk_write": rate.of("w".into(), io.map(|x| x.1))});
        let t = now();
        if t / 60 != minute {
            if !seen.is_empty() {
                let all = |k: &str| seen.iter().filter(|x| x.has(k)).map(|x| x.f(k)).collect::<Vec<_>>();
                let mut row = json!({"ts": minute * 60});
                for k in HOST { let v = all(k.trim_end_matches("_max")); row[*k] = if v.is_empty() { J::Null } else if k.ends_with("_max") { json!(v.iter().cloned().fold(0.0, f64::max)) } else { json!(round(v.iter().sum::<f64>() / v.len() as f64, 2)) }; }
                let _ = store::save("host", &[row]);  // a full disk or a locked file: again at the next minute
            }
            (minute, seen) = (t / 60, vec![]);
        }
        seen.push(m.clone());
        let mut l = LIVE.lock().unwrap();
        l.push_back((t, m));
        while l.len() > (600 / TICK) as usize { l.pop_front(); }
        drop(l);
        if pruned.is_none_or(|p| p.elapsed().as_secs() > 3600) { pruned = Some(Instant::now()); let _ = store::prune(); }
    }
}

pub fn to_bytes(text: &str) -> Option<f64> {
    let t = text.trim();
    let i = t.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let unit = match t[i..].trim().to_lowercase().as_str() { "b" => 1.0, "kb" => 1e3, "mb" => 1e6, "gb" => 1e9, "tb" => 1e12, "kib" => 1024.0, "mib" => 1048576.0, "gib" => 1073741824.0, "tib" => 1099511627776.0, _ => return None };
    Some(t[..i].parse::<f64>().ok()? * unit)
}
fn percent(t: &str) -> Option<f64> { t.trim().trim_end_matches('%').parse().ok() }
fn pair(s: &J, k: &str) -> (Option<f64>, Option<f64>) { let t = s.s(k); let mut p = t.split('/').map(to_bytes); (p.next().flatten(), p.next().flatten()) }

fn watch_containers() {
    let mut rate = Rates::default();
    sleep(5.0);
    loop {
        if docker::installed() {
            let ts = now() / CONTAINER_EVERY * CONTAINER_EVERY;
            if let Ok(d) = jobs::run(&docker::cmd(&["stats", "--no-stream", "--format", "{{json .}}"]), None, 60.0) { if d.ok() {
                let rows: Vec<J> = d.out.lines().filter_map(|l| serde_json::from_str::<J>(l).ok()).filter(|s| !["", "--"].contains(&s.s("Name").as_str())).map(|s| {
                    // Docker counts 100% per core; the server view counts all cores as 100%.
                    let (n, cpu, ram) = (s.s("Name"), percent(&s.s("CPUPerc")).map(|c| round(c / cores() as f64, 2)), pair(&s, "MemUsage").0);
                    let (net, disk) = (pair(&s, "NetIO"), pair(&s, "BlockIO"));
                    json!({"name": n, "ts": ts, "cpu": cpu, "cpu_max": cpu, "ram": ram, "ram_max": ram, "net_in": rate.of(format!("{n}:in"), net.0), "net_out": rate.of(format!("{n}:out"), net.1), "disk_read": rate.of(format!("{n}:r"), disk.0), "disk_write": rate.of(format!("{n}:w"), disk.1)})
                }).collect();
                let _ = store::save("container", &rows);
            } }
        }
        sleep(CONTAINER_EVERY as f64);
    }
}

// ---------- processes and disks ----------

/// Passwords in a command are not for the screen or the database.
fn hide(cmd: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)((?:pass(?:word|wd)?|token|secret|api[_-]?key|authorization)[a-z_-]*(?:=|:|\s)\s*)\S+").unwrap()).replace_all(cmd, "${1}***").into_owned()
}
/// The container a process runs in, as the start of its id.
fn container_of(_pid: u32) -> String {
    #[cfg(target_os = "linux")] {
        static RE: OnceLock<regex::Regex> = OnceLock::new();
        let t = std::fs::read_to_string(format!("/proc/{_pid}/cgroup")).unwrap_or_default();
        return RE.get_or_init(|| regex::Regex::new(r"(?:docker[-/]|/)([0-9a-f]{64})").unwrap()).captures(&t).map(|c| c[1][..12].to_string()).unwrap_or_default();
    }
    #[cfg(not(target_os = "linux"))] String::new()
}
/// Puts the names of the container and its project where container_of() found an id.
fn name_containers(found: &mut [J]) {
    if !found.iter().any(|p| !p.s("container").is_empty()) { return; }
    let all: HashMap<String, (J, J)> = owners::listed().unwrap_or_default().into_iter().map(|c| (cut(&c.s("id"), 12), (c["name"].clone(), c["project"].clone()))).collect();
    for p in found { if let Some((n, q)) = all.get(&p.s("container")) { p["container"] = n.clone(); p["project"] = q.clone(); } }
}
/// Looks at every process. The processor share is since the last look, so the first one says 0.
pub struct Look { sys: System, users: Users, rate: Rates, at: Instant, homes: HashMap<(u32, u64), String> }
impl Look {
    pub fn new() -> Look { let mut l = Look { sys: System::new(), users: Users::new_with_refreshed_list(), rate: Rates::default(), at: Instant::now(), homes: HashMap::new() }; l.sys.refresh_memory(); l.look(); l }
    pub fn look(&mut self) -> Vec<J> {
        self.sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_cpu().with_memory().with_disk_usage().with_user(UpdateKind::OnlyIfNotSet).with_cmd(UpdateKind::OnlyIfNotSet));
        if self.at.elapsed().as_secs() > 600 { self.users.refresh(); self.at = Instant::now(); }
        let (all, mut out) = (self.sys.processes(), vec![]);
        for (pid, p) in all {
            let name = p.name().to_string_lossy().into_owned();
            if pid.as_u32() == 0 || name.is_empty() || p.thread_kind().is_some() || (cfg!(target_os = "linux") && p.memory() == 0) { continue; }  // a thread, or a part of the kernel
            let io = p.disk_usage();
            let user = p.user_id().and_then(|u| self.users.get_user_by_id(u)).map(|u| u.name().to_string()).unwrap_or_default();
            let cmd = p.cmd().iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join(" ");
            out.push(json!({"pid": pid.as_u32(), "name": name, "user": user, "command": hide(&cut(&cmd, 300)), "container": self.homes.entry((pid.as_u32(), p.start_time())).or_insert_with(|| container_of(pid.as_u32())).clone(), "project": "", "cpu": round(p.cpu_usage() as f64 / cores() as f64, 2), "ram": p.memory(), "since": p.start_time(),
                "disk_read": self.rate.of(format!("{pid}:r"), Some(io.total_read_bytes as f64)), "disk_write": self.rate.of(format!("{pid}:w"), Some(io.total_written_bytes as f64))}));
        }
        let alive: HashSet<String> = all.keys().map(|p| p.to_string()).collect();
        self.homes.retain(|k, _| all.contains_key(&sysinfo::Pid::from_u32(k.0)));
        self.rate.0.retain(|k, _| alive.contains(k.split(':').next().unwrap()));
        out
    }
}
/// One line for each program, whatever the number of its processes.
pub fn grouped(found: &[J]) -> Vec<J> {
    let (mut by, mut order) = (HashMap::<String, J>::new(), vec![]);
    for p in found {
        let n = p.s("name");
        let g = by.entry(n.clone()).or_insert_with(|| { order.push(n.clone()); json!({"name": n, "cpu": 0.0, "ram": 0, "disk_read": 0.0, "disk_write": 0.0, "count": 0}) });
        g["count"] = json!(g.i("count") + 1);
        g["ram"] = json!(g.i("ram") + p.i("ram"));
        for k in ["cpu", "disk_read", "disk_write"] { g[k] = json!(g.f(k) + p.f(k)); }
    }
    order.iter().map(|n| by.remove(n).unwrap()).collect()
}
/// The same, but apart for each user, command and container. `pid` is that of the busiest.
fn apart(found: &[J]) -> Vec<J> {
    let mut by: HashMap<[String; 4], J> = HashMap::new();
    for p in found {
        let g = by.entry(["name", "user", "command", "container"].map(|k| p.s(k))).or_insert_with(|| { let mut g = p.clone(); for k in ["count", "ram", "cpu", "disk_read", "disk_write", "top"] { g[k] = json!(0); } g });
        g["count"] = json!(g.i("count") + 1);
        g["ram"] = json!(g.i("ram") + p.i("ram"));
        for k in ["cpu", "disk_read", "disk_write"] { g[k] = json!(g.f(k) + p.f(k)); }
        if p.f("cpu") >= g.f("top") { g["top"] = p["cpu"].clone(); g["pid"] = p["pid"].clone(); }
    }
    by.into_values().collect()
}
/// The `n` busiest for each of these columns, each once.
pub fn busiest(found: &[J], by: &[&str], n: usize) -> Vec<J> {
    let mut keep = HashSet::new();
    for k in by { let mut i: Vec<usize> = (0..found.len()).collect(); i.sort_by(|a, b| found[*b].f(k).total_cmp(&found[*a].f(k))); keep.extend(i.into_iter().take(n)); }
    found.iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|x| x.1.clone()).collect()
}
pub fn processes() -> Vec<J> {
    static SEEN: Mutex<Option<(Look, Instant, Vec<J>)>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap();
    let s = g.get_or_insert_with(|| { let l = Look::new(); sleep(0.3); (l, Instant::now() - Duration::from_secs(9), vec![]) });
    if s.1.elapsed().as_secs_f64() > 1.5 { s.2 = s.0.look(); name_containers(&mut s.2); s.1 = Instant::now(); }
    s.2.clone()
}
pub fn disks() -> Vec<J> {
    let one = |name: String, device: String, kind: String| { let (total, used, pc) = usage(Path::new(&name)); json!({"name": name, "device": device, "type": kind, "used": used, "total": total, "percent": pc}) };
    let mut out: Vec<J> = vec![];
    #[cfg(unix)] {
        for l in std::fs::read_to_string("/proc/mounts").unwrap_or_default().lines() {
            let c: Vec<String> = l.split(' ').map(|x| x.replace("\\040", " ")).collect();
            if c.len() < 3 || !(c[0].starts_with("/dev/") || c[2] == "zfs") || c[0].contains("loop") || ["squashfs", "overlay"].contains(&c[2].as_str()) || out.iter().any(|d| d["device"] == c[0].as_str()) || !Path::new(&c[1]).is_dir() { continue; }
            out.push(one(c[1].clone(), c[0].clone(), c[2].clone()));
        }
        // DockLiner in a container, or a root disk with an unusual name.
        if !out.iter().any(|d| d["name"] == "/") { out.insert(0, one("/".into(), String::new(), String::new())); }
    }
    #[cfg(not(unix))] for d in sysinfo::Disks::new_with_refreshed_list().iter() { let m = show(d.mount_point()); if d.total_space() > 0 { out.push(one(m.clone(), m, d.file_system().to_string_lossy().into())); } }
    #[cfg(not(unix))] out.sort_by_key(|d| d.s("name"));
    out
}
fn watch_processes() {
    let (mut l, mut disk_at) = (Look::new(), None::<Instant>);
    loop {
        sleep(60.0);
        let ts = now() / 60 * 60;
        let all = apart(&l.look());
        let mut top = busiest(&all, &["cpu", "ram"], TOP);
        for p in busiest(&all, &["disk_read", "disk_write"], TOP / 2) { if p.f("disk_read") + p.f("disk_write") > 10240.0 && !top.contains(&p) { top.push(p); } }
        name_containers(&mut top);
        for t in &mut top { t["ts"] = json!(ts); t["who"] = json!(store::who_id(t).unwrap_or(0)); }
        let _ = store::save("process", &top);
        if disk_at.is_none_or(|d| d.elapsed().as_secs() as i64 >= DISK_EVERY) {
            disk_at = Some(Instant::now());
            let _ = store::save("disk", &disks().into_iter().map(|mut d| { d["ts"] = json!(ts); d }).collect::<Vec<_>>());
        }
    }
}

// ---------- containers right now ----------

const WATCHED_FOR: u64 = 15;  // seconds after the last question that `docker stats` keeps running
struct Now { seen: HashMap<String, (J, u64)>, asked: Instant, heard: Instant, turn: u64, id: u64, child: Option<Child> }
static NOW: Mutex<Option<Now>> = Mutex::new(None);

/// One line of a running `docker stats`: about one a second for each container.
fn note(n: &mut Now, line: &str) {
    let (Some(a), Some(b)) = (line.find('{'), line.rfind('}')) else { return };  // each round begins with codes that clear a terminal
    let Some(s) = line.get(a..=b).and_then(|t| serde_json::from_str::<J>(t).ok()) else { return };
    let name = s.s("Name");
    if name.is_empty() || name == "--" { return; }
    n.heard = Instant::now();
    if n.seen.get(&name).is_some_and(|x| x.1 == n.turn) { n.turn += 1; }  // docker names every running container once in a turn
    let ram = pair(&s, "MemUsage");
    n.seen.insert(name, (json!({"cpu": percent(&s.s("CPUPerc")).map(|c| round(c / cores() as f64, 2)), "ram": ram.0, "ram_limit": ram.1}), n.turn));
}
/// What each running container uses now. Docker is only followed while somebody looks.
pub fn containers_now() -> J {
    let mut g = NOW.lock().unwrap();
    let n = g.get_or_insert_with(|| Now { seen: HashMap::new(), asked: Instant::now(), heard: Instant::now(), turn: 0, id: 0, child: None });
    n.asked = Instant::now();
    if n.heard.elapsed().as_secs() > WATCHED_FOR { if let Some(mut c) = n.child.take() { let _ = c.kill(); let _ = c.wait(); } }  // it stopped talking, or nothing runs
    if n.child.is_none() && docker::installed() {
        n.heard = Instant::now();
        n.id += 1;
        let id = n.id;
        if let Ok(mut c) = jobs::command(&docker::cmd(&["stats", "--format", "{{json .}}"]), None).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
            let from = BufReader::new(c.stdout.take().unwrap());
            n.child = Some(c);
            thread("follow containers", move || {
                for l in from.lines().map_while(Result::ok) {
                    let mut g = NOW.lock().unwrap();
                    let n = g.as_mut().unwrap();
                    if n.id != id { return; }
                    note(n, &l);
                    if n.asked.elapsed().as_secs() > WATCHED_FOR { break; }
                }
                let mut g = NOW.lock().unwrap();
                let n = g.as_mut().unwrap();
                if n.id == id { if let Some(mut c) = n.child.take() { let _ = c.kill(); let _ = c.wait(); } }
            });
        }
    }
    let (turn, quiet) = (n.turn, n.heard.elapsed().as_secs() > 10);
    n.seen.retain(|_, c| turn - c.1 <= 2 && !quiet);
    json!({"ram_total": memory().0, "containers": n.seen.iter().map(|(k, v)| (k.clone(), v.0.clone())).collect::<serde_json::Map<_, _>>()})
}

pub fn start() {
    thread("adopt history", || { if let Err(e) = store::adopt_old_file() { eprintln!("[DockLiner] The older resource history stays where it is: {e}"); } });
    thread("watch host", watch_host);
    thread("watch containers", watch_containers);
    thread("watch processes", watch_processes);
}

// ---------- reading ----------

pub fn live() -> J {
    let ((total, used, _), (dt, du, _)) = (memory(), usage(&main_disk()));
    json!({"now": LIVE.lock().unwrap().back().map(|x| x.1.clone()), "server": {"cores": cores(), "ram_total": total, "ram_used": used, "disk_total": dt, "disk_used": du, "up_since": System::boot_time()}})
}
/// The load of every core since the last look.
fn each_core() -> Vec<f64> {
    static SEEN: Mutex<Option<(System, Instant)>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap();
    let old = g.as_ref().is_none_or(|s| s.1.elapsed().as_secs() > 60);
    let (s, at) = g.get_or_insert_with(|| (System::new(), Instant::now()));
    if old { s.refresh_cpu_usage(); sleep(0.3); s.refresh_cpu_usage(); *at = Instant::now(); }
    else if at.elapsed().as_secs_f64() >= 0.5 { s.refresh_cpu_usage(); *at = Instant::now(); }
    s.cpus().iter().map(|c| round(c.cpu_usage() as f64, 1)).collect()
}
pub fn right_now() -> J {
    let ((rt, ru, rp), (st, su, sp), l) = (memory(), swap(), System::load_average());
    let mut s = System::new();
    s.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    json!({"cores": each_core(), "load": [round(l.one, 2), round(l.five, 2), round(l.fifteen, 2)], "up_since": System::boot_time(), "ram": {"used": ru, "total": rt, "percent": rp}, "swap": {"used": su, "total": st, "percent": sp},
        "disks": disks(), "processes": s.processes().values().filter(|p| p.thread_kind().is_none()).count()})
}
/// The points of one range, at most MAX_POINTS of them: averages, and the peaks of cpu and memory.
pub fn history(name: &str, container: &str) -> Res<J> {
    let (span, now) = (span(name)?, now());
    let columns = if container.is_empty() { HOST } else { CONTAINER };
    let (step, points);
    if name == "10m" && container.is_empty() {
        step = TICK;
        points = LIVE.lock().unwrap().iter().map(|(t, m)| J::Array(std::iter::once(json!(t)).chain(HOST.iter().map(|k| store::num(&m[k.trim_end_matches("_max")]))).collect())).collect();
    } else {
        step = (span / MAX_POINTS).max(if container.is_empty() { 60 } else { CONTAINER_EVERY });
        points = store::series(if container.is_empty() { "host" } else { "container" }, container, now - span, store::EVER, step)?;
    }
    let cols: Vec<&str> = std::iter::once("ts").chain(columns.iter().copied()).collect();
    Ok(json!({"range": name, "from": now - span, "to": now, "step": step, "recorded_since": store::val(&format!("SELECT MIN(s.ts) FROM {}", store::between("host", 0, store::EVER)?), &[])?, "columns": cols, "points": points, "keep_days": store::KEEP_DAYS}))
}
pub fn containers(name: &str) -> Res<Vec<J>> { store::summary("container", now() - span(name)?.max(CONTAINER_EVERY * 3), "AVG(s.ram)") }
/// What used the server most in a period. A program counts as 0 when it was not among the busiest, so one
/// short burst does not come before something that is always busy.
pub fn top_processes(since: i64, until: i64, by: &str) -> Res<Vec<J>> {
    let from = store::between("process", since, until)?;
    let looks = store::val(&format!("SELECT COUNT(DISTINCT s.ts) FROM {from}"), &[])?.as_f64().unwrap_or(0.0).max(1.0);
    let by = if ["cpu", "ram", "disk_read", "disk_write"].contains(&by) { by } else { "cpu" };
    let rows = store::q(&format!("SELECT n.name AS name, SUM(s.cpu) / 100.0 AS cpu, MAX(s.cpu) / 100.0 AS cpu_max, SUM(s.ram) AS ram, MAX(s.ram) AS ram_max, SUM(s.disk_read) AS disk_read, SUM(s.disk_write) AS disk_write, MAX(s.`count`) AS `count`, MAX(s.ts) AS last_seen FROM {from} JOIN mon_name n ON n.id = s.name_id GROUP BY n.id, n.name ORDER BY SUM(s.{by}) DESC LIMIT 25"), &[])?;
    let share = |r: &J, k: &str| round(r.f(k) / looks, 2);
    Ok(rows.iter().map(|r| json!({"name": r["name"], "cpu": share(r, "cpu"), "cpu_max": r.f("cpu_max"), "ram": share(r, "ram"), "ram_max": r.i("ram_max"), "disk_read": share(r, "disk_read"), "disk_write": share(r, "disk_write"), "count": r["count"], "last_seen": r["last_seen"]})).collect())
}

// ---------- what listens ----------

/// (port, tcp, only this server, process id, process name)
pub fn listening() -> Res<Vec<(u16, bool, bool, u32, String)>> {
    let mut out = vec![];
    #[cfg(target_os = "linux")] {
        let mut owner: HashMap<String, u32> = HashMap::new();
        for p in std::fs::read_dir("/proc")?.flatten() { let Some(pid) = p.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            for f in std::fs::read_dir(p.path().join("fd")).into_iter().flatten().flatten() { if let Ok(l) = std::fs::read_link(f.path()) { if let Some(i) = l.to_str().and_then(|l| l.strip_prefix("socket:[")).and_then(|l| l.strip_suffix(']')) { owner.entry(i.into()).or_insert(pid); } } } }
        for (file, tcp) in [("tcp", true), ("tcp6", true), ("udp", false), ("udp6", false)] {
            for l in std::fs::read_to_string(format!("/proc/net/{file}")).unwrap_or_default().lines().skip(1) {
                let c: Vec<&str> = l.split_whitespace().collect();
                if c.len() < 10 || c[3] != if tcp { "0A" } else { "07" } { continue; }
                let Some((ip, port)) = c[1].split_once(':') else { continue };
                let pid = owner.get(c[9]).copied().unwrap_or(0);
                let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string();
                let local = if ip.len() == 8 { ip.ends_with("7F") } else { ip == "00000000000000000000000001000000" || (ip.starts_with("0000000000000000FFFF0000") && ip.ends_with("7F")) };
                out.push((u16::from_str_radix(port, 16).unwrap_or(0), tcp, local, pid, name));
            }
        }
    }
    #[cfg(not(target_os = "linux"))] {
        let mut s = System::new();
        s.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
        let d = jobs::run(&["netstat".into(), "-ano".into()], None, 20.0)?;
        for c in d.out.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()) {
            let tcp = c.first() == Some(&"TCP");
            if !(tcp && c.len() == 5 && c[2].ends_with(":0") || c.first() == Some(&"UDP") && c.len() == 4) { continue; }
            let Some((ip, port)) = c[1].rsplit_once(':') else { continue };
            let pid: u32 = c.last().unwrap().parse().unwrap_or(0);
            out.push((port.parse().unwrap_or(0), tcp, ip.starts_with("127.") || ip == "[::1]", pid, s.process(sysinfo::Pid::from_u32(pid)).map(|p| p.name().to_string_lossy().into_owned()).unwrap_or_default()));
        }
    }
    Ok(out)
}

#[test]
fn units() {
    assert_eq!(to_bytes("1.5MiB"), Some(1572864.0));
    assert_eq!(to_bytes("12kB"), Some(12000.0));
    assert_eq!(to_bytes("--"), None);
    let mut n = Now { seen: HashMap::new(), asked: Instant::now(), heard: Instant::now(), turn: 0, id: 0, child: None };
    for _ in 0..3 { note(&mut n, "\x1b[H{\"Name\":\"a\",\"CPUPerc\":\"10%\",\"MemUsage\":\"1MiB / 2MiB\"}"); }
    assert_eq!((n.turn, n.seen["a"].0.f("ram_limit")), (2, 2097152.0));
}
