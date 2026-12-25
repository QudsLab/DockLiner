//! DockLiner's own version: looking for a newer one, installing it, and restarting.
//!
//! The new files are put in place by `scripts/self_update.py`, a helper outside this process that also goes
//! back when the new version doesn't answer. Its progress is in `logs/self_update.json`.
use crate::{config, db, dbmove, docker, jobs, util::*, web::{Who::*, *}};
use serde_json::{json, Value as J};
use std::{fs, path::{Path, PathBuf}, process::Stdio, sync::{Mutex, OnceLock}, time::{Duration, Instant}};

/// Changes on every start: the pages use it to notice that a restart is over.
fn boot() -> &'static (String, String) { static B: OnceLock<(String, String)> = OnceLock::new(); B.get_or_init(|| (random_hex(6), utc())) }
fn utc() -> String { chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string() }
fn clock() -> String { chrono::Local::now().format("%H:%M:%S").to_string() }

fn git(args: &[&str], timeout: f64) -> jobs::Done { let c: Vec<String> = std::iter::once("git").chain(args.iter().copied()).map(String::from).collect(); jobs::run(&c, None, timeout).unwrap_or_else(|e| jobs::Done::failed(e.text())) }
fn out(args: &[&str]) -> String { let d = git(args, 60.0); if d.ok() { d.out.trim().into() } else { String::new() } }
fn python() -> Res<String> { std::env::var("DOCKLINER_PYTHON").ok().filter(|p| !p.is_empty()).or_else(|| ["python3", "python"].iter().find_map(|n| docker::which(n)).map(show)).ok_or(Fail::new(500, "Python 3 is needed for upgrades and restarts, and it is not installed")) }

/// The service DockLiner runs as, "" when it isn't one. Linux is asked: the name in .env can be wrong, and
/// restarting a name that doesn't exist does nothing.
pub fn service() -> String {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        if cfg!(windows) { return std::env::var("DOCKLINER_SERVICE").unwrap_or_default(); }
        let t = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let unit = t.trim().lines().last().and_then(|l| l.rsplit('/').next()).unwrap_or("").to_string();
        let Some(name) = unit.strip_suffix(".service") else { return String::new() };
        let main = jobs::run(&["systemctl", "show", "-p", "MainPID", "--value", &unit].map(String::from), None, 10.0).map(|d| d.out.trim().to_string()).unwrap_or_default();
        if main == std::process::id().to_string() { name.into() } else { String::new() }
    }).clone()
}
/// A process that outlives this one.
fn detached(cmd: &[String], env: &[(&str, &str)]) -> Res<()> {
    let mut c = jobs::command(cmd, None);
    c.stdout(Stdio::null()).stderr(Stdio::null()).envs(env.iter().copied());
    #[cfg(windows)] { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0200); }
    #[cfg(unix)] { use std::os::unix::process::CommandExt; c.process_group(0); }
    let mut child = c.spawn()?;
    thread("helper", move || { let _ = child.wait(); });
    Ok(())
}
pub fn restart() -> Res<J> {
    let s = service();
    if !s.is_empty() && cfg!(windows) {
        thread("restart", || { sleep(0.5); std::process::exit(1); });  // the service manager starts it again
        return Ok(json!({"ok": true, "mode": "service", "service": s, "method": "exit"}));
    }
    if !s.is_empty() {
        detached(&["systemctl", "restart", &s].map(String::from), &[]).map_err(|e| Fail::new(500, format!("systemctl restart failed: {e}")))?;
        return Ok(json!({"ok": true, "mode": "service", "service": s, "method": "systemctl"}));
    }
    detached(&[python()?, "scripts/restart.py".into(), std::process::id().to_string()], &[]).map_err(|e| Fail::new(500, format!("Restart failed: {e}")))?;
    Ok(json!({"ok": true, "mode": "process", "message": "Restart triggered. Refresh in a few seconds."}))
}

// ---------- state ----------

fn state_file() -> PathBuf { "logs/self_update.json".into() }
fn read() -> J { fs::read(state_file()).ok().and_then(|b| serde_json::from_slice::<J>(&b).ok()).filter(|j| j.is_object()).unwrap_or(json!({"state": "idle", "log": []})) }
fn write(s: &J) { let _ = fs::create_dir_all("logs"); let _ = write_private(&state_file(), serde_json::to_string_pretty(s).unwrap().as_bytes()); }
fn say(s: &mut J, line: &str) { if !s["log"].is_array() { s["log"] = json!([]); } s["log"].as_array_mut().unwrap().push(json!(format!("{} {line}", clock()))); write(s); }
fn busy(s: &J) -> bool { ["running", "restarting", "applied"].contains(&s.s("state").as_str()) }
pub fn status() -> J {
    let mut s = read();
    // The helper put the update in place and this is the new process: done.
    if s["state"] == "applied" && s["from_boot_id"] != boot().0.as_str() {
        s["state"] = json!("done");
        s["result"] = json!("updated");
        say(&mut s, "server restarted on the new version");
    }
    if busy(&s) && now_f() - s.f("started_ts") > 900.0 { s["state"] = json!("error"); say(&mut s, "update timed out"); }
    s["boot_id"] = json!(boot().0);
    s["current_commit"] = json!(out(&["rev-parse", "--short", "HEAD"]));
    s
}

// ---------- looking ----------

pub fn info() -> J {
    if !Path::new(".git").exists() { return json!({"git": false}); }
    let t = out(&["log", "-1", "--format=%h%n%cI%n%s"]);
    let mut l = t.splitn(3, '\n');
    let mut next = || l.next().unwrap_or("").to_string();
    json!({"git": true, "branch": out(&["rev-parse", "--abbrev-ref", "HEAD"]), "commit": next(), "commit_date": next(), "commit_subject": next()})
}
static LAST: Mutex<Option<(Instant, J)>> = Mutex::new(None);
pub fn check(fetch: bool, max_age: u64) -> J {
    if !Path::new(".git").exists() { return json!({"git": false, "update_available": false, "message": "DockLiner is not running from a git checkout, so it can't update itself. Reinstall with the setup script."}); }
    if fetch { if let Some((at, v)) = LAST.lock().unwrap().as_ref() { if at.elapsed() < Duration::from_secs(max_age) { return v.clone(); } } }
    let mut problem = String::new();
    if fetch { let d = git(&["fetch", "--quiet", "--prune", "origin"], 90.0); if !d.ok() { problem = cut(if d.err.trim().is_empty() { &d.out } else { &d.err }.trim(), 500); } }
    let mut o = info();
    let mut up = out(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]);
    if up.is_empty() { up = format!("origin/{}", o.opt("branch").unwrap_or("main".into())); }
    let n: Vec<i64> = out(&["rev-list", "--left-right", "--count", &format!("HEAD...{up}")]).split_whitespace().filter_map(|x| x.parse().ok()).collect();
    let (ahead, behind) = (n.first().copied().unwrap_or(0), n.get(1).copied().unwrap_or(0));
    let commits: Vec<J> = if behind == 0 { vec![] } else { out(&["log", "--format=%h%x1f%s%x1f%cI", &format!("HEAD..{up}"), "-n", "30"]).lines().filter_map(|l| { let p: Vec<&str> = l.split('\x1f').collect(); (p.len() == 3).then(|| json!({"sha": p[0], "subject": p[1], "date": p[2]})) }).collect() };
    let dirty: Vec<String> = git(&["status", "--porcelain", "--untracked-files=no"], 60.0).out.lines().filter(|l| l.len() > 3).map(|l| l[3..].to_string()).collect();
    for (k, v) in [("remote_commit", json!(out(&["rev-parse", "--short", &up]))), ("upstream", json!(up)), ("behind", json!(behind)), ("ahead", json!(ahead)), ("update_available", json!(behind > 0)), ("commits", json!(commits)), ("dirty_files", json!(dirty)),
        ("requirements_changed", json!(false)), ("fetch_error", json!(problem)), ("checked_at", json!(utc()))] { o[k] = v; }
    if fetch { *LAST.lock().unwrap() = Some((Instant::now(), o.clone())); }
    o
}

// ---------- installing ----------

pub fn start() -> Res<J> {
    let already = || Fail::new(409, "An update is already running.");
    if busy(&read()) && now_f() - read().f("started_ts") < 900.0 { return Err(already()); }
    jobs::claim("upgrade", "The DockLiner upgrade", "", "upgrade", None).map_err(|_| already())?;
    let mut s = json!({"state": "running", "started_at": utc(), "started_ts": now_f(), "from_boot_id": boot().0, "log": []});
    write(&s);
    jobs::start("upgrade".into(), move || {
        if let Err(e) = install(&mut s) {
            let mut text = if e.is_stop() { "Stopped. DockLiner stays on the version it had.".into() } else { e.text() };
            s["state"] = json!("error");
            say(&mut s, &format!("ERROR: {text}"));
            let log = real("logs").join(format!("upgrade_{}.log", chrono::Local::now().format("%Y%m%d_%H%M%S")));
            let lines: Vec<&str> = s["log"].as_array().unwrap().iter().filter_map(|l| l.as_str()).collect();
            if write_private(&log, format!("{}\n", lines.join("\n")).as_bytes()).is_ok() { text += &format!("\nLog file: {}", show(log)); }
            s["error"] = json!(text);
            write(&s);
        }
        *LAST.lock().unwrap() = None;
        Ok(())
    });
    Ok(json!({"ok": true, "boot_id": boot().0}))
}
fn install(s: &mut J) -> Res<()> {
    say(s, "checking for updates...");
    let i = check(true, 0);
    jobs::check()?;
    if i["git"] == false { return bad(i.s("message")); }
    if i.has("fetch_error") && !i.s("fetch_error").is_empty() { return bad(format!("git fetch failed: {}", i.s("fetch_error"))); }
    if !i.b("update_available") { s["state"] = json!("done"); s["result"] = json!("up_to_date"); say(s, "already up to date"); return Ok(()); }
    let up = i.s("upstream");
    if i.i("ahead") > 0 { return bad(format!("this install has {} local commit(s) not on {up}; resolve them manually with git.", i["ahead"])); }
    s["from_commit"] = i["commit"].clone();
    s["to_commit"] = i["remote_commit"].clone();
    say(s, &format!("updating {} -> {} ({} commit(s))", i.s("commit"), i.s("remote_commit"), i["behind"]));

    // The new program is fetched and tried first: until here nothing has changed.
    let py = python()?;
    let list = git(&["show", &format!("{up}:bin.json")], 60.0);
    if list.ok() {
        let f = std::env::temp_dir().join(format!("dockliner-{}.json", random_hex(8)));
        write_private(&f, list.out.as_bytes())?;
        say(s, "downloading the new program...");
        let d = jobs::run(&[py.clone(), "main.py".into(), "--get".into(), show(&f)], None, 900.0);
        let _ = fs::remove_file(&f);
        let d = d?;
        if !d.ok() { return bad(format!("the new program could not be downloaded: {}", tail(d.all().trim(), 800))); }
    }
    keep(s, &up, &py).map_err(|e| if e.is_stop() { e } else { Fail::new(500, format!("backup failed, so nothing was updated: {e}")) })?;
    jobs::check()?;

    s["state"] = json!("restarting");
    say(s, "applying update and restarting...");
    let host = config::hosts().remove(0);
    let host = match host.as_str() { "" | "0.0.0.0" | "::" => "127.0.0.1".into(), h if h.contains(':') => format!("[{h}]"), h => h.to_string() };
    s["ping"] = json!(format!("http://{host}:{}/api/ping", config::IN_USE.load(std::sync::atomic::Ordering::Relaxed)));
    write(s);
    let helper = [py, show(real("scripts/self_update.py")), up, std::process::id().to_string()];
    jobs::shield("putting the new version in place", || {
        let name = service();
        // systemd ends everything a service started when it restarts it. As a unit of its own the helper
        // survives, and can go back if the new version fails.
        if !name.is_empty() && !cfg!(windows) && docker::which("systemd-run").is_some() {
            let mut c: Vec<String> = ["systemd-run", "--quiet", "--collect", &format!("--unit=dockliner-update-{}", now()), "--property=KillMode=process", &format!("--working-directory={}", show(config::root())), &format!("--setenv=DOCKLINER_SERVICE={name}")].map(String::from).to_vec();
            for k in ["PATH", "HOME", "LANG", "DOCKLINER_ENV_FILE"] { if let Ok(v) = std::env::var(k) { c.push(format!("--setenv={k}={v}")); } }
            c.push("--".into());
            c.extend(helper.iter().cloned());
            if jobs::run(&c, None, 20.0)?.ok() { return Ok(()); }
        }
        detached(&helper, &[("DOCKLINER_SERVICE", &name)])
    })
}
/// The code, .env and the database as they are, in the same folders `upgrade.sh` makes. The newest five stay.
fn keep(s: &mut J, up: &str, py: &str) -> Res<()> {
    let to = real("backups").join(format!("upgrade_{}", chrono::Local::now().format("%Y%m%d_%H%M%S")));
    fs::create_dir_all(&to)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(&to, fs::Permissions::from_mode(0o700))?; }
    fs::copy("scripts/upgrade_tools.py", to.join("upgrade_tools.py"))?;
    let d = jobs::run(&[py.into(), "scripts/upgrade_tools.py".into(), "save".into(), show(config::root()), show(&to), up.into()], None, 600.0)?;
    if !d.ok() { return Err(Fail::new(500, d.all().trim())); }
    fs::write(to.join("previous_commit"), out(&["rev-parse", "HEAD"]))?;
    if Path::new(".env").exists() { copy_file(Path::new(".env"), &to.join(".env"))?; }
    dbmove::to_file(&to.join("dockliner.db"))?;
    if let Ok(p) = db::wanted()? { fs::write(to.join("db_path"), show(real(p)))?; }
    let mut old: Vec<PathBuf> = fs::read_dir("backups")?.flatten().map(|e| e.path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("upgrade_")).collect();
    old.sort();
    for o in old.iter().rev().skip(5) { remove_tree(o); }
    say(s, &format!("backup saved to backups/{}", to.file_name().unwrap().to_string_lossy()));
    s["backup"] = json!(show(to));
    Ok(())
}

pub fn routes(r: &mut Routes) {
    boot();
    r.add("GET", "/api/ping", Anyone, |_| Ok(json!({"ok": true, "boot_id": boot().0, "boot_at": boot().1}).into()));
    r.add("GET", "/api/system/update/check", User, |r| { let mut c = check(r.arg_b("fetch", true), 60); c["version"] = json!(config::VERSION); Ok(c.into()) });
    r.add("GET", "/api/system/update/status", User, |_| Ok(status().into()));
    r.add("POST", "/api/system/update", User, |r| { let a = start()?; r.audit("self_update", "dockliner", ""); Ok(a.into()) });
    r.add("POST", "/api/system/restart", User, |r| { r.audit("restart", "dockliner", ""); Ok(restart()?.into()) });
}
