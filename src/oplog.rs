//! The output of builds and deploys. Every line is a row of operation_logs while it is new. A day after
//! the end the lines of an operation become one row of operation_texts and only its last line stays, so
//! the table every page asks for the state of a project stays small.
use crate::{db, jobs::{self, FINAL}, util::*};
use serde_json::{json, Value as J};

const PART: usize = 1 << 20;  // a row stays smaller than what every server takes at once

/// The lines after `after` as {id, line, status, created_at}.
pub fn lines(project: i64, key: &str, after: i64) -> Res<Vec<J>> {
    let d = db::main();
    let mut out: Vec<J> = vec![];
    for t in d.q("SELECT body FROM operation_texts WHERE op_key = ? AND project_id = ? ORDER BY id", &[json!(key), json!(project)])? {
        for l in parsed(&t["body"], json!([])).as_array().into_iter().flatten() { if l[0].as_i64().unwrap_or(0) > after { out.push(json!({"id": l[0], "line": l[1], "status": l[2], "created_at": l[3]})); } }
    }
    out.extend(d.q("SELECT id, line, status, created_at FROM operation_logs WHERE op_key = ? AND project_id = ? AND id > ? ORDER BY id", &[json!(key), json!(project), json!(after)])?);
    out.sort_by_key(|x| x.i("id"));
    Ok(out)
}
/// How many lines were packed.
pub fn packed(project: i64, key: &str) -> Res<i64> { Ok(db::main().val("SELECT SUM(n) FROM operation_texts WHERE op_key = ? AND project_id = ?", &[json!(key), json!(project)])?.as_f64().unwrap_or(0.0) as i64) }
pub fn delete(project: i64, key: &str) -> Res<()> {
    for t in ["operation_logs", "operation_texts"] { db::main().x(&format!("DELETE FROM {t} WHERE project_id = ? AND op_key = ?"), &[json!(project), json!(key)])?; }
    Ok(())
}
fn pack_one(key: &str) -> Res<usize> {
    let d = db::main();
    let rows = d.q(&format!("SELECT id, project_id, line, status, created_at FROM operation_logs WHERE op_key = ? AND status NOT IN {FINAL} ORDER BY id"), &[json!(key)])?;
    let Some(last) = rows.last() else { return Ok(0) };
    let (mut parts, mut part, mut size) = (vec![], vec![], 0);
    for r in &rows {
        size += r.s("line").len() + 60;
        part.push(json!([r["id"], r["line"], r["status"], r["created_at"]]));
        if size > PART { parts.push(std::mem::take(&mut part)); size = 0; }
    }
    if !part.is_empty() { parts.push(part); }
    d.tx(|c| {
        for p in &parts { c.insert("operation_texts", &json!({"op_key": key, "project_id": last["project_id"], "n": p.len(), "last_at": last["created_at"], "body": J::Array(p.clone()).to_string()}))?; }
        c.x(&format!("DELETE FROM operation_logs WHERE op_key = ? AND status NOT IN {FINAL} AND id <= ?"), &[json!(key), last["id"].clone()])
    })?;
    Ok(rows.len())
}
/// Pack what ended before `before`. Gives the number of lines.
pub fn pack(before: &str) -> Res<usize> {
    let mut n = 0;
    loop {
        if jobs::get("db-move").is_some() { return Ok(n); }
        let keys = db::main().q(&format!("SELECT DISTINCT o.op_key AS k FROM operation_logs o WHERE o.op_key IN (SELECT op_key FROM operation_logs WHERE status IN {FINAL} AND created_at < ?) AND o.status NOT IN {FINAL} LIMIT 100"), &[json!(before)])?;
        if keys.is_empty() { return Ok(n); }
        for k in &keys { n += pack_one(&k.s("k"))?; sleep(0.01); }
    }
}
pub fn start() {
    thread("pack operations", || {
        sleep(60.0);
        loop {
            match pack(&stamp_ago(86400)) {
                // The room of the first big pack goes back to the disk.
                Ok(n) if n > 20000 => { let d = db::main(); let _ = if d.is_mysql() { d.q("OPTIMIZE TABLE operation_logs", &[]).map(|_| ()) } else { d.with(|c| c.ddl("VACUUM")) }; }
                Err(e) => crate::logs::system("system", "error", "old build output can't be packed", &e.text(), None),
                _ => {}
            }
            sleep(3600.0);
        }
    });
}
