//! Who is logged in. The cookie is "user|issued|signature": signed with a key only this server has and with
//! the user's password hash, so a new password ends all sessions.
use crate::{config, util::*};
use hmac::{Hmac, Mac};
use serde_json::{json, Value as J};
use sha2::Sha256;
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{Mutex, OnceLock}};

pub const MAX_AGE: i64 = 30 * 24 * 3600;

pub fn hash(password: &str) -> String {
    let mut out = [0u8; 64];
    blake3::Hasher::new().update(password.as_bytes()).finalize_xof().fill(&mut out);
    hex(&out)
}
fn hash_of(user: &str) -> Option<String> { config::users().iter().find(|e| e.s("user") == user).map(|e| e.s("hash")) }
pub fn verify(user: &str, password: &str) -> bool { hash_of(user).is_some_and(|h| same(&h, &hash(password))) }
pub fn default_password() -> bool { config::users().iter().any(|e| e.s("hash") == config::DEFAULT_HASH) }
/// root, or the first user when there is no root.
pub fn is_admin(user: &str) -> bool {
    let names: Vec<String> = config::users().iter().map(|e| e.s("user")).collect();
    user == if names.iter().any(|n| n == "root") { "root" } else { names.first().map(String::as_str).unwrap_or("root") }
}
pub fn set_password(user: &str, password: &str) -> Res<()> {
    let users: Vec<J> = config::users().into_iter().map(|e| if e.s("user") == user { json!({"user": user, "hash": hash(password)}) } else { e }).collect();
    config::set_users(users)
}

/// Things that show or change secrets, or can't be undone, ask for the password again.
pub fn confirm(r: &crate::web::Req, b: &J) -> Res<()> {
    let p = b.s("login_password");
    if p.is_empty() { return Err(Fail::new(401, "Your DockLiner password is needed for this")); }
    if !allow(&format!("confirm:{}:{}", r.user, r.ip), 10, 900) { return Err(Fail::new(429, "Too many tries. Wait 15 minutes.")); }
    if !verify(&r.user, &p) { r.audit("password_wrong", &r.path, ""); return Err(Fail::new(403, "Wrong password")); }
    Ok(())
}

fn secret() -> &'static [u8] {
    static KEY: OnceLock<Vec<u8>> = OnceLock::new();
    KEY.get_or_init(|| {
        let file = std::env::var("DOCKLINER_SECRET_FILE").map(PathBuf::from).unwrap_or_else(|_| ".dockliner_secret".into());
        let old = std::fs::read_to_string(&file).unwrap_or_default().trim().to_string();
        if old.len() >= 32 { return old.into_bytes(); }
        let new = random_hex(32);
        let _ = write_private(Path::new(&file), new.as_bytes());
        new.into_bytes()
    })
}
/// A signature only this server can make.
pub fn mac(text: &str) -> String { let mut m = Hmac::<Sha256>::new_from_slice(secret()).unwrap(); m.update(text.as_bytes()); hex(&m.finalize().into_bytes()) }
fn sign(user: &str, issued: i64, hash: &str) -> String { mac(&format!("{user}|{issued}|{hash}")) }
pub fn session(user: &str) -> String { let t = now(); format!("{user}|{t}|{}", sign(user, t, &hash_of(user).unwrap_or_default())) }
/// The user of a genuine and current cookie.
pub fn read_session(value: &str) -> Option<String> {
    let value = value.trim_matches('"');
    let mut p = value.rsplitn(3, '|');
    let (sig, issued, user) = (p.next()?, p.next()?.parse::<i64>().ok()?, p.next()?);
    let t = now();
    if user.is_empty() || t - issued > MAX_AGE || issued > t + 300 { return None; }
    same(sig, &sign(user, issued, &hash_of(user)?)).then(|| user.to_string())
}

/// At most `max` tries in `window` seconds.
pub fn allow(key: &str, max: u32, window: i64) -> bool {
    static SEEN: Mutex<Option<HashMap<String, (u32, i64)>>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    let t = now();
    if m.len() > 5000 { m.retain(|_, v| v.1 > t); }
    let e = m.entry(key.to_string()).or_insert((0, t + window));
    if t >= e.1 { *e = (0, t + window); }
    e.0 += 1;
    e.0 <= max
}

#[test]
fn known_password() { assert_eq!(hash("qwer.1234"), config::DEFAULT_HASH); }
