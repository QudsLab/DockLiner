//! The API of the server itself: containers and images, monitoring and alerts, its database and its files.
use crate::{alerts, auth, db::{self, Server}, dbmove, files, images, monitor, owners, push, store, timeline, upgrade, util::*, visits, web::{Who::*, *}};
use serde_json::{json, Value as J};
use std::{collections::HashMap, path::Path};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, Signal, System, UpdateKind};

/// A text that was sent, not longer than `most`.
fn text(b: &J, k: &str, default: Option<&str>, most: usize) -> Res<String> {
    let t = match default { Some(d) => may(b, k, d)?, None => need(b, k)? };
    if t.chars().count() > most { Err(wrong("body", k, &format!("String should have at most {most} characters"))) } else { Ok(t) }
}
fn within(b: &J, k: &str, default: f64, low: f64, high: f64) -> Res<f64> {
    let v = if b.has(k) { b[k].as_f64().ok_or_else(|| wrong("body", k, "Input should be a valid number"))? } else { default };
    if v < low || v > high { Err(wrong("body", k, &format!("Input should be from {low} to {high}"))) } else { Ok(v) }
}
fn asked(r: &Req, k: &str) -> Res<String> { r.query.get(k).cloned().ok_or_else(|| wrong("query", k, "Field required")) }

/// ?from=&to= in seconds, or ?range=. Not more than the month that is kept.
fn period(r: &Req) -> Res<(i64, i64)> {
    let t = now();
    if !r.query.contains_key("from") { return Ok((t - monitor::span(&r.arg_or("range", "24h"))?, t)); }
    let (a, b) = (r.arg_i("from", 0)?.max(t - (store::KEEP_DAYS + 1) * 86400), r.arg_i("to", t)?.min(t));
    if b - a < 60 { return Err(wrong("query", "to", "The period has to be at least a minute")); }
    Ok((a, b))
}

// ---------- processes and ports ----------

fn end_process(r: &Req) -> Answer {
    let b = r.json()?;
    auth::confirm(r, &b)?;
    let pid = r.id("pid")?;
    let mut s = System::new();
    s.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_user(UpdateKind::Never));
    let id = Pid::from_u32(u32::try_from(pid).unwrap_or(u32::MAX));
    let Some(p) = s.process(id) else { return missing("This process has ended already") };
    let name = p.name().to_string_lossy().into_owned();
    if !b.s("name").is_empty() && b.s("name") != name { return missing("This process has ended already"); }  // its number belongs to another one now
    let mut own = vec![Pid::from_u32(std::process::id())];
    while let Some(up) = s.process(*own.last().unwrap()).and_then(|p| p.parent()) { if own.contains(&up) { break; } own.push(up); }
    if own.contains(&id) || pid < 2 || ["systemd", "init", "dockerd", "containerd", "sshd", "system", "wininit.exe", "csrss.exe", "services.exe", "lsass.exe"].contains(&name.to_lowercase().as_str()) { return bad(format!("{name} is needed by the server, so it isn't ended here")); }
    if !if r.arg_b("force", false) { p.kill() } else { p.kill_with(Signal::Term).unwrap_or_else(|| p.kill()) } { return Err(Fail::new(403, "DockLiner may not end this process")); }
    let mut ended = false;
    for _ in 0..50 { s.refresh_processes_specifics(ProcessesToUpdate::Some(&[id]), true, ProcessRefreshKind::nothing()); ended = s.process(id).is_none(); if ended { break; } sleep(0.1); }
    r.audit("process_end", &format!("{name} ({pid})"), "");
    Ok(json!({"ok": true, "ended": ended, "name": name}).into())
}
/// What listens on the network.
fn ports(_: &Req) -> Answer {
    let mut published: HashMap<i64, J> = HashMap::new();
    for c in owners::listed()? { for p in c["ports"].as_array().unwrap() { if p.has("host") { published.insert(p.i("host"), c.clone()); } } }
    let mut out: Vec<J> = vec![];
    for (port, tcp, local, _, process) in monitor::listening()? {
        if !tcp && port >= 32768 { continue; }  // answers to questions this server asked
        let proto = if tcp { "tcp" } else { "udp" };
        if let Some(e) = out.iter_mut().find(|e| e["port"] == port && e["proto"] == proto) { e["local"] = json!(e.b("local") && local); if e.s("process").is_empty() { e["process"] = json!(process); } continue; }
        let c = published.get(&(port as i64));
        out.push(json!({"port": port, "proto": proto, "local": local, "process": process, "container": c.map(|c| c.s("name")).unwrap_or_default(), "project": c.map(|c| c.s("project")).unwrap_or_default()}));
    }
    out.sort_by_key(|p| (p.i("port"), p.s("proto")));
    Ok(json!({"ports": out}).into())
}

// ---------- database ----------

fn connection(b: &J) -> Res<Server> {
    let s = Server { host: text(b, "host", Some("127.0.0.1"), 255)?, port: within(b, "port", 3306.0, 1.0, 65535.0)? as u16, name: text(b, "name", Some("dockliner"), 64)?, user: text(b, "user", Some("dockliner"), 80)?, password: text(b, "password", None, 200)? };
    if s.host.is_empty() || !s.host.chars().all(|c| c.is_ascii_alphanumeric() || ".:_-".contains(c)) { return Err(wrong("body", "host", "This is not a valid address")); }
    for (k, v) in [("name", &s.name), ("user", &s.user), ("password", &s.password)] { if v.is_empty() { return Err(wrong("body", k, "String should have at least 1 character")); } }
    if s.password != s.password.trim() || format!("{}{}{}", s.password, s.name, s.user).chars().any(|c| (c as u32) < 32) { return bad("The password can't start or end with a space"); }
    Ok(s)
}
fn plain(e: Fail) -> Fail { Fail::new(400, dbmove::explain(&e)) }
fn database(_: &Req) -> Answer {
    let (d, tables) = (db::main(), alerts::table_sizes()?);
    let (mut o, sql) = match db::wanted()? {
        Err(s) if d.is_mysql() => (json!({"server": format!("{}:{}", s.host, s.port), "name": s.name, "user": s.user}), "SELECT VERSION()"),
        Ok(p) => (json!({"server": "", "name": show(real(p)), "user": ""}), "SELECT sqlite_version()"),
        Err(_) => (json!({"server": "", "name": "", "user": ""}), "SELECT sqlite_version()"),
    };
    for (k, v) in [("kind", json!(d.kind())), ("version", json!(d.val(sql, &[])?.as_str().unwrap_or("").split(' ').next())), ("log_bytes", json!(alerts::log_bytes(&tables))), ("tables", J::Array(tables)), ("log_limit_gb", alerts::limits()["log_gb"].clone()), ("move", dbmove::status()), ("saved", json!(db::saved().is_some())), ("locked", json!(auth::default_password()))] { o[k] = v; }
    Ok(o.into())
}

// ---------- files ----------

fn done(r: &Req, action: &str, target: &str, result: J) -> Answer { r.audit(&format!("server_file_{action}"), target, ""); Ok(json!({"ok": true, "result": result}).into()) }
fn on_file(r: &Req, f: fn(&Req, &str, &str, &J) -> Answer) -> Answer { let b = r.json()?; let (path, to) = (text(&b, "path", None, 4096)?, text(&b, "to", Some(""), 4096)?); f(r, &path, &to, &b) }
fn download(r: &Req) -> Answer {
    let p = real(files::resolve(&asked(r, "path")?)?);
    let (f, name, gone) = if p.is_dir() { (files::zipped(&p)?, format!("{}.zip", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or("files".into())), true) } else { let f = files::regular(&show(&p))?; std::fs::File::open(&f).map_err(files::plain)?; (f, p.file_name().unwrap().to_string_lossy().into_owned(), false) };
    r.audit("server_file_download", &show(&p), "");
    Ok(Resp::download(f, &name, gone))
}
fn upload(r: &Req) -> Answer {
    let folder = r.form.get("folder").ok_or_else(|| wrong("body", "folder", "Field required"))?;
    if r.files.is_empty() { return Err(wrong("body", "files", "Field required")); }
    let replace = r.form.get("replace").is_some_and(|v| ["1", "true", "on", "yes"].contains(&v.to_lowercase().as_str()));
    let out = r.files.iter().map(|f| files::take_upload(folder, &f.name, replace, &f.path)).collect::<Res<Vec<_>>>()?;
    done(r, "upload", &out.join(", "), json!(out))
}

pub fn routes(r: &mut Routes) {
    r.add("GET", "/api/server/containers", User, |_| Ok(json!({"containers": owners::listed()?}).into()));
    r.add("GET", "/api/server/images", User, |_| Ok(json!({"images": owners::images()?, "pulls": images::pulls()}).into()));
    r.add("GET", "/api/server/images/search", User, |r| Ok(json!({"found": images::search(&asked(r, "q")?)?}).into()));
    r.add("POST", "/api/server/images/pull", User, |r| { let o = images::pull(&text(&r.json()?, "ref", None, 300)?)?; r.audit("image_pull", &o.s("ref"), ""); Ok(o.into()) });
    r.add("GET", "/api/server/images/pulls", User, |_| Ok(json!({"pulls": images::pulls()}).into()));
    r.add("GET", "/api/server/image", User, |r| Ok(images::details(&asked(r, "ref")?)?.into()));
    r.add("GET", "/api/server/image/files", User, |r| Ok(images::files(&asked(r, "ref")?, &r.arg("path"))?.into()));
    r.add("GET", "/api/server/image/file", User, |r| Ok(images::read(&asked(r, "ref")?, &asked(r, "path")?)?.into()));
    // ---------- monitoring ----------
    r.add("GET", "/api/server/now", User, |_| Ok(monitor::right_now().into()));
    r.add("GET", "/api/server/processes", User, |_| { let p = monitor::processes(); Ok(json!({"total": p.len(), "processes": monitor::busiest(&p, &["cpu", "ram", "disk_read", "disk_write"], 40)}).into()) });
    r.add("GET", "/api/server/processes/history", User, |r| Ok(json!({"processes": monitor::top_processes(now() - monitor::span(&r.arg_or("range", "24h"))?.max(360), store::EVER, &r.arg_or("by", "cpu"))?}).into()));
    r.add("POST", "/api/server/processes/{pid}/end", Owner, end_process);
    r.add("GET", "/api/server/ports", User, ports);
    r.add("GET", "/api/server/sites", User, |r| Ok(json!({"sites": alerts::sites(&r.arg_or("range", "24h"))?}).into()));
    r.add("GET", "/api/server/disks/history", User, |r| {
        let span = monitor::span(&r.arg_or("range", "30d"))?;
        let one = |d: J| Ok(json!({"name": d["name"], "points": store::series("disk", &d.s("name"), now() - span, store::EVER, monitor::DISK_EVERY.max(span / 200))?}));
        Ok(json!({"disks": monitor::disks().into_iter().map(one).collect::<Res<Vec<_>>>()?}).into())
    });
    // ---------- timeline and requests ----------
    r.add("GET", "/api/server/timeline", User, |r| { let (a, b) = period(r)?; Ok(timeline::overview(a, b)?.into()) });
    r.add("GET", "/api/server/timeline/at", User, |r| Ok(timeline::at(r.arg_i("ts", now())?, r.arg_i("step", 60)?.clamp(60, 86400), &r.arg_or("by", "cpu"))?.into()));
    r.add("GET", "/api/server/timeline/most", User, |r| { let (a, b) = period(r)?; Ok(json!({"processes": monitor::top_processes(a, b, &r.arg_or("by", "cpu"))?}).into()) });
    r.add("GET", "/api/server/timeline/program", User, |r| { let (a, b) = period(r)?; Ok(timeline::program(&asked(r, "name")?, a, b)?.into()) });
    r.add("GET", "/api/server/requests", User, |r| Ok(visits::report(&r.arg_or("range", "24h"))?.into()));
    r.add("GET", "/api/server/requests/visitor", User, |r| Ok(visits::visitor(&asked(r, "ip")?, &r.arg_or("range", "24h"))?.into()));
    // ---------- alerts ----------
    r.add("GET", "/api/server/alerts", User, |_| Ok(json!({"alerts": alerts::recent()?, "limits": alerts::limits(), "devices": push::devices()?}).into()));
    r.add("GET", "/api/server/alerts/count", User, |_| Ok(json!({"unseen": alerts::unseen()?}).into()));
    r.add("POST", "/api/server/alerts/seen", User, |_| { store::run("UPDATE mon_alert SET seen = 1 WHERE seen = 0", &[])?; Ok(ok().into()) });
    r.add("POST", "/api/server/alerts/limits", Admin, |r| {
        let b = r.json()?;
        let on = |k: &str| !b.has(k) || b.b(k);
        store::put("alerts", &json!({"log_gb": within(&b, "log_gb", 1.0, 0.01, 10000.0)?, "disk_percent": within(&b, "disk_percent", 90.0, 10.0, 99.0)? as i64, "ram_percent": within(&b, "ram_percent", 95.0, 10.0, 100.0)? as i64, "sites": on("sites"), "containers": on("containers"), "logins": on("logins"), "bots": on("bots")}))?;
        r.audit("alert_limits", "", "");
        thread("check logs", || { let _ = alerts::check_logs(); });
        Ok(ok().into())
    });
    r.add("GET", "/api/server/push/key", User, |_| Ok(json!({"key": push::public_key()?}).into()));
    r.add("POST", "/api/server/push/subscribe", User, |r| { let b = r.json()?; push::subscribe(&r.user, &text(&b, "endpoint", None, 2000)?, &text(&b, "p256dh", Some(""), 200)?, &text(&b, "auth", Some(""), 100)?, &r.agent())?; Ok(ok().into()) });
    r.add("POST", "/api/server/push/unsubscribe", User, |r| { push::unsubscribe(&text(&r.json()?, "endpoint", None, 2000)?)?; Ok(ok().into()) });
    r.add("POST", "/api/server/push/test", User, |_| Ok(push::send("DockLiner alerts work", "You will get a message like this when something needs you.", "/alerts", "test").into()));
    // ---------- database ----------
    r.add("GET", "/api/server/database", User, database);
    r.add("POST", "/api/server/database/test", Owner, |r| {
        let b = r.json()?;
        let (s, admin) = (connection(&b)?, text(&b, "admin", Some(""), 80)?);
        if !admin.is_empty() { dbmove::create(&s, &admin, &text(&b, "admin_password", Some(""), 200)?)?; }
        let mut o = dbmove::check(&s).map_err(|e| Fail::new(400, format!("The user {} can't use this database. {}", s.user, dbmove::explain(&e))))?;
        o["ok"] = json!(true);
        Ok(o.into())
    });
    r.add("POST", "/api/server/database/login", Admin, |r| {
        auth::confirm(r, &r.json()?)?;
        r.audit("database_login_shown", "", "");
        Ok(match db::saved() { None => json!({"saved": false}), Some(s) => json!({"saved": true, "host": s.host, "port": s.port, "name": s.name, "user": s.user, "password": s.password}) }.into())
    });
    r.add("POST", "/api/server/database/login/save", Owner, |r| {
        let b = r.json()?;
        auth::confirm(r, &b)?;
        let s = connection(&b)?;
        let used = db::main().is_mysql();
        if used {
            // A login that doesn't work would keep DockLiner from starting.
            let there = dbmove::check(&s).map_err(plain)?;
            if there.i("rows") == 0 { return bad("This login works, but that database holds nothing of DockLiner, so it is not used."); }
        }
        dbmove::save_login(&s)?;
        r.audit("database_login", &format!("{}:{}/{}", s.host, s.port, s.name), "");
        if used { thread("restart", || { sleep(1.0); if let Err(e) = upgrade::restart() { eprintln!("[DockLiner] {e}"); } }); }
        Ok(json!({"ok": true, "restart": used}).into())
    });
    r.add("POST", "/api/server/database/move", Owner, |r| {
        let b = r.json()?;
        auth::confirm(r, &b)?;
        if db::main().is_mysql() { return conflict("DockLiner uses a database server already"); }
        let s = connection(&b)?;
        let there = dbmove::check(&s).map_err(plain)?;
        if there.i("rows") > 0 && !b.b("replace") { return conflict(format!("That database already holds {} rows of DockLiner", there.i("rows"))); }
        r.audit("database_move", &format!("mysql {}:{}/{}", s.host, s.port, s.name), "");
        dbmove::start(s, b.b("replace"), || { sleep(1.5); if let Err(e) = upgrade::restart() { eprintln!("[DockLiner] {e}"); } })?;  // the page asks for the state once more
        Ok(ok().into())
    });
    r.add("GET", "/api/server/database/move", User, |_| Ok(dbmove::status().into()));
    r.add("POST", "/api/server/database/clean", Admin, |r| {
        let days = need_i(&r.json()?, "days")?;
        if !(1..=3650).contains(&days) { return Err(wrong("body", "days", "Input should be from 1 to 3650")); }
        let gone = alerts::clean_logs(days)?;
        r.audit("logs_clean", &format!("older than {days} days"), &gone.to_string());
        alerts::check_logs()?;
        Ok(json!({"deleted": gone.as_object().unwrap().values().filter_map(|v| v.as_i64()).sum::<i64>(), "tables": gone}).into())
    });
    r.add("GET", "/api/server/database/copy", Owner, |r| {
        let f = std::env::temp_dir().join(format!("dockliner-{}.db", random_hex(8)));
        dbmove::to_file(Path::new(&f))?;
        r.audit("database_copy", "", "");
        Ok(Resp::download(f, &format!("dockliner-{}.db", chrono::Local::now().format("%Y-%m-%d")), true))
    });
    // ---------- files ----------
    r.add("GET", "/api/server/files", Owner, |r| { let mut o = files::listing(&r.arg("path"))?; o["places"] = J::Array(files::places()); Ok(o.into()) });
    r.add("GET", "/api/server/files/read", Owner, |r| Ok(files::read(&asked(r, "path")?)?.into()));
    r.add("GET", "/api/server/files/size", Owner, |r| Ok(files::size_of(&asked(r, "path")?)?.into()));
    r.add("GET", "/api/server/files/trash", Owner, |_| Ok(json!({"items": files::trash()}).into()));
    r.add("GET", "/api/server/files/download", Owner, download);
    r.add("POST", "/api/server/files/upload", Owner, upload);
    r.add("POST", "/api/server/files/write", Owner, |r| on_file(r, |r, p, _, b| done(r, if b.b("new") { "create" } else { "edit" }, p, files::write(p, &may(b, "text", "")?, &may(b, "version", "")?, b.b("new"))?)));
    r.add("POST", "/api/server/files/folder", Owner, |r| on_file(r, |r, p, to, _| done(r, "folder", &format!("{p} {to}"), json!(files::make_folder(p, to)?))));
    r.add("POST", "/api/server/files/rename", Owner, |r| on_file(r, |r, p, to, _| done(r, "move", &format!("{p} -> {to}"), json!(files::rename(p, to)?))));
    r.add("POST", "/api/server/files/copy", Owner, |r| on_file(r, |r, p, to, _| done(r, "copy", &format!("{p} -> {to}"), json!(files::copy(p, to)?))));
    r.add("POST", "/api/server/files/chmod", Owner, |r| on_file(r, |r, p, to, _| { files::chmod(p, to)?; done(r, "chmod", &format!("{p} {to}"), J::Null) }));
    r.add("POST", "/api/server/files/delete", Owner, |r| on_file(r, |r, p, _, b| { files::remove(p, b.b("forever"))?; done(r, if b.b("forever") { "delete" } else { "trash" }, p, J::Null) }));
    r.add("POST", "/api/server/files/trash/restore", Owner, |r| on_file(r, |r, p, _, _| done(r, "restore", p, json!(files::restore(p)?))));
    r.add("POST", "/api/server/files/trash/erase", Owner, |r| on_file(r, |r, p, _, _| { files::erase(p)?; done(r, "erase", p, J::Null) }));
}
