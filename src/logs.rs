//! Writing to the log tables. A log that can't be written never stops the work itself.
use crate::{db, util::*};
use serde_json::{json, Value as J};
use std::io::Write;

pub fn system(source: &str, level: &str, message: &str, details: &str, project: Option<i64>) {
    let _ = db::main().insert("system_logs", json!({"source": source, "level": level, "message": message, "details": details, "project_id": project, "created_at": stamp()}));
}
pub fn docker(what: &str, ok: bool, output: &str, project: Option<i64>) {
    system("docker", if ok { "info" } else { "error" }, &format!("docker {what}: {}", if ok { "OK" } else { "FAILED" }), &cut(output, 4000), project);
}
pub fn audit(action: &str, target: &str, details: &str, user: &str, ip: &str, agent: &str) {
    let _ = db::main().insert("audit_logs", json!({"user": user, "action": action, "target": target, "ip": ip, "user_agent": agent, "timestamp": stamp(), "details": details}));
}
pub fn error(source: &str, level: &str, message: &str, stack: &str, url: &str, user: &str, agent: &str) -> Res<i64> {
    let some = |s: &str, n: usize| if s.is_empty() { J::Null } else { J::String(cut(s, n)) };
    db::main().insert("error_logs", json!({"source": source, "level": level, "message": cut(message, 4000), "stack": cut(stack, 8000), "url": some(url, 500), "user": some(user, 100), "user_agent": some(agent, 500), "created_at": stamp()}))
}
pub fn notify(level: &str, title: &str, body: &str) {
    let _ = db::main().insert("notifications", json!({"level": level, "title": title, "body": body, "read": false, "created_at": stamp()}));
}
/// login_attempts.log, which tools such as fail2ban read.
pub fn login(what: &str, user: &str, ip: &str, agent: &str, more: &str) {
    let mut p = [0u8; 8];
    blake3::Hasher::new().update(agent.as_bytes()).finalize_xof().fill(&mut p);
    let clean = |s: &str| s.replace(['\n', '\r'], " ");
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open("login_attempts.log") {
        let _ = writeln!(f, "[{}] {what} user={} ip={ip} ua_prefix={}{}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S"), clean(user), hex(&p), clean(more));
    }
}
