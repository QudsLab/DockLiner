//! Asking other servers.
use crate::util::*;
use serde_json::Value as J;
use std::{sync::OnceLock, time::Duration};

pub fn agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout_read(Duration::from_secs(60)).user_agent("DockLiner").build())
}
/// What the other side said when it refused, as "HTTP 404: ...".
pub fn said(e: ureq::Error) -> Fail {
    match e {
        ureq::Error::Status(c, r) => { let t = r.into_string().unwrap_or_default(); let j: J = serde_json::from_str(&t).unwrap_or(J::Null); Fail::new(502, format!("HTTP {c}: {}", cut(&j.opt("message").unwrap_or(t), 500))) }
        e => Fail::new(502, cut(&e.to_string(), 500)),
    }
}
/// JSON from GitHub, with the scopes of the token.
pub fn github(path: &str, token: &str) -> Res<(J, String)> {
    let mut r = agent().get(&format!("https://api.github.com/{path}")).timeout(Duration::from_secs(20)).set("Accept", "application/vnd.github.v3+json");
    if !token.is_empty() { r = r.set("Authorization", &format!("Bearer {token}")); }
    let a = r.call().map_err(said)?;
    let scopes = a.header("x-oauth-scopes").unwrap_or("").to_string();
    Ok((a.into_json()?, scopes))
}
