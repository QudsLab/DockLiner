//! Where the monitoring numbers live: small tables of integers, apart from the projects and logs.
//!
//! Names (containers, processes, disks, sites) are written once in mon_name and used by number, and
//! percentages are kept as hundredths. That makes a row a few bytes, so a month of detail stays small.
//! With a database server the tables are in the same database; with the local file they are in
//! logs/metrics.db, which can be copied or deleted without touching the projects.
use crate::{db, util::*};
use serde_json::{json, Value as J};
use std::{collections::HashMap, sync::Mutex};

pub const KEEP_DAYS: i64 = 31;
const WEEK: i64 = 7 * 86400;
pub const HOST: &[&str] = &["cpu", "cpu_max", "ram", "ram_max", "disk", "net_in", "net_out", "disk_read", "disk_write", "swap", "load"];
pub const CONTAINER: &[&str] = &["cpu", "cpu_max", "ram", "ram_max", "net_in", "net_out", "disk_read", "disk_write"];
pub const KINDS: &[&str] = &["host", "container", "process", "disk", "check", "site", "visit"];
pub fn columns(kind: &str) -> &'static [&'static str] {
    match kind {
        "host" => HOST, "container" => CONTAINER, "process" => &["pid", "cpu", "ram", "disk_read", "disk_write", "count"], "disk" => &["used", "total"], "check" => &["up", "ms"],
        "site" => &["hits", "e4", "e5", "bad", "ips"], _ => &["hits", "e4", "e5", "bad", "tries", "found", "path", "agent"],
    }
}
/// What tells the rows of one moment apart.
pub fn keys(kind: &str) -> &'static [&'static str] { match kind { "host" => &["ts"], "process" => &["ts", "name_id", "who"], "visit" => &["ts", "name_id", "ip"], _ => &["name_id", "ts"] } }
/// Everything else is bytes, bytes a second, milliseconds or a count.
fn hundredths(kind: &str, c: &str) -> bool { c == "cpu" || c == "cpu_max" || (kind == "host" && ["ram", "ram_max", "disk", "swap", "load"].contains(&c)) }

// ---------- one table a week ----------

/// (kind, week); week -1 is the one table for all the time that versions before 1.0 had. It is only read,
/// and goes when its last row is too old.
static PARTS: Mutex<Option<Vec<(String, i64)>>> = Mutex::new(None);
fn table(kind: &str, week: i64) -> String { if week < 0 { format!("mon_{kind}") } else { format!("mon_{kind}_w{week}") } }
/// "mon_disk_w2960" -> ("disk", 2960)
pub fn part_of(table: &str) -> Option<(String, i64)> {
    let t = table.strip_prefix("mon_")?;
    let (kind, week) = match t.rsplit_once("_w") { Some((k, w)) => (k, w.parse().ok()?), None => (t, -1) };
    KINDS.contains(&kind).then(|| (kind.to_string(), week))
}
/// The statements that make one of these tables.
pub fn ddl(db_kind: &str, name: &str) -> Option<Vec<String>> {
    let (kind, week) = part_of(name)?;
    let base = format!("mon_{kind}");
    let t = db::schema(db_kind, if week < 0 { "old" } else { "weekly" }).into_iter().find(|t| t.s("name") == base)?;
    let all = std::iter::once(t.s("create")).chain(t["indexes"].as_array().unwrap().iter().map(|i| i.as_str().unwrap().to_string()));
    Some(all.map(|q| q.replace(&base, name)).collect())
}
fn known() -> Res<Vec<(String, i64)>> {
    let mut g = PARTS.lock().unwrap();
    if g.is_none() { *g = Some(db::monitor().tables()?.iter().filter_map(|t| part_of(t)).collect()); }
    Ok(g.clone().unwrap())
}
fn need(kind: &str, week: i64) -> Res<()> {
    if known()?.iter().any(|p| p.0 == kind && p.1 == week) { return Ok(()); }
    let (d, name) = (db::monitor(), table(kind, week));
    if !d.tables()?.contains(&name) { d.with(|c| { for q in ddl(d.kind(), &name).unwrap() { c.ddl(&q)?; } Ok(()) })?; }
    PARTS.lock().unwrap().get_or_insert_with(Vec::new).push((kind.into(), week));
    Ok(())
}
/// Everything of one kind between two times, to stand after FROM.
pub fn between(kind: &str, since: i64, until: i64) -> Res<String> {
    let cols: Vec<&str> = keys(kind).iter().chain(columns(kind)).copied().collect();
    let mut parts: Vec<String> = known()?.iter().filter(|p| p.0 == kind && (p.1 < 0 || (p.1 * WEEK <= until && (p.1 + 1) * WEEK > since))).map(|p| {
        let list = cols.iter().map(|c| if p.1 < 0 && kind == "process" && ["who", "pid"].contains(c) { format!("0 AS `{c}`") } else { format!("`{c}`") }).collect::<Vec<_>>().join(", ");
        format!("SELECT {list} FROM {} WHERE ts >= {since} AND ts <= {until}", table(kind, p.1))
    }).collect();
    if parts.is_empty() { parts.push(format!("SELECT {} FROM mon_setting WHERE 1 = 0", cols.iter().map(|c| format!("0 AS `{c}`")).collect::<Vec<_>>().join(", "))); }
    Ok(format!("({}) s", parts.join(" UNION ALL ")))
}
pub const EVER: i64 = 1 << 40;

pub fn q(sql: &str, p: &[J]) -> Res<Vec<J>> { db::monitor().q(sql, p) }
pub fn run(sql: &str, p: &[J]) -> Res<u64> { db::monitor().x(sql, p) }
pub fn val(sql: &str, p: &[J]) -> Res<J> { db::monitor().val(sql, p) }
/// A short number: MySQL gives sums and averages as text.
pub fn num(v: &J) -> J { match v { J::Null => J::Null, J::Number(n) if n.is_i64() => v.clone(), J::Number(n) => json!(round(n.as_f64().unwrap_or(0.0), 2)), J::String(s) => s.parse::<f64>().map(|x| json!(round(x, 2))).unwrap_or(J::Null), _ => v.clone() } }

fn find(kind: &str, name: &str) -> Res<i64> { Ok(val("SELECT id FROM mon_name WHERE kind = ? AND name = ?", &[json!(kind), json!(cut(name, 190))])?.as_i64().unwrap_or(0)) }
fn name_id(kind: &str, name: &str) -> Res<i64> {
    static IDS: Mutex<Option<HashMap<(String, String), i64>>> = Mutex::new(None);
    let (name, mut g) = (cut(name, 190), IDS.lock().unwrap());
    let key = (kind.to_string(), name.clone());
    if let Some(i) = g.get_or_insert_with(HashMap::new).get(&key) { return Ok(*i); }
    let mut id = find(kind, &name)?;
    if id == 0 { id = db::monitor().insert("mon_name", json!({"kind": kind, "name": name}))?; }
    g.as_mut().unwrap().insert(key, id);
    Ok(id)
}
/// Items have `ts`, the columns of that kind and, except for the host, `name`; a process also `who`, a visit `ip`.
pub fn save(kind: &str, items: &[J]) -> Res<()> {
    let cols: Vec<&str> = keys(kind).iter().chain(columns(kind)).copied().collect();
    let ids = items.iter().map(|i| if kind == "host" { Ok(0) } else { name_id(kind, &i.s("name")) }).collect::<Res<Vec<_>>>()?;
    let mut weeks: Vec<i64> = items.iter().map(|i| i.i("ts") / WEEK).collect();
    weeks.sort();
    weeks.dedup();
    for w in weeks {
        need(kind, w)?;
        let sql = format!("REPLACE INTO {} ({}) VALUES ({})", table(kind, w), cols.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", "), vec!["?"; cols.len()].join(", "));
        db::monitor().tx(|con| {
            for (i, id) in items.iter().zip(&ids).filter(|x| x.0.i("ts") / WEEK == w) {
                let p: Vec<J> = cols.iter().map(|c| match &i[*c] {
                    _ if *c == "name_id" => json!(id), J::Null => J::Null, J::String(t) => json!(cut(t, if *c == "ip" { 45 } else { 200 })),
                    _ if hundredths(kind, c) => json!((i.f(c) * 100.0).round() as i64), _ => json!(i.f(c) as i64),
                }).collect();
                con.x(&sql, &p)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}
/// Who a process is: a program, its user, its command and its container, written once.
pub fn who_id(p: &J) -> Res<i64> {
    static IDS: Mutex<Option<HashMap<String, (i64, i64)>>> = Mutex::new(None);
    let part = |k: &str, n| cut(&p.s(k), n);
    let key = blake3::hash([part("name", 190), part("user", 100), part("command", 300), part("container", 190)].join("\0").as_bytes()).to_hex()[..32].to_string();
    let (d, t, mut g) = (db::monitor(), now(), IDS.lock().unwrap());
    let ids = g.get_or_insert_with(HashMap::new);
    if ids.len() > 20000 { ids.clear(); }
    let (id, seen) = match ids.get(&key) { Some(x) => *x, None => match d.one("SELECT id, seen FROM mon_who WHERE wkey = ?", &[json!(key)])? {
        Some(r) => (r.i("id"), r.i("seen")),
        None => (d.insert("mon_who", json!({"wkey": key, "name": part("name", 190), "user": part("user", 100), "command": part("command", 300), "container": part("container", 190), "project": part("project", 190), "seen": t}))?, t),
    } };
    let fresh = t - seen < 86400;
    if !fresh { d.x("UPDATE mon_who SET seen = ? WHERE id = ?", &[json!(t), json!(id)])?; }
    ids.insert(key, (id, if fresh { seen } else { t }));
    Ok(id)
}
fn pick(kind: &str) -> String {
    columns(kind).iter().map(|c| format!("{}(s.`{c}`){} AS `{c}`", if c.ends_with("_max") { "MAX" } else { "AVG" }, if hundredths(kind, c) { " / 100.0" } else { "" })).collect::<Vec<_>>().join(", ")
}
/// Rows of [time, value, ...], one for each `step` seconds.
pub fn series(kind: &str, name: &str, since: i64, until: i64, step: i64) -> Res<Vec<J>> {
    let (mut p, mut more) = (vec![], "");
    if kind != "host" { let id = find(kind, name)?; if id == 0 { return Ok(vec![]); } p.push(json!(id)); more = " WHERE s.name_id = ?"; }
    Ok(q(&format!("SELECT s.ts - s.ts % {step} AS t, {} FROM {}{more} GROUP BY t ORDER BY t", pick(kind), between(kind, since, until)?), &p)?.iter().map(|r| J::Array(r.as_object().unwrap().values().map(num).collect())).collect())
}
pub fn summary(kind: &str, since: i64, order: &str) -> Res<Vec<J>> {
    let rows = q(&format!("SELECT n.name AS name, MAX(s.ts) AS last_seen, {} FROM {} JOIN mon_name n ON n.id = s.name_id GROUP BY n.id, n.name ORDER BY {order} DESC LIMIT 500", pick(kind), between(kind, since, EVER)?), &[])?;
    Ok(rows.into_iter().map(|mut r| { for (k, v) in r.as_object_mut().unwrap() { if k != "name" { *v = num(v); } } r }).collect())
}
/// Weeks that are over for long go as a whole, which costs nothing.
pub fn prune() -> Res<()> {
    let (old, d) = (now() - KEEP_DAYS * 86400, db::monitor());
    for (kind, week) in known()? {
        let t = table(&kind, week);
        let gone = if week < 0 { run(&format!("DELETE FROM {t} WHERE ts < ?"), &[json!(old)])?; val(&format!("SELECT ts FROM {t} LIMIT 1"), &[])?.is_null() } else { (week + 1) * WEEK < old };
        if gone { PARTS.lock().unwrap().get_or_insert_with(Vec::new).retain(|p| *p != (kind.clone(), week)); d.with(|c| c.ddl(&format!("DROP TABLE {t}")))?; }
    }
    run("DELETE FROM mon_who WHERE seen < ?", &[json!(old - 86400)])?;
    run("DELETE FROM mon_alert WHERE ended IS NOT NULL AND at < ?", &[json!(old - 60 * 86400)]).map(|_| ())
}
pub fn get(key: &str) -> J { val("SELECT v FROM mon_setting WHERE k = ?", &[json!(key)]).map(|v| parsed(&v, J::Null)).unwrap_or(J::Null) }
pub fn put(key: &str, v: &J) -> Res<()> { run("REPLACE INTO mon_setting (k, v) VALUES (?, ?)", &[json!(key), json!(v.to_string())]).map(|_| ()) }

/// The history of an older version, which had other tables, moves into the new ones once.
pub fn adopt_old_file() -> Res<()> {
    let f = db::monitor_file();
    if !f.exists() { return Ok(()); }
    let d = db::Db::file(&f)?;
    let have = d.tables()?;
    if !["host", "container"].iter().all(|t| have.iter().any(|h| h == t)) { return Ok(()); }
    for kind in ["host", "container"] {
        for from in (0..).step_by(5000) {
            let part = d.q(&format!("SELECT * FROM {kind} ORDER BY ts LIMIT 5000 OFFSET {from}"), &[])?;
            if part.is_empty() { break; }
            save(kind, &part)?;
        }
    }
    d.with(|c| { c.ddl("DROP TABLE host")?; c.ddl("DROP TABLE container") })
}
