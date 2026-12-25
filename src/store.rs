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
pub const HOST: &[&str] = &["cpu", "cpu_max", "ram", "ram_max", "disk", "net_in", "net_out", "disk_read", "disk_write", "swap", "load"];
pub const CONTAINER: &[&str] = &["cpu", "cpu_max", "ram", "ram_max", "net_in", "net_out", "disk_read", "disk_write"];
pub const KINDS: &[&str] = &["host", "container", "process", "disk", "check"];
pub fn columns(kind: &str) -> &'static [&'static str] {
    match kind { "host" => HOST, "container" => CONTAINER, "process" => &["cpu", "ram", "disk_read", "disk_write", "count"], "disk" => &["used", "total"], _ => &["up", "ms"] }
}
/// Everything else is bytes, bytes a second, milliseconds or a count.
fn hundredths(kind: &str, c: &str) -> bool { c == "cpu" || c == "cpu_max" || (kind == "host" && ["ram", "ram_max", "disk", "swap", "load"].contains(&c)) }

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
/// Items have `ts`, the columns of that kind and, except for the host, `name`.
pub fn save(kind: &str, items: &[J]) -> Res<()> {
    if items.is_empty() { return Ok(()); }
    let cols = columns(kind);
    let ids = items.iter().map(|i| if kind == "host" { Ok(0) } else { name_id(kind, &i.s("name")) }).collect::<Res<Vec<_>>>()?;
    let first = if kind == "host" { "" } else { "name_id, " };
    let sql = format!("REPLACE INTO mon_{kind} ({first}ts, {}) VALUES ({}?{})", cols.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", "), if kind == "host" { "" } else { "?, " }, ", ?".repeat(cols.len()));
    db::monitor().tx(|con| {
        for (i, id) in items.iter().zip(&ids) {
            let mut p = if kind == "host" { vec![] } else { vec![json!(id)] };
            p.push(json!(i.i("ts")));
            p.extend(cols.iter().map(|c| if i.has(c) { json!(if hundredths(kind, c) { (i.f(c) * 100.0).round() as i64 } else { i.f(c) as i64 }) } else { J::Null }));
            con.x(&sql, &p)?;
        }
        Ok(())
    })
}
fn pick(kind: &str) -> String {
    columns(kind).iter().map(|c| format!("{}(s.`{c}`){} AS `{c}`", if c.ends_with("_max") { "MAX" } else { "AVG" }, if hundredths(kind, c) { " / 100.0" } else { "" })).collect::<Vec<_>>().join(", ")
}
/// Rows of [time, value, ...], one for each `step` seconds.
pub fn series(kind: &str, name: &str, since: i64, step: i64) -> Res<Vec<J>> {
    let (mut p, mut more) = (vec![json!(since)], "");
    if kind != "host" { let id = find(kind, name)?; if id == 0 { return Ok(vec![]); } p.push(json!(id)); more = " AND s.name_id = ?"; }
    Ok(q(&format!("SELECT s.ts - s.ts % {step} AS t, {} FROM mon_{kind} s WHERE s.ts >= ?{more} GROUP BY t ORDER BY t", pick(kind)), &p)?.iter().map(|r| J::Array(r.as_object().unwrap().values().map(num).collect())).collect())
}
pub fn summary(kind: &str, since: i64, order: &str) -> Res<Vec<J>> {
    let rows = q(&format!("SELECT n.name AS name, MAX(s.ts) AS last_seen, {} FROM mon_{kind} s JOIN mon_name n ON n.id = s.name_id WHERE s.ts >= ? GROUP BY n.id, n.name ORDER BY {order} DESC LIMIT 500", pick(kind)), &[json!(since)])?;
    Ok(rows.into_iter().map(|mut r| { for (k, v) in r.as_object_mut().unwrap() { if k != "name" { *v = num(v); } } r }).collect())
}
pub fn prune() -> Res<()> {
    let old = now() - KEEP_DAYS * 86400;
    for k in KINDS { run(&format!("DELETE FROM mon_{k} WHERE ts < ?"), &[json!(old)])?; }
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
