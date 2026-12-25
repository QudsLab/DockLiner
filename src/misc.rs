//! The smaller parts of the API: account, tokens, Docker, logs, health checks, terminal, settings.
use crate::{auth, config, db, dbmove, docker, downloads, jobs, logs, monitor, net, projects::Project, upgrade, util::*, web::{Who::*, *}};
use serde_json::{json, Value as J};
use std::{collections::HashMap, fs, io::{Read, Seek, SeekFrom, Write}, net::{TcpStream, ToSocketAddrs, UdpSocket}, path::{Path, PathBuf}, process::{Child, ChildStdin, Stdio}, sync::{Arc, Mutex}, time::{Duration, Instant}};

/// One row or 404.
fn row(table: &str, id: i64, what: &str) -> Res<J> { db::main().rows(table, "WHERE id = ?", &[json!(id)])?.into_iter().next().ok_or(Fail::new(404, what)) }
fn all(table: &str, rest: &str, p: &[J]) -> Res<J> { Ok(J::Array(db::main().rows(table, rest, p)?)) }
fn or_500(r: (i32, String)) -> Answer { if r.0 == 0 { Ok(json!({"ok": true, "output": r.1}).into()) } else { Err(Fail::new(500, r.1)) } }

// ---------- account and version ----------

fn password(r: &Req) -> Answer {
    let b = r.json()?;
    let (old, new) = (need(&b, "current")?, need(&b, "new")?);
    let n = new.chars().count();
    if n < 12 { return Err(wrong("body", "new", "String should have at least 12 characters")); }
    if n > 200 { return Err(wrong("body", "new", "String should have at most 200 characters")); }
    if !auth::allow(&format!("login:{}", r.ip), 5, 60) { return Err(Fail::new(429, "Too many attempts; try again in a minute")); }
    if !auth::verify(&r.user, &old) { r.audit("password_change_failed", &r.user, ""); return bad("Current password is wrong"); }
    if new == old { return bad("Choose a different password"); }
    auth::set_password(&r.user, &new).map_err(|e| Fail::new(500, format!("Password not changed: {e}")))?;
    r.audit("password_change", &r.user, "");
    Ok(crate::pages::signed_in(r, &r.user, ok()))  // keep this browser signed in
}
fn version(_: &Req) -> Answer {
    let v = net::github("repos/QudsLab/DockLiner/releases/latest", "").map(|x| x.0).unwrap_or(J::Null);
    let latest = v.opt("tag_name").map(|t| t.trim_start_matches('v').to_string()).unwrap_or(config::VERSION.into());
    let new = latest != config::VERSION && latest != "0.0.0";
    Ok(json!({"current": config::VERSION, "latest": latest, "has_update": new, "update_available": new, "url": v["html_url"]}).into())
}

// ---------- migrations ----------

fn migrate(_: &Req) -> Answer {
    let ops = db::main().differences()?;
    if ops.is_empty() { return Ok(json!({"applied": 0, "message": "No migrations needed"}).into()); }
    let n = db::main().run_changes(&ops.iter().map(|o| o.s("sql")).collect::<Vec<_>>())?;
    db::PENDING.write().unwrap().clear();
    Ok(json!({"applied": n, "message": format!("Applied {n} migration operations")}).into())
}
fn migrate_some(r: &Req) -> Answer {
    let b = r.json()?;
    let sql: Vec<String> = b["sql"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(Into::into)).collect();
    if sql.is_empty() { return bad("No SQL provided"); }
    let ops = db::main().differences()?;
    if sql.iter().any(|s| !ops.iter().any(|o| o["sql"] == s.as_str())) { return bad("SQL does not match pending migration"); }
    let n = db::main().run_changes(&sql)?;
    *db::PENDING.write().unwrap() = db::main().differences()?;
    Ok(json!({"applied": n}).into())
}

// ---------- health checks and webhooks ----------

fn checks(rest: &str, p: &[J]) -> Res<Vec<J>> { let mut v = db::main().rows("health_checks", rest, p)?; for c in &mut v { c.as_object_mut().unwrap().remove("created_at"); } Ok(v) }
fn one_check(id: i64) -> Res<J> { checks("WHERE id = ?", &[json!(id)])?.pop().ok_or(Fail::new(404, "Not found")) }
fn check_fields(b: &J) -> Res<J> {
    let mut o = json!({});
    for k in ["protocol", "host", "path"] { if b.has(k) { o[k] = json!(need(b, k)?); } }
    for k in ["project_id", "port", "interval_seconds"] { if b.has(k) { o[k] = json!(need_i(b, k)?); } }
    if b.has("enabled") { o["enabled"] = json!(b.b("enabled")); }
    Ok(o)
}
fn probe(c: &J) -> J {
    let (host, port, t) = (c.opt("host").unwrap_or("localhost".into()), c.i("port"), Instant::now());
    if port == 0 { return json!({"status": "down", "latency_ms": null, "error": "no port"}); }
    let r: Result<bool, String> = if c.s("protocol") == "tcp" {
        (host.as_str(), port as u16).to_socket_addrs().map_err(|e| e.to_string()).and_then(|mut a| a.next().ok_or("unknown host".to_string())).and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(5)).map(|_| true).map_err(|e| e.to_string()))
    } else { net::agent().get(&format!("http://{host}:{port}{}", c.opt("path").unwrap_or("/".into()))).timeout(Duration::from_secs(5)).call().map(|r| r.status() < 400).map_err(|e| net::said(e).text()) };
    match r { Ok(up) => json!({"status": if up { "up" } else { "down" }, "latency_ms": t.elapsed().as_millis() as i64, "error": null}), Err(e) => json!({"status": "down", "latency_ms": null, "error": e}) }
}
fn look(c: &J) -> Res<J> {
    let r = probe(c);
    db::main().update("health_checks", c.i("id"), json!({"last_check": stamp(), "last_status": r["status"], "last_latency_ms": r["latency_ms"]}))?;
    Ok(r)
}
fn hook(url: &str, event: &str, payload: J) -> bool { net::agent().post(url).timeout(Duration::from_secs(10)).send_json(json!({"event": event, "payload": payload, "timestamp": iso(&json!(stamp()))})).is_ok() }
fn run_check(r: &Req) -> Answer {
    let c = row("health_checks", r.id("hid")?, "Not found")?;
    let a = look(&c)?;
    if a["status"] != "up" {
        for w in db::main().rows("webhooks", "WHERE enabled = 1", &[])? { if w.s("events").contains("health_fail") { hook(&w.s("url"), "health_fail", json!({"project_id": c["project_id"], "status": a["status"], "error": a["error"]})); } }
        logs::notify("error", &format!("Health check failed: project {}", c.i("project_id")), &a.opt("error").unwrap_or("down".into()));
    }
    Ok(a.into())
}
fn poll(_: &Req) -> Answer {
    for c in db::main().rows("health_checks", "WHERE enabled = 1", &[])? { look(&c)?; }
    let (d, projects) = (db::main(), Project::all_of()?);
    for s in docker::stats() {
        let name = s.s("Name");
        let id = projects.iter().find(|p| name.contains(&p.name())).map(|p| p.id());
        for (kind, key) in [("cpu_percent", "CPUPerc"), ("mem_percent", "MemPerc"), ("mem_usage", "MemUsage"), ("net_io", "NetIO"), ("block_io", "BlockIO")] {
            if let Some(v) = s.opt(key) { d.insert("metrics", json!({"project_id": id, "container_id": s.opt("Container").unwrap_or(s.s("ID")), "container_name": name, "metric_type": kind, "value": v, "recorded_at": stamp()}))?; }
        }
    }
    d.x("DELETE FROM metrics WHERE recorded_at < ?", &[json!(stamp_ago(6 * 3600))])?;
    Ok(ok().into())
}

// ---------- Docker ----------

fn act(r: &Req, action: &str, target: &str, args: &[&str]) -> Answer {
    if target.starts_with('-') { return bad("Not a valid name"); }
    let a = docker::act(args, 30.0);
    r.audit(action, target, "");
    or_500(a)
}
fn remove_container(r: &Req) -> Answer { let c = r.part("cid"); let mut a = vec!["rm", &c]; if r.arg_b("force", false) { a.push("-f"); } act(r, "container_remove", &c, &a) }
fn remove_image(r: &Req) -> Answer { let c = r.part("iid"); let mut a = vec!["rmi", &c]; if r.arg_b("force", false) { a.push("-f"); } act(r, "image_remove", &c, &a) }
fn cid(r: &Req) -> Res<String> { let c = r.part("cid"); if c.starts_with('-') { bad("Not a valid name") } else { Ok(c) } }
fn top(r: &Req) -> Answer {
    let d = docker::run(&["top", &cid(r)?], None, 15.0);
    let mut l = d.out.trim().lines();
    let heads: Vec<&str> = l.next().unwrap_or("").split_whitespace().collect();
    if !d.ok() || heads.is_empty() { return Ok(json!([]).into()); }
    Ok(J::Array(l.map(|x| {
        let (mut rest, mut o) = (x.trim(), json!({}));
        for (i, h) in heads.iter().enumerate() {
            let (v, more) = if i + 1 == heads.len() { (rest, "") } else { rest.split_once(char::is_whitespace).unwrap_or((rest, "")) };
            o[*h] = json!(v);
            rest = more.trim_start();
        }
        o
    }).collect()).into())
}

// ---------- overview ----------

static IPS: Mutex<(String, String, i64, bool)> = Mutex::new((String::new(), String::new(), 0, false));
/// The last known addresses. They are looked up in the background: nothing waits for another website.
fn addresses() -> J {
    let mut g = IPS.lock().unwrap();
    if now() - g.2 > 3600 && !g.3 {
        g.3 = true;
        thread("addresses", || {
            let private = UdpSocket::bind("0.0.0.0:0").and_then(|s| { s.connect("8.8.8.8:53")?; s.local_addr() }).map(|a| a.ip().to_string()).unwrap_or_default();
            let public = net::agent().get("https://api.ipify.org?format=json").timeout(Duration::from_secs(5)).call().ok().and_then(|r| r.into_json::<J>().ok()).map(|j| j.s("ip")).unwrap_or_default();
            // Look again in an hour, or in a minute when there was no answer.
            let mut g = IPS.lock().unwrap();
            if !private.is_empty() { g.1 = private; }
            g.2 = now() - if public.is_empty() { 3540 } else { 0 };
            if !public.is_empty() { g.0 = public; }
            g.3 = false;
        });
    }
    json!({"public": g.0, "private": g.1, "pending": g.3})
}
fn docker_overview(_: &Req) -> Answer {
    if !docker::installed() { return Ok(json!({"installed": false, "running": false, "version": "", "containers": 0, "active": 0, "images": 0}).into()); }
    let (images, version, list) = std::thread::scope(|s| { let (i, v) = (s.spawn(docker::images), s.spawn(docker::version)); let l = docker::containers(); (i.join().unwrap_or_default(), v.join().unwrap_or_default(), l) });
    let on = docker::running();
    Ok(json!({"installed": true, "running": on, "version": if on { version } else { String::new() }, "containers": list.len(), "active": list.iter().filter(|c| c.s("State").eq_ignore_ascii_case("running")).count(), "images": images.len()}).into())
}
fn names() -> Res<HashMap<i64, String>> { Ok(db::main().q("SELECT id, name FROM projects", &[])?.iter().map(|p| (p.i("id"), p.s("name"))).collect()) }
fn stop_job(r: &Req) -> Answer {
    let j = jobs::find(&r.part("id")).ok_or(Fail::new(404, "This is not running any more"))?;
    if !j.stoppable.load(std::sync::atomic::Ordering::SeqCst) { return conflict(format!("{} can't be stopped; it ends by itself in a moment", j.what)); }
    j.stop(&r.user);
    r.audit("job_stop", &j.what, "");
    Ok(j.public().into())
}
/// One kind of log, newest first. `next` is the `before` of the older part, null at the end.
fn log_rows(r: &Req) -> Answer {
    let kind = r.part("kind");
    let (table, time, looked): (_, _, &[&str]) = match kind.as_str() {
        "operations" => ("operation_logs", "created_at", &["line", "op_type", "op_key"]), "system" => ("system_logs", "created_at", &["message", "details", "source"]),
        "errors" => ("error_logs", "created_at", &["message", "stack", "url", "source"]), "audit" => ("audit_logs", "timestamp", &["action", "target", "user", "ip", "details"]),
        "notifications" => ("notifications", "created_at", &["title", "body"]), _ => return missing("Unknown log"),
    };
    let limit = r.arg_i("limit", 100)?.clamp(1, 500);
    let (mut when, mut p) = (vec!["1 = 1".to_string()], vec![]);
    if kind == "operations" { when.push(format!("op_key IS NOT NULL AND status IN {}", jobs::FINAL)); }  // one row per operation: its last line
    if r.query.contains_key("before") { when.push("id < ?".into()); p.push(json!(r.arg_i("before", 0)?)); }
    if r.query.contains_key("project") && ["operations", "system"].contains(&kind.as_str()) { when.push("project_id = ?".into()); p.push(json!(r.arg_i("project", 0)?)); }
    let s = r.arg("search").trim().to_string();
    if !s.is_empty() {
        when.push(format!("({})", looked.iter().map(|c| format!("`{c}` LIKE ? ESCAPE '/'")).collect::<Vec<_>>().join(" OR ")));
        let like = format!("%{}%", s.replace('/', "//").replace('%', "/%").replace('_', "/_"));
        p.extend(looked.iter().map(|_| json!(like)));
    }
    p.push(json!(limit));
    let rows = db::main().rows(table, &format!("WHERE {} ORDER BY id DESC LIMIT ?", when.join(" AND ")), &p)?;
    let names = names()?;
    let join = |v: Vec<String>| v.into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n");
    let items: Vec<J> = rows.iter().map(|x| {
        let pid = x.i("project_id");
        let mut o = json!({"id": x["id"], "at": x.opt(time).map(|t| t + "Z"), "project_id": x["project_id"], "project": if pid == 0 { String::new() } else { names.get(&pid).cloned().unwrap_or(format!("project #{pid}")) }});
        let more = match kind.as_str() {
            "operations" => json!({"tag": x["op_type"], "level": x["status"], "title": x["line"], "op_key": x["op_key"]}), "system" => json!({"tag": x["source"], "level": x["level"], "title": x["message"], "details": x["details"]}),
            "errors" => json!({"tag": x["source"], "level": x["level"], "title": x["message"], "details": join(vec![x.s("url"), x.s("user_agent"), x.s("stack")])}),
            "audit" => json!({"tag": x.opt("user").unwrap_or("-".into()), "level": "info", "title": format!("{} {}", x.s("action"), x.s("target")).trim(), "details": join(vec![x.s("details"), x.opt("ip").map(|i| format!("IP {i}")).unwrap_or_default(), x.s("user_agent")])}),
            _ => json!({"tag": "server", "level": x["level"], "title": x["title"], "details": x["body"]}),
        };
        for (k, v) in more.as_object().unwrap() { o[k] = v.clone(); }
        o
    }).collect();
    Ok(json!({"next": if rows.len() as i64 == limit { rows.last().map(|x| x["id"].clone()) } else { None }, "items": items}).into())
}
fn log_files() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = [config::logs_dir(), ".".into()].iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten()).map(|f| (f.file_name().to_string_lossy().into_owned(), f.path())).filter(|f| f.0.ends_with(".log") && f.1.is_file()).collect();
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}
fn log_file(r: &Req) -> Answer {
    let tail = r.arg_i("tail", 1000)?;
    if !(1..=20000).contains(&tail) { return Err(wrong("query", "tail", "Input should be between 1 and 20000")); }
    let (_, f) = log_files().into_iter().find(|f| f.0 == r.part("name")).ok_or(Fail::new(404, "Not found"))?;  // only a name from the list, never a path
    let mut f = fs::File::open(f)?;
    let (size, mut b) = (f.metadata()?.len(), vec![]);
    f.seek(SeekFrom::Start(size.saturating_sub(4 << 20)))?;
    f.take(4 << 20).read_to_end(&mut b)?;
    let t = String::from_utf8_lossy(&b).into_owned();
    let l: Vec<&str> = t.lines().collect();
    Ok(json!({"logs": l[l.len().saturating_sub(tail as usize)..].join("\n")}).into())
}
fn by_day(r: &Req) -> Answer {
    let limit = r.arg_i("limit", 500)?.clamp(1, 5000);
    let (mut when, mut p) = ("created_at >= ?".to_string(), vec![json!(stamp_ago(r.arg_i("limit_days", 30)?.clamp(0, 36500) * 86400))]);
    if let Some(s) = r.query.get("source").filter(|s| !s.is_empty()) { when += " AND source = ?"; p.push(json!(s)); }
    if r.query.contains_key("before") { when += " AND id < ?"; p.push(json!(r.arg_i("before", 0)?)); }
    p.push(json!(limit));
    let rows = db::main().rows("system_logs", &format!("WHERE {when} ORDER BY id DESC LIMIT ?"), &p)?;
    let next = if rows.len() as i64 == limit { rows.last().map(|x| x["id"].clone()) } else { None };
    let mut g = json!({});
    for x in rows { let d = cut(&x.s("created_at"), 10); if g[&d].is_null() { g[&d] = json!([]); } g[&d].as_array_mut().unwrap().push(json!({"id": x["id"], "source": x["source"], "level": x["level"], "message": x.s("message"), "details": x.s("details"), "project_id": x["project_id"], "created_at": x["created_at"]})); }
    Ok(json!({"groups": g, "next": next}).into())
}

// ---------- errors ----------

fn errors(r: &Req) -> Answer {
    let (source, limit) = (r.arg("source"), json!(r.arg_i("limit", 100)?.clamp(0, 5000)));
    Ok(if source.is_empty() { all("error_logs", "ORDER BY created_at DESC LIMIT ?", &[limit])? } else { all("error_logs", "WHERE source = ? ORDER BY created_at DESC LIMIT ?", &[json!(source), limit])? }.into())
}
/// Also for programs without a login, with a token of the day.
fn error_token(r: &Req) -> Res<J> {
    let b = serde_json::from_slice::<J>(&r.body).ok().filter(|b| b.is_object()).unwrap_or(json!({}));
    let t = r.query.get("token").cloned().filter(|t| !t.is_empty()).or(b.opt("token")).or(r.form.get("token").cloned()).unwrap_or_default();
    let want = Some(config::get("ERROR_API_TOKEN")).filter(|t| !t.is_empty()).unwrap_or_else(|| auth::mac(&format!("errors|{}", chrono::Local::now().format("%Y-%m-%d"))));
    if same(&t, &want) { Ok(b) } else { Err(Fail::new(401, "invalid token")) }
}

// ---------- terminal ----------

struct Shell { child: Child, input: ChildStdin, cwd: String, lines: Arc<Mutex<Vec<String>>> }
impl Drop for Shell { fn drop(&mut self) { jobs::end_tree(self.child.id(), 1.0); let _ = self.child.wait(); } }
static SHELLS: Mutex<Option<HashMap<i64, Arc<Mutex<Shell>>>>> = Mutex::new(None);
fn new_shell(cwd: &str) -> Res<Shell> {
    let cmd: Vec<String> = if cfg!(windows) { ["cmd.exe", "/D", "/Q", "/K", "prompt $G 2>&1"].map(String::from).to_vec() } else { ["bash", "-c", "exec bash -i 2>&1"].map(String::from).to_vec() };
    let mut child = jobs::command(&cmd, Some(Path::new(cwd))).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let lines = Arc::new(Mutex::new(Vec::new()));
    let from: [Box<dyn Read + Send>; 2] = [Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
    for f in from {
        let l = lines.clone();
        thread("terminal", move || {
            let mut f = std::io::BufReader::new(f);
            let mut b = vec![];
            while std::io::BufRead::read_until(&mut f, b'\n', &mut b).is_ok_and(|n| n > 0) {
                let mut l = l.lock().unwrap();
                l.push(String::from_utf8_lossy(&b).trim_end_matches(['\r', '\n']).to_string());
                if l.len() > 2000 { l.remove(0); }
                b.clear();
            }
        });
    }
    Ok(Shell { input: child.stdin.take().unwrap(), child, cwd: cwd.into(), lines })
}
fn terminal(r: &Req) -> Answer {
    let (p, b) = (Project::get(r.id("pid")?)?, r.json()?);
    let (command, cwd) = (need(&b, "command")?, b.opt("cwd").unwrap_or(p.s("deploy_path")));
    let s = {
        let mut g = SHELLS.lock().unwrap();
        let m = g.get_or_insert_with(HashMap::new);
        if m.get(&p.id()).is_some_and(|s| s.try_lock().is_ok_and(|mut s| s.child.try_wait().ok().flatten().is_some())) { m.remove(&p.id()); }
        match m.get(&p.id()) { Some(s) => s.clone(), None => { let s = Arc::new(Mutex::new(new_shell(&cwd)?)); m.insert(p.id(), s.clone()); s } }
    };
    let mark = format!("__DL_END_{}__", random_hex(8));
    let lines = {
        let mut s = s.lock().unwrap();
        if s.cwd != cwd { let c = if cfg!(windows) { format!("cd /d \"{cwd}\"\n") } else { format!("cd '{}'\n", cwd.replace('\'', "'\\''")) }; s.input.write_all(c.as_bytes())?; s.cwd = cwd; }
        s.input.write_all(if cfg!(windows) { format!("{command} & echo {mark}\n") } else { format!("{command}; echo \"{mark}\"\n") }.as_bytes())?;
        s.input.flush()?;
        s.lines.clone()
    };
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        let mut l = lines.lock().unwrap();
        if let Some(i) = l.iter().rposition(|x| x.trim_end().ends_with(&mark) && !x.contains(&format!("echo {mark}")) && !x.contains(&format!("echo \"{mark}"))) {
            let rest = l[i].trim_end().strip_suffix(&mark).unwrap_or("").to_string();  // output without a line break at its end
            if rest.is_empty() || rest.trim() == ">" { l.remove(i); } else { l[i] = rest; }
            return Ok(json!({"rc": 0, "output": l.join("\n")}).into());
        }
        drop(l);
        sleep(0.05);
    }
    let l = lines.lock().unwrap();
    Ok(json!({"rc": 0, "output": l.join("\n"), "pending": true}).into())
}
fn terminal_read(r: &Req) -> Answer {
    let id = Project::get(r.id("pid")?)?.id();
    let s = SHELLS.lock().unwrap().as_ref().and_then(|m| m.get(&id).cloned());
    let Some(s) = s else { return Ok(json!({"output": "", "cwd": "", "running": false}).into()) };
    let mut s = s.lock().unwrap();
    let on = s.child.try_wait().ok().flatten().is_none();
    let l = s.lines.lock().unwrap();
    Ok(json!({"output": l[l.len().saturating_sub(500)..].join("\n"), "cwd": s.cwd, "running": on}).into())
}

// ---------- tokens and copies ----------

fn token_new(r: &Req, name: &str, token: &str, provider: &str) -> Res<J> {
    let id = db::main().insert("access_tokens", json!({"name": name, "token": token.trim(), "provider": if provider.is_empty() { "github" } else { provider }, "created_at": stamp()}))?;
    r.audit("token_create", name, "");
    row("access_tokens", id, "Not found").map(|t| token_out(&t))
}
fn token_out(t: &J) -> J { json!({"id": t["id"], "name": t["name"], "provider": t["provider"], "created_at": t["created_at"]}) }
fn token_test(r: &Req) -> Answer {
    let t = row("access_tokens", r.id("tid")?, "Token not found")?.s("token").trim().to_string();
    let no = |e: String| Ok(json!({"ok": false, "login": null, "scopes": [], "error": e}).into());
    if t.is_empty() { return no("Token is empty".into()); }
    match net::github("user", &t) { Ok((u, s)) => Ok(json!({"ok": true, "login": u["login"], "scopes": s.split(',').map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>(), "error": null}).into()), Err(e) => no(e.text()) }
}
/// The database and every project's .env in one zip file.
fn backup(r: &Req) -> Answer {
    let tmp = std::env::temp_dir();
    let (copy, out) = (tmp.join(format!("dockliner-{}.db", random_hex(8))), tmp.join(format!("dockliner-{}.zip", random_hex(8))));
    let made = (|| -> Res<()> {
        dbmove::to_file(&copy)?;
        write_private(&out, b"")?;
        let mut z = zip::ZipWriter::new(fs::OpenOptions::new().write(true).open(&out)?);
        let how = zip::write::SimpleFileOptions::default();
        let full = |e: zip::result::ZipError| Fail::new(500, e.to_string());
        z.start_file("dockliner.db", how).map_err(full)?;
        std::io::copy(&mut fs::File::open(&copy)?, &mut z)?;
        let base = config::projects_dir();
        for e in walkdir::WalkDir::new(&base).into_iter().flatten().filter(|e| e.file_type().is_file() && e.file_name() == ".env") {
            z.start_file(posix(e.path().strip_prefix(&base).unwrap_or(e.path())), how).map_err(full)?;
            std::io::copy(&mut fs::File::open(e.path())?, &mut z)?;
        }
        z.finish().map_err(full)?;
        Ok(())
    })();
    let _ = fs::remove_file(&copy);
    if let Err(e) = made { let _ = fs::remove_file(&out); return Err(e); }
    r.audit("backup", "", "");
    Ok(Resp::download(out, "dockliner-backup.zip", true).head("content-type", "application/zip"))
}
fn browse(r: &Req) -> Answer {
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or("/root".into());
    let p = r.arg("path");
    let base = real(if p.is_empty() { home } else if let Some(x) = p.strip_prefix('~') { format!("{home}{x}") } else { p });
    if !base.exists() { return bad("Path does not exist"); }
    if !base.is_dir() { return bad("Path is not a directory"); }
    let mut items: Vec<J> = fs::read_dir(&base).map_err(|_| Fail::new(403, "Permission denied"))?.flatten().filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.')).map(|e| json!({"name": e.file_name().to_string_lossy(), "path": show(e.path()), "type": "dir"})).collect();
    items.sort_by_key(|i| if cfg!(windows) { i.s("name").to_lowercase() } else { i.s("name") });
    Ok(json!({"current": show(&base), "parent": base.parent().map(show), "items": items}).into())
}

pub fn routes(r: &mut Routes) {
    r.add("POST", "/api/account/password", User, password);
    r.add("GET", "/api/version", User, version);
    r.add("GET", "/api/system/version", User, version);
    r.add("GET", "/api/migration/pending", User, |_| { let o = db::PENDING.read().unwrap().clone(); Ok(json!({"count": o.len(), "ops": o}).into()) });
    r.add("POST", "/api/migration/apply", User, |r| {
        if r.user != "root" { return Err(Fail::new(403, "Only root can apply migrations")); }
        let mut ops = db::PENDING.write().unwrap();
        let n = db::main().run_changes(&ops.iter().map(|o| o.s("sql")).collect::<Vec<_>>())?;
        ops.clear();
        Ok(json!({"applied": n}).into())
    });
    r.add("GET", "/api/system/migrations", User, |_| Ok(json!({"operations": db::main().differences()?}).into()));
    r.add("POST", "/api/system/migrations", User, migrate);
    r.add("GET", "/api/migrations", User, |_| { let o = db::main().differences()?; Ok(json!({"pending": o.len(), "high_risk": o.iter().filter(|x| x["risk"] == "high").count(), "ops": o}).into()) });
    r.add("POST", "/api/migrations/run", User, migrate_some);
    // ---------- health ----------
    r.add("GET", "/api/projects/{pid}/health", User, |r| Ok(match db::main().rows("health_checks", "WHERE project_id = ? ORDER BY id LIMIT 1", &[json!(r.id("pid")?)])?.first() { None => json!({"enabled": false}), Some(h) => json!({"enabled": h["enabled"], "last_status": h["last_status"], "last_check": h["last_check"], "latency_ms": h["last_latency_ms"]}) }.into()));
    r.add("GET", "/api/projects/{pid}/metrics", User, |r| {
        let kind = r.arg_or("metric_type", "cpu_percent");
        let rows = db::main().rows("metrics", "WHERE project_id = ? AND metric_type = ? ORDER BY recorded_at DESC LIMIT 200", &[json!(r.id("pid")?), json!(kind)])?;
        Ok(json!({"metric_type": kind, "points": rows.iter().rev().map(|m| json!({"value": m["value"], "recorded_at": m["recorded_at"]})).collect::<Vec<_>>()}).into())
    });
    r.add("GET", "/api/health-checks", User, |_| Ok(J::Array(checks("ORDER BY id", &[])?).into()));
    r.add("POST", "/api/health-checks", User, |r| {
        let b = r.json()?;
        let mut c = json!({"project_id": need_i(&b, "project_id")?, "enabled": true, "protocol": "http", "host": "localhost", "path": "/", "interval_seconds": 60, "last_status": "unknown", "created_at": stamp()});
        for (k, v) in check_fields(&b)?.as_object().unwrap() { c[k] = v.clone(); }
        Ok(one_check(db::main().insert("health_checks", c)?)?.into())
    });
    r.add("PATCH", "/api/health-checks/{hid}", User, |r| { let id = r.id("hid")?; row("health_checks", id, "Not found")?; let mut c = check_fields(&r.json()?)?; c.as_object_mut().unwrap().remove("project_id"); db::main().update("health_checks", id, c)?; Ok(one_check(id)?.into()) });
    r.add("POST", "/api/health-checks/{hid}/run", User, run_check);
    r.add("POST", "/api/system/poll", User, poll);
    r.add("GET", "/api/webhooks", User, |_| Ok(all("webhooks", "ORDER BY id", &[])?.into()));
    r.add("POST", "/api/webhooks", User, |r| {
        let b = r.json()?;
        let id = db::main().insert("webhooks", json!({"name": need(&b, "name")?, "url": need(&b, "url")?, "events": may(&b, "events", "deploy,health_fail")?, "enabled": b["enabled"].is_null() || b.b("enabled"), "created_at": stamp()}))?;
        Ok(row("webhooks", id, "Not found")?.into())
    });
    r.add("DELETE", "/api/webhooks/{wid}", User, |r| { if db::main().delete("webhooks", r.id("wid")?)? == 0 { return missing("Not found"); } Ok(ok().into()) });
    r.add("POST", "/api/webhooks/{wid}/test", User, |r| Ok(json!({"ok": hook(&row("webhooks", r.id("wid")?, "Not found")?.s("url"), "test", json!({"message": "Hello from DockLiner"}))}).into()));
    r.add("GET", "/api/notifications", User, |r| Ok(all("notifications", if r.arg_b("unread_only", false) { "WHERE `read` = 0 ORDER BY created_at DESC LIMIT 100" } else { "ORDER BY created_at DESC LIMIT 100" }, &[])?.into()));
    r.add("POST", "/api/notifications/read-all", User, |_| { db::main().x("UPDATE notifications SET `read` = 1 WHERE `read` = 0", &[])?; Ok(ok().into()) });
    r.add("POST", "/api/notifications/{nid}/read", User, |r| { db::main().x("UPDATE notifications SET `read` = 1 WHERE id = ?", &[json!(r.id("nid")?)])?; Ok(ok().into()) });
    // ---------- Docker ----------
    r.add("GET", "/api/docker/containers", User, |_| Ok(J::Array(docker::containers()).into()));
    r.add("GET", "/api/docker/images", User, |_| Ok(J::Array(docker::images()).into()));
    r.add("GET", "/api/docker/networks", User, |_| Ok(J::Array(docker::networks()).into()));
    r.add("GET", "/api/docker/volumes", User, |_| Ok(J::Array(docker::volumes()).into()));
    r.add("GET", "/api/docker/stats", User, |_| Ok(J::Array(docker::stats()).into()));
    r.add("GET", "/api/docker/info", User, |_| Ok(json!({"installed": docker::installed(), "running": docker::running(), "version": docker::version()}).into()));
    r.add("GET", "/api/docker/security", User, |_| {
        let c = docker::containers();
        let issues: Vec<J> = c.iter().filter(|c| c["Image"] == "latest").map(|c| json!({"container": c["Names"], "issue": "uses 'latest' tag"})).collect();
        Ok(json!({"containers_checked": c.len(), "score": 100usize.saturating_sub(issues.len() * 10), "issues": issues}).into())
    });
    r.add("POST", "/api/docker/containers/{cid}/stop", User, |r| { let c = r.part("cid"); act(r, "container_stop", &c, &["stop", &c]) });
    r.add("POST", "/api/docker/containers/{cid}/remove", User, remove_container);
    r.add("DELETE", "/api/docker/containers/{cid}", User, remove_container);
    r.add("POST", "/api/docker/images/{iid}/remove", User, remove_image);
    r.add("DELETE", "/api/docker/images/{iid}", User, remove_image);
    r.add("GET", "/api/docker/containers/{cid}/ports", User, |r| Ok(J::Array(docker::ports(&cid(r)?)).into()));
    r.add("GET", "/api/docker/containers/{cid}/logs", User, |r| {
        let t = r.arg_i("tail", 200)?;
        if !(1..=20000).contains(&t) { return Err(wrong("query", "tail", "Input should be between 1 and 20000")); }
        Ok(json!({"logs": docker::logs_of(&cid(r)?, t)}).into())
    });
    r.add("GET", "/api/docker/containers/{cid}/top", User, top);
    for on in [true, false] {
        let f: Handler = if on { |_| { let (c, m) = docker::daemon(true); if c == 0 { Ok(json!({"ok": true, "message": m}).into()) } else { Err(Fail::new(500, m)) } } } else { |_| { let (c, m) = docker::daemon(false); if c == 0 { Ok(json!({"ok": true, "message": m}).into()) } else { Err(Fail::new(500, m)) } } };
        r.add("POST", if on { "/api/docker/start-daemon" } else { "/api/docker/stop-daemon" }, User, f);
    }
    // ---------- terminal, tokens ----------
    r.add("POST", "/api/projects/{pid}/terminal", User, terminal);
    r.add("GET", "/api/projects/{pid}/terminal", User, terminal_read);
    r.add("DELETE", "/api/projects/{pid}/terminal", User, |r| { let id = Project::get(r.id("pid")?)?.id(); let s = SHELLS.lock().unwrap().as_mut().and_then(|m| m.remove(&id)); drop(s); Ok(ok().into()) });
    r.add("GET", "/api/tokens", User, |_| Ok(J::Array(db::main().rows("access_tokens", "ORDER BY id", &[])?.iter().map(token_out).collect()).into()));
    r.add("POST", "/api/tokens", User, |r| {
        let b = r.json()?;
        let (name, token) = (need(&b, "name")?, need(&b, "token")?);
        if token.trim().is_empty() { return bad("Token is required"); }
        Ok(token_new(r, &name, &token, &may(&b, "provider", "github")?)?.into())
    });
    r.add("POST", "/api/tokens/web", User, |r| {
        let f = |k: &str| r.form.get(k).cloned().unwrap_or_default();
        if f("token").trim().is_empty() { return Ok(Resp::go(303, "/settings?token_error=empty#tokens")); }
        token_new(r, &f("name"), &f("token"), &f("provider"))?;
        Ok(Resp::go(303, "/settings?token_ok=1#tokens"))
    });
    r.add("DELETE", "/api/tokens/{tid}", User, |r| { let t = row("access_tokens", r.id("tid")?, "Not found")?; db::main().delete("access_tokens", t.i("id"))?; r.audit("token_delete", &t.s("name"), ""); Ok(ok().into()) });
    r.add("POST", "/api/tokens/{tid}/test", User, token_test);
    // ---------- logs ----------
    r.add("GET", "/api/audit", User, |r| Ok(all("audit_logs", "ORDER BY timestamp DESC LIMIT ?", &[json!(r.arg_i("limit", 200)?.clamp(0, 5000))])?.into()));
    r.add("GET", "/api/logs", User, by_day);
    r.add("DELETE", "/api/logs", User, |r| { db::main().x("DELETE FROM system_logs", &[])?; r.audit("system_logs_clear", "system_logs", ""); Ok(ok().into()) });
    r.add("POST", "/api/error-log", Anyone, |r| {
        if !auth::allow(&format!("jserr:{}", r.ip), 30, 60) { return Err(Fail::new(429, "Too many reports")); }
        let b = r.json()?;
        let level = b.opt("level").unwrap_or("error".into());
        logs::error("js", &cut(&level, 16), &need(&b, "message")?, &may(&b, "stack", "")?, &may(&b, "url", "")?, &r.user, &r.agent())?;
        Ok(ok().into())
    });
    r.add("GET", "/api/error-logs", User, errors);
    r.add("GET", "/api/errors", Anyone, |r| { error_token(r)?; errors(r) });
    r.add("POST", "/api/errors", Anyone, |r| {
        let b = error_token(r)?;
        logs::error(&cut(&b.opt("source").unwrap_or("external".into()), 64), &cut(&b.opt("level").unwrap_or("error".into()), 16), &b.s("message"), &b.s("stack"), &b.s("url"), &b.s("user"), &r.agent())?;
        Ok(ok().into())
    });
    r.add("GET", "/api/overview/dashboard", User, |_| Ok(json!({"projects": db::main().val("SELECT COUNT(*) FROM projects", &[])?, "orphan_downloads": downloads::loose_downloads(false)?.len(), "ips": addresses()}).into()));
    r.add("GET", "/api/overview/docker", User, docker_overview);
    r.add("GET", "/api/overview/jobs", User, |_| { let n = names()?; Ok(json!({"jobs": jobs::active().iter().map(|j| { let mut o = j.public(); o["project"] = json!(j.project.and_then(|p| n.get(&p)).cloned().unwrap_or_default()); o }).collect::<Vec<_>>()}).into()) });
    r.add("POST", "/api/overview/jobs/{id}/stop", User, stop_job);
    r.add("GET", "/api/overview/logs/{kind}", User, log_rows);
    r.add("GET", "/api/overview/log-files", User, |_| Ok(json!({"files": log_files().iter().filter_map(|(n, p)| { let m = p.metadata().ok()?; Some(json!({"name": n, "size": m.len(), "changed_at": m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()})) }).collect::<Vec<_>>()}).into()));
    r.add("GET", "/api/overview/log-files/{name}", User, log_file);
    r.add("GET", "/api/overview/resources/live", User, |_| Ok(monitor::live().into()));
    r.add("GET", "/api/overview/resources/containers", User, |_| Ok(monitor::containers_now().into()));
    r.add("GET", "/api/overview/resources", User, |r| {
        let (range, c) = (r.arg_or("range", "24h"), r.arg("container"));
        let mut o = monitor::history(&range, &c)?;
        if c.is_empty() { o["containers"] = J::Array(monitor::containers(&range)?); }
        Ok(o.into())
    });
    // ---------- system ----------
    r.add("GET", "/api/backup", User, backup);
    r.add("GET", "/api/system/browse", User, browse);
    r.add("GET", "/api/system/config", Admin, |_| Ok(json!({"path": show(real(".env")), "service": upgrade::service()}).into()));
    r.add("POST", "/api/system/config/open", Admin, |r| { auth::confirm(r, &r.json()?)?; r.audit("config_open", ".env", ""); Ok(json!({"content": fs::read_to_string(".env").unwrap_or_else(|_| crate::env_file::refine(""))}).into()) });
    r.add("POST", "/api/system/config", Admin, |r| {
        let b = r.json()?;
        let text = need(&b, "content")?;
        auth::confirm(r, &b)?;
        let wrong = crate::env_file::mistakes(&text);
        if !wrong.is_empty() { return Err(Fail { code: 400, detail: json!(wrong.join("\n")) }); }
        write_private(Path::new(".env"), text.as_bytes()).map_err(|e| Fail::new(500, format!("Could not write .env: {e}")))?; r.audit("config_write", ".env", ""); Ok(json!({"ok": true, "path": show(real(".env"))}).into()) });
}
