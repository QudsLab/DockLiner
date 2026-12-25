//! The web server around the handlers. A handler is a plain function that may take its time: it runs in a
//! thread of its own, so nothing here has to be asynchronous.
use crate::{auth, db, logs, util::*, visits};
use axum::{body::Body, extract::{ConnectInfo, Request, State}, http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode}, response::Response};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value as J};
use std::{collections::HashMap, fs, io::{Read, Seek, SeekFrom, Write}, net::SocketAddr, path::{Path, PathBuf}, sync::Arc};
use tokio::sync::mpsc::{channel, Receiver, Sender};

pub struct Req {
    pub method: String, pub path: String, pub p: HashMap<String, String>, pub query: HashMap<String, String>, pub headers: HeaderMap,
    pub body: Bytes, pub form: HashMap<String, String>, pub files: Vec<Upload>, pub ip: String, pub https: bool, pub user: String,
}
/// A file that was sent. It lies in a temporary place until somebody takes it.
pub struct Upload { pub name: String, pub path: PathBuf }
impl Drop for Upload { fn drop(&mut self) { let _ = fs::remove_file(&self.path); } }

pub enum Out { Bytes(Bytes), File(PathBuf, bool), Stream(Receiver<Bytes>) }
pub struct Resp { pub code: u16, pub headers: Vec<(String, String)>, pub out: Out }
pub type Answer = Res<Resp>;
pub type Handler = fn(&Req) -> Answer;

impl From<J> for Resp { fn from(v: J) -> Resp { Resp::new(200, "application/json", v.to_string()) } }
impl Resp {
    pub fn new(code: u16, kind: &str, body: impl Into<Bytes>) -> Resp { Resp { code, headers: vec![("content-type".into(), kind.into())], out: Out::Bytes(body.into()) } }
    pub fn html(body: String) -> Resp { Resp::new(200, "text/html; charset=utf-8", body) }
    pub fn json(code: u16, v: J) -> Resp { Resp::new(code, "application/json", v.to_string()) }
    pub fn go(code: u16, to: &str) -> Resp { Resp { code, headers: vec![("location".into(), to.into())], out: Out::Bytes(Bytes::new()) } }
    pub fn head(mut self, k: &str, v: &str) -> Resp { self.headers.retain(|h| k == "set-cookie" || !h.0.eq_ignore_ascii_case(k)); self.headers.push((k.into(), v.into())); self }
    /// A file to save. `gone` deletes it after it was sent.
    pub fn download(path: PathBuf, name: &str, gone: bool) -> Resp {
        let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._- ()".contains(c) { c } else { '_' }).collect();
        let coded: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"._-".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        Resp { code: 200, headers: vec![("content-type".into(), "application/octet-stream".into()), ("content-disposition".into(), format!("attachment; filename=\"{safe}\"; filename*=UTF-8''{coded}"))], out: Out::File(path, gone) }
    }
    /// Text that comes bit by bit. `f` runs in a thread; sending fails when the browser has gone.
    pub fn stream(kind: &str, f: impl FnOnce(Tx) + Send + 'static) -> Resp {
        let (tx, rx) = channel::<Bytes>(256);
        thread("stream", move || f(Tx(tx)));
        Resp { code: 200, headers: vec![("content-type".into(), kind.into()), ("cache-control".into(), "no-cache".into()), ("x-accel-buffering".into(), "no".into())], out: Out::Stream(rx) }
    }
}
pub struct Tx(Sender<Bytes>);
impl Tx {
    pub fn send(&self, s: impl Into<Bytes>) -> bool { self.0.blocking_send(s.into()).is_ok() }
}

impl Req {
    pub fn id(&self, name: &str) -> Res<i64> { self.p.get(name).and_then(|v| v.parse().ok()).ok_or_else(|| wrong("path", name, "Input should be a valid integer")) }
    pub fn part(&self, name: &str) -> String { self.p.get(name).cloned().unwrap_or_default() }
    pub fn arg(&self, name: &str) -> String { self.query.get(name).cloned().unwrap_or_default() }
    pub fn arg_or(&self, name: &str, d: &str) -> String { self.query.get(name).cloned().unwrap_or(d.into()) }
    pub fn arg_i(&self, name: &str, d: i64) -> Res<i64> { match self.query.get(name) { None => Ok(d), Some(v) => v.trim().parse().map_err(|_| wrong("query", name, "Input should be a valid integer")) } }
    pub fn arg_b(&self, name: &str, d: bool) -> bool { match self.query.get(name).map(|v| v.to_lowercase()) { None => d, Some(v) => matches!(v.as_str(), "1" | "true" | "yes" | "on" | "t" | "y") } }
    pub fn header(&self, name: &str) -> String { self.headers.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).unwrap_or_default() }
    pub fn agent(&self) -> String { self.header("user-agent") }
    pub fn cookie(&self, name: &str) -> String { cookies(&self.headers).remove(name).unwrap_or_default() }
    /// The JSON object that was sent.
    pub fn json(&self) -> Res<J> {
        if self.body.is_empty() { return Err(wrong("body", "", "Field required")); }
        match serde_json::from_slice::<J>(&self.body) { Ok(v) if v.is_object() => Ok(v), Ok(_) => Err(wrong("body", "", "Input should be an object")), Err(e) => Err(wrong("body", "", &format!("JSON decode error: {e}"))) }
    }
    pub fn audit(&self, action: &str, target: &str, details: &str) { logs::audit(action, target, details, &self.user, &self.ip, &self.agent()); }
}
/// 422 in the form the pages know.
pub fn wrong(place: &str, name: &str, msg: &str) -> Fail {
    let loc: Vec<&str> = [place, name].into_iter().filter(|x| !x.is_empty()).collect();
    Fail { code: 422, detail: json!([{"type": "value_error", "loc": loc, "msg": msg}]) }
}
/// A text that has to be there.
pub fn need(b: &J, name: &str) -> Res<String> { match &b[name] { J::String(s) => Ok(s.clone()), J::Null => Err(wrong("body", name, "Field required")), _ => Err(wrong("body", name, "Input should be a valid string")) } }
/// A text that may be missing.
pub fn may(b: &J, name: &str, default: &str) -> Res<String> { match &b[name] { J::String(s) => Ok(s.clone()), J::Null => Ok(default.into()), _ => Err(wrong("body", name, "Input should be a valid string")) } }
pub fn need_i(b: &J, name: &str) -> Res<i64> { b[name].as_i64().or_else(|| b[name].as_str().and_then(|s| s.parse().ok())).ok_or_else(|| wrong("body", name, if b[name].is_null() { "Field required" } else { "Input should be a valid integer" })) }

fn cookies(h: &HeaderMap) -> HashMap<String, String> {
    h.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).filter_map(|c| c.trim().split_once('=')).map(|(k, v)| (k.to_string(), decode(v, false).trim_matches('"').to_string())).collect()
}
pub fn decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() + 0 && s.is_char_boundary(i + 1) && s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()).is_some() => { out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap()); i += 2; }
            b'+' if plus => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
pub fn encode(s: &str) -> String { s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect() }
fn pairs(s: &str) -> HashMap<String, String> { s.split('&').filter(|x| !x.is_empty()).map(|x| { let (k, v) = x.split_once('=').unwrap_or((x, "")); (decode(k, true), decode(v, true)) }).collect() }

#[derive(Clone, Copy, PartialEq)]
pub enum Who { Anyone, User, Admin, Owner }
struct Route { method: &'static str, parts: Vec<&'static str>, who: Who, f: Handler }
#[derive(Default)]
pub struct Routes(Vec<Route>);
impl Routes {
    /// `path` may hold {name} for one part and {*name} for the rest. The first one that fits is taken.
    pub fn add(&mut self, method: &'static str, path: &'static str, who: Who, f: Handler) { self.0.push(Route { method, parts: path.split('/').skip(1).collect(), who, f }); }
    fn find(&self, method: &str, path: &str) -> (Option<(&Route, HashMap<String, String>)>, bool) {
        let have: Vec<&str> = path.split('/').skip(1).collect();
        let mut other = false;
        'next: for r in &self.0 {
            let mut p = HashMap::new();
            let rest = r.parts.last().is_some_and(|x| x.starts_with("{*"));
            if (!rest && r.parts.len() != have.len()) || (rest && have.len() < r.parts.len()) { continue; }
            for (i, want) in r.parts.iter().enumerate() {
                if let Some(n) = want.strip_prefix("{*") { p.insert(n.trim_end_matches('}').into(), decode(&have[i..].join("/"), false)); break; }
                else if let Some(n) = want.strip_prefix('{') { if have[i].is_empty() { continue 'next; } p.insert(n.trim_end_matches('}').into(), decode(have[i], false)); }
                else if *want != have[i] { continue 'next; }
            }
            if r.method == method || (method == "HEAD" && r.method == "GET") { return (Some((r, p)), true); }
            other = true;
        }
        (None, other)
    }
}

/// A request from this machine comes from the proxy in front, which says who really asked.
fn origin(peer: SocketAddr, h: &HeaderMap) -> (String, bool) {
    let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ip = peer.ip().to_canonical();
    if !ip.is_loopback() { return (ip.to_string(), false); }
    let forwarded = get("x-forwarded-for").split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).rfind(|x| x != "127.0.0.1" && x != "::1");
    (forwarded.unwrap_or(ip.to_string()), get("x-forwarded-proto").trim() == "https")
}

/// Every request is counted, whatever became of it.
pub async fn serve(state: State<Arc<Routes>>, peer: ConnectInfo<SocketAddr>, req: Request) -> Response {
    let (mut h, known) = visit(peer.0, &req);
    let quiet = h.path.starts_with("/static/") || h.path == "/api/ping";
    let a = answer(state, peer, req).await;
    h.code = a.status().as_u16();
    if !quiet { visits::count("DockLiner", now(), &h, known); }
    a
}
fn visit(peer: SocketAddr, req: &Request) -> (visits::Hit, bool) {
    let get = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let (mut ip, _) = origin(peer, req.headers());
    if peer.ip().to_canonical().is_loopback() { let cf = get("cf-connecting-ip"); if cf.parse::<std::net::IpAddr>().is_ok() { ip = cf; } }
    let known = cookies(req.headers()).get("dockliner_user").and_then(|c| auth::read_session(c)).is_some();
    let h = visits::Hit { ip, method: req.method().to_string(), path: req.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default(), code: 0, agent: get("user-agent") };
    (h, known)
}
async fn answer(State(routes): State<Arc<Routes>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let (method, path) = (parts.method.to_string(), parts.uri.path().to_string());
    let (ip, https) = origin(peer, &parts.headers);
    let query = pairs(parts.uri.query().unwrap_or(""));
    let user = cookies(&parts.headers).get("dockliner_user").and_then(|c| auth::read_session(c)).unwrap_or_default();
    let mut r = Req { method: method.clone(), path: path.clone(), p: HashMap::new(), query, headers: parts.headers, body: Bytes::new(), form: HashMap::new(), files: vec![], ip, https, user };

    if let Some(name) = path.strip_prefix("/static/") { return finish(&r, file(&r, &decode(name, false))).await; }
    if let Some(a) = waiting(&r) { return finish(&r, a).await; }
    let (found, other) = routes.find(&method, &path);
    let Some((route, p)) = found else {
        #[cfg(debug_assertions)]
        if let Ok(old) = std::env::var("DOCKLINER_PY") { return crate::proxy::pass(&old, &method, &parts.uri, &r.headers, body).await; }
        return finish(&r, Err(if other { Fail::new(405, "Method Not Allowed") } else { Fail::new(404, "Not Found") })).await;
    };
    r.p = p;
    let (who, f) = (route.who, route.f);
    if let Err(e) = may_enter(&r, who) { return finish(&r, Err(e)).await; }
    if let Err(e) = read_body(&mut r, body).await { return finish(&r, Err(e)).await; }
    let r = Arc::new(r);
    let r2 = r.clone();
    let a = match tokio::task::spawn_blocking(move || f(&r2)).await {
        Ok(a) => a,
        Err(e) => {
            let text = if e.is_panic() { let p = e.into_panic(); p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default() } else { "stopped".into() };
            Err(Fail::new(500, format!("Something went wrong here: {text}")))
        }
    };
    if let Err(e) = &a { if e.code >= 500 { let (m, u, w, g) = (e.text(), format!("{} {}", r.method, r.path), r.user.clone(), r.agent()); tokio::task::spawn_blocking(move || logs::error("rust", "error", &m, "", &u, &w, &g)); } }
    finish(&r, a).await
}

fn may_enter(r: &Req, who: Who) -> Res<()> {
    if who == Who::Anyone { return Ok(()); }
    if r.user.is_empty() { return Err(Fail::new(307, "Not authenticated")); }
    if who == Who::User { return Ok(()); }
    if !auth::is_admin(&r.user) { return Err(Fail::new(403, "Administrator only")); }
    if who == Who::Owner && auth::default_password() { return Err(Fail::new(403, "Change the default password first (Settings, Password). Everybody knows it.")); }
    Ok(())
}

/// While the tables don't fit this version, root only sees the page that fixes them.
fn waiting(r: &Req) -> Option<Answer> {
    let p = r.path.as_str();
    if db::PENDING.read().unwrap().is_empty() || ["/sw.js", "/login", "/api/login", "/logout", "/api/logout", "/migration", "/api/ping"].contains(&p) || p.starts_with("/api/migration/") || r.user.is_empty() { return None; }
    Some(if auth::is_admin(&r.user) { Ok(Resp::go(307, "/migration")) } else {
        let mut a = Resp::html("<!doctype html><meta name=viewport content='width=device-width'><title>Maintenance</title><body style='background:#0f172a;color:#e2e8f0;font-family:system-ui;display:grid;place-items:center;min-height:95vh;text-align:center'><div><h1 style='font-size:20px'>DockLiner is being updated</h1><p>The administrator has to log in and finish the update.</p></div>".into());
        a.code = 503; Ok(a)
    })
}

async fn read_body(r: &mut Req, body: Body) -> Res<()> {
    let kind = r.header("content-type");
    let broken = |_| Fail::new(400, "The connection broke while sending");
    if let Ok(boundary) = multer::parse_boundary(&kind) {
        let mut m = multer::Multipart::new(body.into_data_stream(), boundary);
        while let Some(mut f) = m.next_field().await.map_err(|e| Fail::new(400, e.to_string()))? {
            let name = f.name().unwrap_or("").to_string();
            let Some(file) = f.file_name().map(str::to_string) else { let t = f.text().await.map_err(|e| Fail::new(400, e.to_string()))?; r.form.insert(name, t); continue; };
            let dir = crate::config::downloads_dir().join(".upload");
            fs::create_dir_all(&dir)?;
            let path = dir.join(random_hex(12));
            r.files.push(Upload { name: file, path: path.clone() });
            let mut out = fs::File::create(&path)?;
            while let Some(c) = f.chunk().await.map_err(|e| Fail::new(400, e.to_string()))? {
                out = tokio::task::spawn_blocking(move || out.write_all(&c).map(|_| out)).await.map_err(|e| Fail::new(500, e.to_string()))??;
            }
        }
        return Ok(());
    }
    let mut all = Vec::new();
    let mut s = body.into_data_stream();
    while let Some(c) = s.next().await {
        all.extend_from_slice(&c.map_err(broken)?);
        if all.len() > 64 << 20 { return Err(Fail::new(413, "This is too big")); }
    }
    r.body = all.into();
    if kind.starts_with("application/x-www-form-urlencoded") { r.form = pairs(&String::from_utf8_lossy(&r.body)); }
    Ok(())
}

pub fn mime(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_lowercase().as_str() {
        "css" => "text/css; charset=utf-8", "js" => "text/javascript; charset=utf-8", "json" => "application/json", "svg" => "image/svg+xml", "png" => "image/png", "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/vnd.microsoft.icon", "webp" => "image/webp", "woff2" => "font/woff2", "woff" => "font/woff", "ttf" => "font/ttf", "html" => "text/html; charset=utf-8", "txt" | "md" => "text/plain; charset=utf-8", _ => "application/octet-stream",
    }
}
fn file(r: &Req, name: &str) -> Answer {
    let path = Path::new("app/static").join(name);
    if name.split(['/', '\\']).any(|p| p == ".." || p.contains(':')) || !path.is_file() { return missing("Not Found"); }
    let m = fs::metadata(&path)?;
    let tag = format!("\"{:x}-{:x}\"", m.len(), m.modified()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    // A link made by static_url() changes with the file, so it never has to be asked for again.
    let keep = if r.query.contains_key("v") { "public, max-age=31536000, immutable" } else { "no-cache" };
    let a = if r.header("if-none-match") == tag { Resp { code: 304, headers: vec![], out: Out::Bytes(Bytes::new()) } } else { Resp::new(200, mime(name), fs::read(&path)?) };
    Ok(a.head("etag", &tag).head("cache-control", keep))
}

async fn finish(r: &Req, a: Answer) -> Response {
    let mut a = a.unwrap_or_else(|e| {
        let j = Resp::json(e.code, json!({"detail": e.detail}));
        if e.code == 307 { j.head("location", "/login") } else { j }
    });
    if a.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("text/html")) { a = a.head("cache-control", "no-store, no-cache, must-revalidate, max-age=0"); }
    let mut out = Response::builder().status(StatusCode::from_u16(a.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
    let h = out.headers_mut().unwrap();
    for (k, v) in [("x-content-type-options", "nosniff"), ("x-frame-options", "SAMEORIGIN"), ("referrer-policy", "same-origin")] { h.insert(k, HeaderValue::from_static(v)); }
    for (k, v) in a.headers { if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::from_bytes(v.as_bytes())) { if k == header::SET_COOKIE { h.append(k, v); } else { h.insert(k, v); } } }
    let body = match a.out {
        _ if r.method == "HEAD" => Body::empty(),
        Out::Bytes(b) => Body::from(b),
        Out::Stream(rx) => Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, std::io::Error>)),
        Out::File(p, gone) => match fs::File::open(&p) {
            Err(e) => { return Response::builder().status(404).body(Body::from(json!({"detail": e.to_string()}).to_string())).unwrap(); }
            Ok(mut f) => {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                let mut from = 0;
                h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                // Go on with a download that broke off.
                if let Some(s) = r.header("range").strip_prefix("bytes=").and_then(|x| x.strip_suffix('-').map(str::to_string)).and_then(|x| x.parse::<u64>().ok()) { if s < len && s > 0 && f.seek(SeekFrom::Start(s)).is_ok() { from = s; } }
                h.insert(header::CONTENT_LENGTH, HeaderValue::from(len - from));
                if from > 0 { h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {from}-{}/{len}", len - 1)).unwrap()); out = out.status(206); }
                let (tx, rx) = channel::<Bytes>(8);
                thread("send file", move || {
                    let mut b = vec![0u8; 128 << 10];
                    let mut f = f.take(len - from);  // a log may grow meanwhile
                    while let Ok(n) = f.read(&mut b) { if n == 0 || tx.blocking_send(Bytes::copy_from_slice(&b[..n])).is_err() { break; } }
                    drop(f);
                    if gone { let _ = fs::remove_file(&p); }
                });
                Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, std::io::Error>))
            }
        },
    };
    out.body(body).unwrap()
}
