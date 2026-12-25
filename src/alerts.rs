//! Watches what an owner wants to hear about, and tells them once: when it begins and when it is over.
use crate::{db, jobs, logs, monitor, owners, push, store, util::*, visits};
use serde_json::{json, Value as J};
use std::{collections::{HashMap, HashSet}, io::{ErrorKind, Read, Write}, net::{SocketAddr, TcpStream}, time::{Duration, Instant}};

const LOGS: [&str; 8] = ["operation_logs", "operation_texts", "system_logs", "audit_logs", "error_logs", "notifications", "metrics", "deployments"];

pub fn limits() -> J {
    let mut l = json!({"log_gb": 1.0, "disk_percent": 90, "ram_percent": 95, "sites": true, "containers": true, "logins": true, "bots": true});
    for (k, v) in store::get("alerts").as_object().into_iter().flatten() { l[k] = v.clone(); }
    l
}

// ---------- alerts ----------

/// Nothing happens when this is already known.
fn begin(key: &str, level: &str, title: &str, body: &str, url: &str) -> Res<()> {
    let key = cut(key, 190);
    if !store::val("SELECT id FROM mon_alert WHERE akey = ? AND ended IS NULL", &[json!(key)])?.is_null() { return Ok(()); }
    db::monitor().insert("mon_alert", json!({"akey": key, "level": level, "title": cut(title, 300), "body": body, "at": now(), "seen": 0}))?;
    push::send(title, body, url, &cut(&key, 60));
    Ok(())
}
fn end(key: &str, title: &str) -> Res<()> {
    let n = store::run("UPDATE mon_alert SET ended = ? WHERE akey = ? AND ended IS NULL", &[json!(now()), json!(cut(key, 190))])?;
    if n > 0 && !title.is_empty() { push::send(title, "", "/alerts", &cut(key, 60)); }
    Ok(())
}
pub fn recent() -> Res<Vec<J>> { store::q("SELECT id, akey AS `key`, level, title, body, at, ended, seen FROM mon_alert ORDER BY (ended IS NULL) DESC, id DESC LIMIT 100", &[]) }
pub fn unseen() -> Res<J> { store::val("SELECT COUNT(*) FROM mon_alert WHERE seen = 0", &[]) }

// ---------- size of the database ----------

/// [{name, rows, bytes, kind, database}], the largest first. kind: log, monitor or data.
pub fn table_sizes() -> Res<Vec<J>> {
    let (d, mut out) = (db::main(), vec![]);
    let kind = |n: &str| if n.starts_with("mon_") { "monitor" } else if LOGS.contains(&n) { "log" } else { "data" };
    if d.is_mysql() {
        d.with(|c| {
            let _ = c.ddl("SET SESSION information_schema_stats_expiry = 0");  // MariaDB always answers with fresh numbers
            let here = c.q("SELECT DATABASE() AS d", &[])?[0].s("d");
            let logs = regex::Regex::new(r"(?i)(^|_)logs?($|_)").unwrap();
            for r in c.q("SELECT table_schema AS s, table_name AS n, table_rows AS r, data_length + index_length AS b FROM information_schema.tables WHERE table_type = 'BASE TABLE' AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys')", &[])? {
                let n = r.s("n");
                // Logs other apps keep, when this user may see them, count too.
                if r.s("s") == here || logs.is_match(&n) { out.push(json!({"name": n, "rows": r.i("r"), "bytes": r.i("b"), "kind": if r.s("s") == here { kind(&n) } else { "log" }, "database": r["s"]})); }
            }
            Ok(())
        })?;
    } else {
        for t in db::schema("sqlite", "app") {
            let n = t.s("name");
            // The length of the text is close enough for a log.
            let long = t["columns"].as_array().unwrap().iter().map(|c| format!("COALESCE(LENGTH(`{}`), 0)", c[0].as_str().unwrap())).collect::<Vec<_>>().join(" + ");
            if let Ok(Some(r)) = d.one(&format!("SELECT COUNT(*) AS r, COALESCE(SUM({long}), 0) AS b FROM {n}"), &[]) { out.push(json!({"name": n, "rows": r.i("r"), "bytes": r.i("b") + 12 * r.i("r"), "kind": kind(&n), "database": ""})); }
        }
        let f = db::monitor_file();  // and what SQLite has not yet written into the file itself
        let total: i64 = [f.clone(), f.with_file_name("metrics.db-wal")].iter().filter_map(|p| p.metadata().ok()).map(|m| m.len() as i64).sum();
        let counts = db::monitor().tables()?.into_iter().map(|n| { let c = store::val(&format!("SELECT COUNT(*) FROM {n}"), &[])?.as_i64().unwrap_or(0); Ok((n, c)) }).collect::<Res<Vec<_>>>()?;
        let every = counts.iter().map(|c| c.1).sum::<i64>().max(1);
        out.extend(counts.iter().map(|(n, c)| json!({"name": n, "rows": c, "bytes": total * c / every, "kind": "monitor", "database": ""})));
    }
    // The weeks of one kind are one line.
    let mut all: Vec<J> = vec![];
    for t in out {
        let n = store::part_of(&t.s("name")).map(|p| format!("mon_{}", p.0)).unwrap_or(t.s("name"));
        match all.iter_mut().find(|a| a["name"] == n.as_str() && a["database"] == t["database"]) {
            Some(a) => for k in ["rows", "bytes"] { a[k] = json!(a.i(k) + t.i(k)); a["parts"] = json!(a.i("parts") + (k == "rows") as i64); },
            None => { let mut t = t; t["name"] = json!(n); t["parts"] = json!(1); all.push(t); }
        }
    }
    all.sort_by_key(|t| -t.i("bytes"));
    Ok(all)
}
pub fn log_bytes(tables: &[J]) -> i64 { tables.iter().filter(|t| t["kind"] != "data").map(|t| t.i("bytes")).sum() }

/// Delete log rows older than so many days. The last build, deploy and update of a project stay: its state is read from them.
pub fn clean_logs(days: i64) -> Res<J> {
    let (d, before, mut gone) = (db::main(), json!(stamp_ago(days * 86400)), json!({}));
    let last: Vec<J> = d.q("SELECT MAX(id) AS id FROM operation_logs GROUP BY project_id, op_type", &[])?.into_iter().map(|r| r["id"].clone()).collect();
    let mut keep = HashSet::new();
    for id in &last { if let Some(k) = d.val("SELECT op_key FROM operation_logs WHERE id = ?", &[id.clone()])?.as_str() { keep.insert(k.to_string()); } }
    for (t, at) in [("operation_logs", "created_at"), ("system_logs", "created_at"), ("audit_logs", "timestamp"), ("error_logs", "created_at"), ("notifications", "created_at"), ("metrics", "recorded_at")] {
        let (mut sql, mut p) = (format!("DELETE FROM {t} WHERE {at} < ?"), vec![before.clone()]);
        if t == "operation_logs" {
            let marks = |n: usize| vec!["?"; n].join(",");
            if !last.is_empty() { sql += &format!(" AND id NOT IN ({})", marks(last.len())); p.extend(last.iter().cloned()); }
            if !keep.is_empty() { sql += &format!(" AND (op_key IS NULL OR op_key NOT IN ({}))", marks(keep.len())); p.extend(keep.iter().map(|k| json!(k))); }
        }
        gone[t] = json!(d.x(&sql, &p)?);
    }
    let (mut sql, mut p) = ("DELETE FROM operation_texts WHERE last_at < ?".to_string(), vec![before.clone()]);
    if !keep.is_empty() { sql += &format!(" AND op_key NOT IN ({})", vec!["?"; keep.len()].join(",")); p.extend(keep.iter().map(|k| json!(k))); }
    gone["operation_texts"] = json!(d.x(&sql, &p)?);
    // Give the space back.
    if !d.is_mysql() { let _ = d.with(|c| c.ddl("VACUUM")); } else { for (t, n) in gone.as_object().unwrap() { if *n != 0 { let _ = d.q(&format!("OPTIMIZE TABLE {t}"), &[]); } } }
    Ok(gone)
}

// ---------- sites ----------

/// Does something answer on this port of the server? A web app that answers 5xx counts as down.
fn look(port: u16) -> (bool, i64, String) {
    let (at, to) = (Instant::now(), SocketAddr::from(([127, 0, 0, 1], port)));
    let eight = Duration::from_secs(8);
    let r = TcpStream::connect_timeout(&to, eight).and_then(|mut s| {
        s.set_read_timeout(Some(eight))?;
        write!(s, "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: DockLiner-check\r\nAccept: */*\r\nConnection: close\r\n\r\n")?;
        let mut b = vec![];
        while b.len() < 13 { let mut p = [0; 64]; let n = s.read(&mut p)?; if n == 0 { break; } b.extend_from_slice(&p[..n]); }
        Ok(b)
    });
    let ms = at.elapsed().as_millis() as i64;
    match r {
        Ok(b) => match std::str::from_utf8(&b[..b.len().min(13)]).ok().and_then(|t| t.strip_prefix("HTTP/")).and_then(|t| t.split(' ').nth(1)?.trim().parse::<u16>().ok()) { Some(c) if c >= 500 => (false, ms, format!("answers {c}")), _ => (true, ms, String::new()) },
        // Not a web server: an open port that isn't web is fine.
        Err(e) if [ErrorKind::TimedOut, ErrorKind::WouldBlock].contains(&e.kind()) && at.elapsed() >= eight => (false, ms, "takes longer than 8 seconds".into()),
        Err(_) => if TcpStream::connect_timeout(&to, Duration::from_secs(3)).is_ok() { (true, ms, String::new()) } else { (false, ms, "does not answer".into()) },
    }
}
#[derive(Default)]
struct Seen { failing: HashMap<String, u32>, running: HashMap<String, bool>, high_ram: u32 }

fn check_sites(seen: &mut Seen, found: &[J], tell: bool) -> Res<()> {
    let mut sites: Vec<(String, String, u16)> = vec![];
    for c in found.iter().filter(|c| !c.s("project").is_empty() && c["state"] == "running") { for p in c["ports"].as_array().unwrap() { if p.has("host") && p["proto"] == "tcp" {
        let n = format!("{}:{}", c.s("project"), p.i("host"));
        if !sites.iter().any(|s| s.0 == n) { sites.push((n, c.s("project"), p.i("host") as u16)); }
    } } }
    if sites.is_empty() { return Ok(()); }
    let mut answers = vec![];
    for part in sites.chunks(6) { std::thread::scope(|s| { let t: Vec<_> = part.iter().map(|x| s.spawn(|| look(x.2))).collect(); answers.extend(t.into_iter().map(|t| t.join().unwrap_or((true, 0, String::new())))); }); }
    let ts = now() / 60 * 60;
    store::save("check", &sites.iter().zip(&answers).map(|(s, a)| json!({"name": s.0, "ts": ts, "up": a.0 as i64, "ms": a.1})).collect::<Vec<_>>())?;
    let busy: HashSet<i64> = jobs::active().iter().filter_map(|j| j.project).collect();
    for ((name, project, port), (up, _, why)) in sites.iter().zip(&answers) {
        if *up { if seen.failing.remove(name).unwrap_or(0) >= 3 { end(&format!("site:{name}"), &format!("{project} answers again"))?; } continue; }
        let n = seen.failing.entry(name.clone()).or_default();
        if !busy.is_empty() && busy.iter().any(|b| found.iter().any(|c| c.i("project_id") == *b && c["project"] == project.as_str())) { continue; }
        *n += 1;
        if *n == 3 && tell { begin(&format!("site:{name}"), "bad", &format!("{project} is down"), &format!("Port {port} {why} (3 checks in 3 minutes)."), "/alerts")?; }
    }
    for r in store::q("SELECT akey FROM mon_alert WHERE ended IS NULL AND akey LIKE 'site:%'", &[])? { let k = r.s("akey"); if !seen.failing.contains_key(&k[5..]) { end(&k, "")?; } }  // answers again, or stopped on purpose
    Ok(())
}
fn check_containers(seen: &mut Seen, found: &[J], tell: bool) -> Res<()> {
    for c in found.iter().filter(|c| !c.s("project").is_empty()) {
        let (name, status) = (c.s("name"), c.s("status"));
        let (on, key) = (c["state"] == "running", format!("container:{name}"));
        let code = status.strip_prefix("Exited (").and_then(|x| x.split(')').next()).unwrap_or("0");
        let crashed = c["state"] == "restarting" || !["0", "137", "143"].contains(&code);
        let before = seen.running.get(&name).copied().unwrap_or(false);
        if on { end(&key, "")?; } else if crashed && before && tell { begin(&key, "bad", &format!("{name} crashed"), &format!("Project {}: {status}. Its log is under Logs, App logs.", c.s("project")), "/logs")?; }
        seen.running.insert(name, on || (crashed && before));
    }
    Ok(())
}
fn check_server(seen: &mut Seen, lim: &J) -> Res<()> {
    let most = lim.f("disk_percent");
    for d in monitor::disks() {
        let (n, p) = (d.s("name"), d.f("percent"));
        let key = format!("disk:{n}");
        if p >= most { begin(&key, "bad", &format!("Disk {n} is {p:.0}% full"), &format!("{:.1} GB left.", (d.f("total") - d.f("used")) / 1073741824.0), "/alerts")?; } else if p < most - 2.0 { end(&key, "")?; }
    }
    let (ram, most) = (monitor::memory().2, lim.f("ram_percent"));
    seen.high_ram = if ram >= most { seen.high_ram + 1 } else { 0 };
    if seen.high_ram >= 5 {
        let mut top = monitor::grouped(&monitor::processes());
        top.sort_by_key(|p| -p.i("ram"));
        begin("ram", "bad", &format!("Memory is {ram:.0}% full"), &format!("Most used by {}.", top.iter().take(3).map(|p| p.s("name")).collect::<Vec<_>>().join(", ")), "/alerts")?;
    } else if ram < most - 5.0 { end("ram", "")?; }
    Ok(())
}
pub fn check_logs() -> Res<()> {
    let (limit, size) = (limits().f("log_gb"), log_bytes(&table_sizes()?) as f64 / 1073741824.0);
    if size > limit { begin("logs", "warn", &format!("Logs in the database are over {limit} GB"), &format!("They take {size:.2} GB. Old ones can be deleted under Settings, Database."), "/settings/database") }
    else if size < limit * 0.95 { end("logs", "") } else { Ok(()) }
}
fn check_logins() -> Res<()> {
    let n = db::main().val("SELECT COUNT(*) FROM audit_logs WHERE action IN ('login_failed','login_denied') AND timestamp >= ?", &[json!(stamp_ago(600))])?.as_i64().unwrap_or(0);
    if n >= 10 { begin("logins", "warn", &format!("{n} failed logins to DockLiner in 10 minutes"), "Someone may be guessing the password.", "/logs") } else if n == 0 { end("logins", "") } else { Ok(()) }
}
fn check_bots() -> Res<()> { match visits::attack()? { Some((title, body)) => begin("bots", "bad", &title, &body, "/requests"), None => end("bots", "The bot attack is over") } }
pub fn start() {
    thread("alerts", || {
        let (mut seen, mut turn) = (Seen::default(), 0u32);
        sleep(20.0);
        loop {
            let lim = limits();
            // One that fails doesn't keep the others from looking.
            if let Ok(found) = owners::listed() { let _ = check_sites(&mut seen, &found, lim.b("sites")); let _ = check_containers(&mut seen, &found, lim.b("containers")); }
            let _ = check_server(&mut seen, &lim);
            if lim.b("logins") { let _ = check_logins(); }
            if lim.b("bots") { let _ = check_bots(); }
            if turn % 30 == 0 { if let Err(e) = check_logs() { logs::system("system", "error", "the size of the logs can't be read", &e.text(), None); } }
            turn += 1;
            sleep(60.0);
        }
    });
}
/// How often each app answered in a period, and how fast.
pub fn sites(range: &str) -> Res<Vec<J>> {
    let from = store::between("check", now() - monitor::span(range)?, store::EVER)?;
    store::q(&format!("SELECT s.name_id AS nid, n.name AS name, AVG(s.up) * 100.0 AS up, AVG(CASE WHEN s.up = 1 THEN s.ms END) AS ms, MAX(s.ms) AS worst, MAX(s.ts) AS last, COUNT(*) AS looks FROM {from} JOIN mon_name n ON n.id = s.name_id GROUP BY s.name_id, n.name ORDER BY n.name"), &[])?.iter().map(|r| {
        let up = store::val(&format!("SELECT s.up FROM {} WHERE s.name_id = ?", store::between("check", r.i("last"), r.i("last"))?), &[r["nid"].clone()])?;
        let n = r.s("name");
        let (project, port) = n.rsplit_once(':').unwrap_or((&n, "0"));
        Ok(json!({"project": project, "port": port.parse::<i64>().unwrap_or(0), "up": round(r.f("up"), 2), "ms": r.has("ms").then(|| r.f("ms").round() as i64), "ms_max": r["worst"], "last": r["last"], "now": up == 1, "looks": r["looks"]}))
    }).collect()
}
