//! What happened at any moment of the last month: the load, the programs behind it, and what was done then.
use crate::{db, jobs::FINAL, monitor, store::{self, between, num}, util::*};
use serde_json::{json, Value as J};

const POINTS: i64 = 360;
/// Name, user, command and container of a process next to its numbers.
const WHO: &str = "JOIN mon_name n ON n.id = s.name_id LEFT JOIN mon_who w ON w.id = s.who";

fn seconds(v: &J) -> i64 { let t = v.as_str().unwrap_or(""); ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"].iter().find_map(|f| chrono::NaiveDateTime::parse_from_str(t, f).ok()).map(|t| t.and_utc().timestamp()).unwrap_or(0) }
fn utc(ts: i64) -> String { chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default().format("%Y-%m-%d %H:%M:%S").to_string() }

/// What a person would remember: deploys, alerts and ended processes, newest first.
fn events(from: i64, to: i64) -> Res<Vec<J>> {
    let d = db::main();
    let (a, b) = (json!(utc(from)), json!(utc(to)));
    let mut out: Vec<J> = d.q(&format!("SELECT o.created_at AS at, o.op_type AS what, o.status AS status, p.name AS project FROM operation_logs o LEFT JOIN projects p ON p.id = o.project_id WHERE o.status IN {FINAL} AND o.created_at >= ? AND o.created_at <= ? ORDER BY o.id DESC LIMIT 100"), &[a.clone(), b.clone()])?.iter()
        .map(|r| json!({"at": seconds(&r["at"]), "kind": "work", "bad": r["status"] == "error", "text": format!("{} of {}: {}", r.s("what"), r.opt("project").unwrap_or("a deleted project".into()), r.s("status"))})).collect();
    out.extend(d.q("SELECT timestamp AS at, action, target FROM audit_logs WHERE action IN ('process_end', 'database_move', 'update_start', 'docker_stop', 'docker_start') AND timestamp >= ? AND timestamp <= ? ORDER BY id DESC LIMIT 50", &[a, b])?.iter()
        .map(|r| json!({"at": seconds(&r["at"]), "kind": "action", "bad": false, "text": format!("{} {}", r.s("action").replace('_', " "), r.s("target")).trim()})));
    out.extend(store::q("SELECT at, level, title, body FROM mon_alert WHERE at >= ? AND at <= ? ORDER BY id DESC LIMIT 100", &[json!(from), json!(to)])?.iter().map(|r| json!({"at": r["at"], "kind": "alert", "bad": r["level"] == "bad", "text": format!("{}. {}", r.s("title"), r.s("body"))})));
    out.sort_by_key(|e| -e.i("at"));
    Ok(out)
}
pub fn overview(from: i64, to: i64) -> Res<J> {
    let step = ((to - from) / POINTS).max(60) / 60 * 60;
    let points = store::series("host", "", from, to, step)?;
    let cols: Vec<&str> = std::iter::once("ts").chain(store::HOST.iter().copied()).collect();
    Ok(json!({"from": from, "to": to, "step": step, "columns": cols, "points": points, "events": events(from, to)?, "recorded_since": store::val(&format!("SELECT MIN(s.ts) FROM {}", between("host", 0, store::EVER)?), &[])?, "keep_days": store::KEEP_DAYS}))
}
/// The moment written down that is nearest to `ts`, not further than `most` seconds.
fn nearest(kind: &str, ts: i64, most: i64) -> Res<Option<i64>> { Ok(store::val(&format!("SELECT s.ts FROM {} ORDER BY ABS(s.ts - {ts}) LIMIT 1", between(kind, ts - most, ts + most)?), &[])?.as_i64()) }

/// Everything about one moment. When a point of the chart stands for more than a minute, the busiest minute in it is taken.
pub fn at(ts: i64, step: i64, by: &str) -> Res<J> {
    let by = match by { "ram" => "ram_max", "disk" | "disk_read" | "disk_write" => "disk_write", _ => "cpu_max" };
    let ts = if step > 60 { store::val(&format!("SELECT s.ts FROM {} ORDER BY s.{by} DESC LIMIT 1", between("host", ts, ts + step - 1)?), &[])?.as_i64().unwrap_or(ts) } else { ts / 60 * 60 };
    let host = nearest("host", ts, 180)?.map(|t| -> Res<J> { Ok(store::q(&format!("SELECT * FROM {}", between("host", t, t)?), &[])?.pop().unwrap_or(J::Null)) }).transpose()?.map(|mut h| {
        for k in ["cpu", "cpu_max", "ram", "ram_max", "disk", "swap", "load"] { if h.has(k) { h[k] = json!(round(h.f(k) / 100.0, 2)); } }
        h
    });
    // A minute of processes is written at its end.
    let seen = nearest("process", ts + 30, 180)?;
    let processes = match seen { None => vec![], Some(t) => store::q(&format!("SELECT n.name AS name, s.pid AS pid, s.cpu / 100.0 AS cpu, s.ram AS ram, s.disk_read AS disk_read, s.disk_write AS disk_write, s.`count` AS `count`, w.user AS user, w.command AS command, w.container AS container, w.project AS project FROM {} {WHO} ORDER BY s.cpu DESC", between("process", t, t)?), &[])? };
    let containers = match nearest("container", ts, 180)? { None => vec![], Some(t) => store::q(&format!("SELECT n.name AS name, s.cpu / 100.0 AS cpu, s.ram AS ram, s.net_in AS net_in, s.net_out AS net_out, s.disk_read AS disk_read, s.disk_write AS disk_write FROM {} JOIN mon_name n ON n.id = s.name_id ORDER BY s.cpu DESC", between("container", t, t)?), &[])? };
    let disks = match nearest("disk", ts, 1200)? { None => vec![], Some(t) => store::q(&format!("SELECT n.name AS name, s.used AS used, s.total AS total FROM {} JOIN mon_name n ON n.id = s.name_id ORDER BY s.total DESC", between("disk", t, t)?), &[])? };
    let requests = store::q(&format!("SELECT n.name AS name, SUM(s.hits) AS hits, SUM(s.bad) AS bad FROM {} JOIN mon_name n ON n.id = s.name_id GROUP BY n.id, n.name ORDER BY hits DESC", between("site", ts, ts + 59)?), &[])?;
    let neat = |v: Vec<J>| v.into_iter().map(|mut r| { for k in ["cpu", "hits", "bad"] { if r.has(k) { r[k] = num(&r[k]); } } r }).collect::<Vec<_>>();
    Ok(json!({"ts": ts, "processes_at": seen, "host": host, "processes": neat(processes), "containers": neat(containers), "disks": disks, "requests": neat(requests), "events": events(ts - 600, ts + 600)?}))
}
/// One program over a period: its line for the chart, and who started it, where and with which command.
pub fn program(name: &str, from: i64, to: i64) -> Res<J> {
    let step = ((to - from) / POINTS).max(60) / 60 * 60;
    let f = between("process", from, to)?;
    let id = [json!(cut(name, 190))];
    let points = store::q(&format!("SELECT x.ts - x.ts % {step} AS t, MAX(x.cpu) / 100.0 AS cpu, MAX(x.ram) AS ram, MAX(x.r) AS disk_read, MAX(x.w) AS disk_write FROM (SELECT s.ts AS ts, SUM(s.cpu) AS cpu, SUM(s.ram) AS ram, SUM(s.disk_read) AS r, SUM(s.disk_write) AS w FROM {f} JOIN mon_name n ON n.id = s.name_id WHERE n.kind = 'process' AND n.name = ? GROUP BY s.ts) x GROUP BY t ORDER BY t"), &id)?;
    let runs = store::q(&format!("SELECT w.user AS user, w.command AS command, w.container AS container, w.project AS project, MAX(s.pid) AS pid, MIN(s.ts) AS first, MAX(s.ts) AS last, COUNT(*) AS looks, AVG(s.cpu) / 100.0 AS cpu, MAX(s.cpu) / 100.0 AS cpu_max, MAX(s.ram) AS ram_max FROM {f} {WHO} WHERE n.kind = 'process' AND n.name = ? GROUP BY s.who, w.user, w.command, w.container, w.project ORDER BY SUM(s.cpu) DESC LIMIT 30"), &id)?;
    Ok(json!({"name": name, "step": step, "total_ram": monitor::memory().0, "columns": ["ts", "cpu", "ram", "disk_read", "disk_write"], "points": points.iter().map(|r| J::Array(r.as_object().unwrap().values().map(num).collect())).collect::<Vec<_>>(),
        "runs": runs.into_iter().map(|mut r| { for k in ["cpu", "cpu_max"] { r[k] = num(&r[k]); } r }).collect::<Vec<_>>()}))
}
