//! Writing .env anew with its comments, and finding mistakes in it.
use crate::{config::PREFIX, util::Get};
use serde_json::Value as J;
use std::collections::HashMap;

fn sections() -> J { serde_json::from_str(include_str!("env_sections.json")).unwrap() }

fn values(content: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with('#') { continue; }
        if let Some((k, v)) = t.split_once('=') {
            let (k, v) = (k.trim().to_string(), v.trim().to_string());
            match out.iter_mut().find(|x| x.0 == k) { Some(x) => x.1 = v, None => out.push((k, v)) }
        }
    }
    out
}

/// Every value the user set stays; what is missing comes in with its default, own variables go to the end.
pub fn refine(content: &str) -> String {
    let user = values(content);
    let line = format!("# {}", "-".repeat(77));
    let mut out: Vec<String> = vec!["# DockLiner environment configuration".into(), "# Restart the application after editing for changes to take full effect.".into(), String::new()];
    let mut known = vec![];
    for s in sections().as_array().unwrap() {
        out.extend([line.clone(), format!("# {}", s[0].as_str().unwrap()), format!("# {}", s[1].as_str().unwrap_or("")), line.clone()]);
        for i in s[2].as_array().unwrap() {
            let key = format!("{PREFIX}{}", i[0].as_str().unwrap());
            if let Some(n) = i[2].as_str() { out.push(format!("# {n}")); }
            match user.iter().find(|x| x.0 == key) {
                Some((_, v)) => out.push(format!("{key}={v}")),
                None => out.push(format!("{}{key}={}", if i[3] == true { "" } else { "# " }, i[1].as_str().unwrap_or(""))),
            }
            known.push(key);
        }
        out.push(String::new());
    }
    let extra: Vec<_> = user.iter().filter(|(k, _)| k.starts_with(PREFIX) && !known.contains(k)).collect();
    if !extra.is_empty() {
        out.extend([line.clone(), "# Extras (custom / user-added variables)".into(), line]);
        out.extend(extra.iter().map(|(k, v)| format!("{k}={v}")));
    }
    out.join("\n").trim_end().to_string() + "\n"
}

pub fn mistakes(content: &str) -> Vec<String> {
    let mut out = vec![];
    for (n, l) in content.lines().enumerate() {
        let l = l.trim();
        if !l.is_empty() && !l.starts_with('#') && !l.contains('=') { out.push(format!("Line {}: expected KEY=VALUE format", n + 1)); }
    }
    let all: HashMap<String, String> = values(content).into_iter().collect();
    let get = |k: &str, d: &str| all.get(&format!("{PREFIX}{k}")).cloned().unwrap_or(d.into());
    let (mode, kind) = (get("DB_MODE", "auto").to_lowercase(), get("DB_TYPE", "sqlite").to_lowercase());
    if !["auto", "test", "live"].contains(&mode.as_str()) { out.push("DOCKLINER_DB_MODE must be one of: auto, test, live".into()); }
    if !["sqlite", "mysql"].contains(&kind.as_str()) { out.push("DOCKLINER_DB_TYPE must be one of: sqlite, mysql".into()); }
    if !["strict", "auto"].contains(&get("PORT_SELECTION", "strict").to_lowercase().as_str()) { out.push("DOCKLINER_PORT_SELECTION must be one of: strict, auto".into()); }
    if all.contains_key("DOCKLINER_PORT") && !get("PORT", "").parse::<u16>().is_ok_and(|p| p > 0) { out.push("DOCKLINER_PORT must be between 1 and 65535".into()); }
    let secret = get("SECRET_KEY", "");
    if !secret.is_empty() && secret.len() < 8 { out.push("DOCKLINER_SECRET_KEY should be at least 8 characters".into()); }
    if kind != "sqlite" && ["live", "test"].contains(&mode.as_str()) {
        for v in ["HOST", "USER", "PASSWORD", "NAME"] {
            let k = format!("DB_{}_{v}", mode.to_uppercase());
            if get(&k, "").is_empty() { out.push(format!("DB_MODE={mode} with {kind} requires DOCKLINER_{k}")); }
        }
    }
    let users: J = serde_json::from_str(&get("USERS", "[]")).unwrap_or(J::Null);
    if all.contains_key("DOCKLINER_USERS") && !users.as_array().is_some_and(|a| a.iter().any(|u| u.has("user") && u.has("hash"))) { out.push("DOCKLINER_USERS must be a JSON list with a user and a hash".into()); }
    out
}
