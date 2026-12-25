//! Who asks this server for pages, and whether those are bots.
//!
//! DockLiner's own requests are counted as they come. Those of the apps are read once a minute from what
//! they and the web servers write anyway: the output of the containers and the access logs of nginx,
//! Apache and Caddy. A minute of a site and five minutes of an address are one row each.
use crate::{config, docker, monitor, owners, store, util::*};
use regex::Regex;
use serde_json::{json, Value as J};
use std::{collections::{HashMap, HashSet}, fs, io::{Read, Seek, SeekFrom}, net::IpAddr, path::PathBuf, sync::{Mutex, OnceLock}};

const SLOT: i64 = 300;       // seconds one row of an address stands for
const MOST: usize = 4000;    // addresses remembered in one slot; the rest is counted together
const KEPT: usize = 250;     // addresses written down for one slot

macro_rules! re { ($t:expr) => {{ static R: OnceLock<Regex> = OnceLock::new(); R.get_or_init(|| Regex::new($t).unwrap()) }} }

#[derive(Clone, Debug, PartialEq)]
pub struct Hit { pub ip: String, pub method: String, pub path: String, pub code: u16, pub agent: String }

fn address(t: &str) -> Option<IpAddr> {
    let t = t.trim().trim_matches(['"', '[', ']', ',', '(', ')']);
    t.parse().ok().or_else(|| t.rsplit_once(':').and_then(|(a, p)| p.parse::<u16>().ok().and(a.trim_matches(['[', ']']).parse().ok()))).map(|a: IpAddr| a.to_canonical())
}
/// From inside: another container, a proxy on this server, or the server itself.
fn inner(ip: &str) -> bool {
    match ip.parse::<IpAddr>() { Ok(IpAddr::V4(a)) => a.is_loopback() || a.is_private() || a.is_link_local(), Ok(IpAddr::V6(a)) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00 || (a.segments()[0] & 0xffc0) == 0xfe80, Err(_) => true }
}
/// One line of a log, when it tells about a request. Knows the usual formats of nginx, Apache, Caddy,
/// Traefik, nginx Proxy Manager, uvicorn, gunicorn, morgan and werkzeug.
pub fn read_line(line: &str) -> Option<Hit> {
    if line.len() > 8000 { return None; }
    let clean = re!("\x1b\\[[0-9;]*m").replace_all(line, "");
    let t = clean.trim();
    if t.starts_with('{') {
        let j: J = serde_json::from_str(t).ok()?;
        let r = &j["request"];
        let first = |v: Vec<String>| v.into_iter().find(|x| !x.is_empty()).unwrap_or_default();
        let forwarded = |h: &J| h["X-Forwarded-For"][0].as_str().unwrap_or("").split(',').next().unwrap_or("").trim().to_string();
        let code = [&j["status"], &j["DownstreamStatus"], &j["statusCode"]].iter().find_map(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))? as u16;
        let path = first(vec![r.s("uri"), j.s("RequestPath"), j.s("request_uri"), j.s("uri"), j.s("url"), j.s("path")]);
        let ip = first(vec![forwarded(&r["headers"]), r.s("client_ip"), r.s("remote_ip"), j.s("ClientHost"), j.s("remote_addr"), j.s("remote_ip"), j.s("ip")]);
        if path.is_empty() || !(100..600).contains(&code) { return None; }
        return Some(Hit { ip: address(&ip).map(|a| a.to_string()).unwrap_or_default(), method: first(vec![r.s("method"), j.s("RequestMethod"), j.s("request_method"), j.s("method")]), path, code, agent: first(vec![r["headers"]["User-Agent"][0].as_str().unwrap_or("").into(), j.s("request_User-Agent"), j.s("http_user_agent"), j.s("user_agent")]) });
    }
    // nginx Proxy Manager: - 200 200 - GET https host "/path" [Client 1.2.3.4] ... "agent" "referer"
    if let Some(c) = re!(r#"- (\d{3}) \S+ - ([A-Z]+) https? \S+ "([^"]*)" \[Client ([^\]]+)\](?:.*?\] "([^"]*)")?"#).captures(t) {
        return Some(Hit { ip: address(&c[4])?.to_string(), method: c[2].into(), path: c[3].into(), code: c[1].parse().ok()?, agent: c.get(5).map(|m| m.as_str().into()).unwrap_or_default() });
    }
    let (method, path, start, end) = if let Some(c) = re!(r#"\b(GET|POST|HEAD|PUT|PATCH|DELETE|OPTIONS|CONNECT|PROPFIND|TRACE) ((?:https?://|/|\*)\S*?)"?(?: HTTP/[\d.]+"?)?(?:\s|$)"#).captures(t) {
        let all = c.get(0)?;
        (c[1].to_string(), c[2].to_string(), all.start(), all.end())
    } else if let Some(m) = re!(r#""[^"]*\\x[0-9a-fA-F]{2}[^"]*" "#).find(t) { (String::new(), "(not a web request)".into(), m.start(), m.end()) } else { return None };
    let after = &t[end..];
    let code: u16 = re!(r#"^[\s"-]*(?:status[=:]\s*)?(\d{3})\b"#).captures(after)?[1].parse().ok()?;
    if !(100..600).contains(&code) { return None; }
    // The last address of a forwarded list was added by the nearest proxy; the first is what the visitor claims.
    let before = t[..start].split([' ', ',', '"']).find_map(address);
    let quoted: Vec<&str> = after.split('"').skip(1).step_by(2).collect();
    let forwarded = quoted.iter().rev().find_map(|q| q.split(',').rev().find_map(|x| address(x).filter(|a| !inner(&a.to_string()))));
    let ip = match before { Some(a) if !inner(&a.to_string()) => Some(a), b => forwarded.or(b) }.map(|a| a.to_string()).unwrap_or_default();
    let agent = quoted.iter().skip(if quoted.len() > 1 { 1 } else { 0 }).find(|q| !q.is_empty() && **q != "-" && !q.starts_with("http") && address(q).is_none()).map(|q| q.to_string()).unwrap_or_default();
    Some(Hit { ip, method, path, code, agent })
}

/// What only somebody looking for a hole asks for. The second list is normal for some apps, so there it
/// only counts when the app refused it.
fn probing(h: &Hit) -> bool {
    let sure = re!(r"(?i)/\.(env|git|aws|ssh|svn|hg|vscode|docker|ds_store)|\.\.[/\\]|%2e%2e|/etc/passwd|eval-stdin|phpunit|/cgi-bin/|/boaform|/hnap1|/_ignition|union[+%20 ]+select|<script|%3cscript|/actuator/(env|heapdump|gateway)|\bwget[+%20 ]|/bin/(ba)?sh|not a web request");
    let maybe = re!(r"(?i)/wp-|xmlrpc\.php|phpmyadmin|/pma\b|/owa/|/autodiscover|/solr/|/manager/html|/server-status|/telescope|/geoserver|/actuator|/console\b|/adminer|/vendor/|\.(php\d?|aspx?|jsp|cgi|sql|bak|old|swp)(\?|$)|/config\.(json|ya?ml|js)$|/backup");
    sure.is_match(&h.path) || ((400..500).contains(&h.code) && maybe.is_match(&h.path))
}
fn robot(agent: &str) -> bool { re!(r"(?i)bot\b|crawl|spider|slurp|scan|curl/|wget/|python|go-http|java/|okhttp|httpx|libwww|zgrab|masscan|nuclei|headless|scrapy|axios|node-fetch").is_match(agent) }

#[derive(Default, Clone)]
struct Sum { hits: i64, e4: i64, e5: i64, bad: i64, tries: i64, found: i64, path: String, agent: String, rank: u8 }
#[derive(Default)]
struct Book { minutes: HashMap<(i64, String), (Sum, HashSet<String>)>, slots: HashMap<(i64, String, String), Sum> }
static BOOK: Mutex<Option<Book>> = Mutex::new(None);

/// `known`: somebody who is logged in. Their pages ask often, which is no attack.
pub fn count(site: &str, at: i64, h: &Hit, known: bool) {
    let bad = !known && probing(h);
    let tries = !known && [401, 403].contains(&h.code) && h.method == "POST";
    let found = bad && (200..300).contains(&h.code);
    let rank = if found { 3 } else if bad { 2 } else if tries { 1 } else { 0 };
    let add = |s: &mut Sum| {
        s.hits += 1;
        s.e4 += (400..500).contains(&h.code) as i64;
        s.e5 += (h.code >= 500) as i64;
        s.bad += bad as i64;
        s.tries += tries as i64;
        s.found += found as i64;
        // The most telling request is the one to remember.
        if s.path.is_empty() || rank > s.rank { (s.path, s.rank) = (cut(&format!("{} {} {}", h.method, h.path, h.code), 200), rank); }
        if s.agent.is_empty() { s.agent = cut(&h.agent, 200); }
    };
    let mut g = BOOK.lock().unwrap();
    let b = g.get_or_insert_with(Book::default);
    let m = b.minutes.entry((at / 60 * 60, site.into())).or_default();
    add(&mut m.0);
    if m.1.len() < MOST { m.1.insert(h.ip.clone()); }
    if known { return; }
    let (slot, full) = (at / SLOT * SLOT, b.slots.len() >= MOST);
    let mut key = (slot, site.to_string(), h.ip.clone());
    if full && !b.slots.contains_key(&key) { key.2 = "others".into(); }
    add(b.slots.entry(key).or_default());
}
fn write_down() -> Res<()> {
    let (minutes, slots) = {
        let mut g = BOOK.lock().unwrap();
        let Some(b) = g.as_mut() else { return Ok(()) };
        let out = (b.minutes.iter().map(|(k, v)| json!({"name": k.1, "ts": k.0, "hits": v.0.hits, "e4": v.0.e4, "e5": v.0.e5, "bad": v.0.bad, "ips": v.1.len()})).collect::<Vec<_>>(), {
            let mut v: Vec<(i64, J)> = b.slots.iter().map(|((ts, site, ip), s)| (s.bad * 1000 + s.tries * 100 + s.hits, json!({"name": site, "ts": ts, "ip": ip, "hits": s.hits, "e4": s.e4, "e5": s.e5, "bad": s.bad, "tries": s.tries, "found": s.found, "path": s.path, "agent": s.agent}))).collect();
            v.sort_by_key(|x| -x.0);
            v.into_iter().take(KEPT * 2).map(|x| x.1).collect::<Vec<_>>()
        });
        // The logs are read a minute late, so a slot stays open a little longer.
        let t = now();
        b.minutes.retain(|k, _| t - k.0 < 300);
        b.slots.retain(|k, _| t - k.0 < SLOT + 240);
        out
    };
    store::save("site", &minutes)?;
    store::save("visit", &slots)
}

// ---------- where the lines come from ----------

/// What was read last time, for the page.
static FROM: Mutex<Vec<(String, i64)>> = Mutex::new(vec![]);
fn log_files() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = config::get("ACCESS_LOGS").split(',').map(|p| p.trim()).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
    let mut look = |dir: PathBuf, all: bool| for f in fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = f.file_name().to_string_lossy().into_owned();
        if n.ends_with(".log") && (all || n.contains("access")) || n == "access_log" { out.push(f.path()); }
    };
    if cfg!(unix) { for (d, all) in [("/var/log/nginx", false), ("/var/log/apache2", false), ("/var/log/httpd", false), ("/var/log/caddy", true)] { look(d.into(), all); } }
    for p in fs::read_dir(config::projects_dir()).into_iter().flatten().flatten() { look(p.path().join("data/logs"), false); }  // nginx Proxy Manager
    out.sort();
    out.dedup();
    out
}
fn read_files(at: &mut HashMap<PathBuf, u64>, first: bool) -> Vec<(String, i64)> {
    let mut seen = vec![];
    for p in log_files() {
        let Ok(mut f) = fs::File::open(&p) else { continue };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let from = match at.get(&p) { Some(x) if *x <= len => *x, Some(_) => 0, None if first => len, None => 0 };  // shorter: a new file began
        let from = from.max(len.saturating_sub(32 << 20));
        let mut text = vec![];
        if f.seek(SeekFrom::Start(from)).is_err() || f.take(len - from).read_to_end(&mut text).is_err() { continue; }
        let whole = text.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
        at.insert(p.clone(), from + whole as u64);
        let name = p.file_name().unwrap().to_string_lossy().trim_end_matches(".log").trim_end_matches("_log").replace("access", "").trim_matches(['.', '-', '_']).to_string();
        let kind = if show(&p).contains("proxy-host") || show(&p).contains("nginx") { "nginx" } else if show(&p).contains("caddy") { "caddy" } else { "web server" };
        let site = if name.is_empty() { kind.to_string() } else { format!("{kind} {name}") };
        let (t, mut n) = (now(), 0);
        for h in String::from_utf8_lossy(&text[..whole]).lines().filter_map(read_line) { count(&site, t, &h, false); n += 1; }
        seen.push((show(&p), n));
    }
    seen
}
/// Containers that never tell of a request are asked less often; nothing is missed, only later.
fn read_containers(last: &mut HashMap<String, (String, u32, u32)>) -> Vec<(String, i64)> {
    let mut seen = vec![];
    let Ok(all) = owners::listed() else { return seen };
    let running: Vec<&J> = all.iter().filter(|c| c["state"] == "running").collect();
    last.retain(|id, _| running.iter().any(|c| c.s("id") == *id));
    for c in running {
        let until = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let e = last.entry(c.s("id")).or_insert_with(|| (until.clone(), 0, 0));
        e.2 += 1;
        if e.0 == until || (e.1 >= 10 && e.2 < 10) { continue; }
        let d = docker::run(&["logs", "--timestamps", "--tail", "50000", "--since", &e.0, "--until", &until, &c.s("id")], None, 30.0);
        (e.0, e.2) = (until, 0);
        if !d.ok() { continue; }
        let site = if c.s("project").is_empty() { c.s("name") } else { c.s("project") };
        let mut n = 0;
        for l in d.out.lines().chain(d.err.lines()) {
            let Some((time, line)) = l.split_once(' ') else { continue };
            let Some(h) = read_line(line) else { continue };
            // DockLiner looks at every app once a minute itself.
            if h.agent.starts_with("DockLiner") || (h.agent.is_empty() && h.method == "GET" && h.path == "/" && inner(&h.ip)) { continue; }
            count(&site, chrono::DateTime::parse_from_rfc3339(time).map(|t| t.timestamp()).unwrap_or_else(|_| now()), &h, false);
            n += 1;
        }
        e.1 = if n > 0 { 0 } else { e.1 + 1 };
        seen.push((c.s("name"), n));
    }
    seen
}
pub fn start() {
    thread("watch requests", || {
        let (mut files, mut containers, mut first) = (HashMap::new(), HashMap::new(), true);
        loop {
            let mut from = read_files(&mut files, first);
            if docker::installed() { from.extend(read_containers(&mut containers)); }
            first = false;
            let mut f = FROM.lock().unwrap();
            for (n, c) in from { match f.iter_mut().find(|x| x.0 == n) { Some(x) => x.1 += c, None => f.push((n, c)) } }
            drop(f);
            if let Err(e) = write_down() { eprintln!("[DockLiner] The requests can't be written down: {e}"); }
            sleep(60.0);
        }
    });
}

// ---------- judging ----------

const FLOOD: i64 = 1200;  // requests of one address in five minutes: four a second, all the time
/// (kind, how bad). 2: an attack, 1: a bot, 0: a visitor.
fn judge(v: &J) -> (&'static str, u8) {
    if v.i("most") >= FLOOD { ("flood", 2) } else if v.i("tries") >= 10 { ("guess", 2) } else if v.i("bad") >= 3 { ("scan", 2) } else if v.i("bad") > 0 { ("probe", 1) } else if robot(&v.s("agent")) { ("robot", 1) } else { ("visitor", 0) }
}
const SUMS: &str = "SUM(s.hits) AS hits, MAX(s.hits) AS most, SUM(s.e4) AS e4, SUM(s.e5) AS e5, SUM(s.bad) AS bad, SUM(s.tries) AS tries, SUM(s.found) AS found, MIN(s.ts) AS first, MAX(s.ts) AS last, MAX(s.agent) AS agent";
fn numbers(mut r: J) -> J { for (_, v) in r.as_object_mut().unwrap() { if v.is_number() || v.as_str().is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())) { *v = store::num(v); } } r }

pub fn report(range: &str) -> Res<J> {
    let (span, t) = (monitor::span(range)?, now());
    let (since, step) = (t - span, (span / 180).max(60) / 60 * 60);
    let points = store::q(&format!("SELECT s.ts - s.ts % {step} AS t, SUM(s.hits) AS hits, SUM(s.e4) AS e4, SUM(s.e5) AS e5, SUM(s.bad) AS bad FROM {} GROUP BY t ORDER BY t", store::between("site", since, t)?), &[])?;
    let sites = store::q(&format!("SELECT n.name AS name, SUM(s.hits) AS hits, SUM(s.e4) AS e4, SUM(s.e5) AS e5, SUM(s.bad) AS bad, MAX(s.hits) AS most FROM {} JOIN mon_name n ON n.id = s.name_id GROUP BY n.id, n.name ORDER BY hits DESC LIMIT 100", store::between("site", since, t)?), &[])?;
    let visits = store::between("visit", since - SLOT, t)?;
    let mut who: Vec<J> = vec![];
    for order in ["SUM(s.bad)", "SUM(s.tries)", "MAX(s.hits)", "SUM(s.hits)"] {
        for r in store::q(&format!("SELECT s.ip AS ip, {SUMS} FROM {visits} GROUP BY s.ip ORDER BY {order} DESC LIMIT 60"), &[])? { if !who.iter().any(|w| w["ip"] == r["ip"]) { who.push(numbers(r)); } }
    }
    for w in &mut who { let (k, l) = judge(w); w["kind"] = json!(k); w["level"] = json!(l); w["inner"] = json!(inner(&w.s("ip"))); }
    who.sort_by_key(|w| (-w.i("level"), -(w.i("bad") * 50 + w.i("tries") * 50 + w.i("hits"))));
    let attackers = who.iter().filter(|w| w.i("level") == 2).count();
    let total = |k: &str| sites.iter().map(|s| s.f(k)).sum::<f64>() as i64;
    let recent: Vec<J> = store::q(&format!("SELECT s.ip AS ip, {SUMS} FROM {} GROUP BY s.ip", store::between("visit", t - 2 * SLOT, t)?), &[])?.into_iter().map(numbers).filter(heavy).collect();
    Ok(json!({"range": range, "from": since, "to": t, "step": step, "columns": ["ts", "hits", "e4", "e5", "bad"], "points": points.iter().map(|r| J::Array(r.as_object().unwrap().values().map(store::num).collect())).collect::<Vec<_>>(),
        "sites": sites.iter().cloned().map(numbers).collect::<Vec<_>>(), "visitors": who.into_iter().take(150).collect::<Vec<_>>(), "attackers": attackers, "now": recent.len(),
        "total": {"hits": total("hits"), "e4": total("e4"), "e5": total("e5"), "bad": total("bad")},
        "sources": FROM.lock().unwrap().iter().filter(|x| x.1 > 0).map(|x| x.0.clone()).collect::<Vec<_>>(), "recorded_since": store::val(&format!("SELECT MIN(s.ts) FROM {}", store::between("site", 0, store::EVER)?), &[])?}))
}
/// Everything that is known of one address.
pub fn visitor(ip: &str, range: &str) -> Res<J> {
    let rows = store::q(&format!("SELECT s.ts AS ts, n.name AS site, s.hits AS hits, s.e4 AS e4, s.bad AS bad, s.tries AS tries, s.found AS found, s.path AS path, s.agent AS agent FROM {} JOIN mon_name n ON n.id = s.name_id WHERE s.ip = ? ORDER BY s.bad DESC, s.ts DESC LIMIT 200", store::between("visit", now() - monitor::span(range)? - SLOT, store::EVER)?), &[json!(ip)])?;
    Ok(json!({"ip": ip, "rows": rows}))
}
/// Worth an alarm. A few tries for a weak spot reach every public server, all day.
fn heavy(v: &J) -> bool { v.i("most") >= FLOOD || v.i("tries") >= 30 || v.i("bad") >= 60 }
/// The attackers of the last ten minutes, for an alert. The usual noise of the internet is left out.
pub fn attack() -> Res<Option<(String, String)>> {
    let rows: Vec<J> = store::q(&format!("SELECT s.ip AS ip, {SUMS} FROM {} GROUP BY s.ip", store::between("visit", now() - 2 * SLOT, store::EVER)?), &[])?.into_iter().map(numbers).collect();
    let worst: Vec<&J> = rows.iter().filter(|v| heavy(v)).collect();
    let all: i64 = rows.iter().map(|v| v.i("bad")).sum();
    let Some(w) = worst.iter().max_by_key(|v| v.i("hits")).copied().or_else(|| if all >= 300 { rows.iter().max_by_key(|v| v.i("bad")) } else { None }) else { return Ok(None) };
    let what = match judge(w).0 { "flood" => format!("{} sent {} requests in 5 minutes", w.s("ip"), w.i("most")), "guess" => format!("{} tried {} logins", w.s("ip"), w.i("tries")), _ => format!("{} looked for weak spots {} times", w.s("ip"), w.i("bad")) };
    Ok(Some(("A bot is attacking this server".into(), format!("{what} in the last minutes. See Requests."))))
}

#[test]
fn lines() {
    let r = |t: &str| { let h = read_line(t).unwrap_or_else(|| panic!("{t}")); (h.ip, h.path, h.code, h.agent) };
    let e = |a: &str, b: &str, c: u16, d: &str| (a.to_string(), b.to_string(), c, d.to_string());
    assert_eq!(r(r#"8.8.8.8 - - [25/Dec/2026:10:00:00 +0000] "GET /.env HTTP/1.1" 404 153 "-" "curl/8.0" "-""#), e("8.8.8.8", "/.env", 404, "curl/8.0"));
    assert_eq!(r(r#"172.18.0.1 - - [25/Dec/2026:10:00:00 +0000] "POST /login HTTP/1.1" 200 5 "https://a.b/" "Mozilla/5.0 (X)" "1.2.3.4, 9.9.9.9""#), e("9.9.9.9", "/login", 200, "Mozilla/5.0 (X)"));
    assert_eq!(r("\x1b[32mINFO\x1b[0m:     5.6.7.8:51234 - \"\x1b[1mGET /a?b=1 HTTP/1.1\x1b[0m\" \x1b[32m200 OK\x1b[0m"), e("5.6.7.8", "/a?b=1", 200, ""));
    assert_eq!(r(r#"{"level":"info","request":{"remote_ip":"7.7.7.7","method":"GET","uri":"/x","headers":{"User-Agent":["Go-http-client/2.0"]}},"status":502}"#), e("7.7.7.7", "/x", 502, "Go-http-client/2.0"));
    assert_eq!(r(r#"[25/Dec/2026:10:00:00 +0000] - 200 200 - GET https a.example "/w" [Client 4.4.4.4] [Length 12] [Gzip -] [Sent-to 10.0.0.2] "Mozilla/5.0" "-""#), e("4.4.4.4", "/w", 200, "Mozilla/5.0"));
    assert_eq!(r(r#"6.6.6.6 - - [25/Dec/2026:10:00:00 +0000] "\x16\x03\x01" 400 157 "-" "-""#), e("6.6.6.6", "(not a web request)", 400, ""));
    assert_eq!(r("::ffff:3.3.3.3 - GET /api/x 304 1.2 ms"), e("3.3.3.3", "/api/x", 304, ""));
    for t in ["hello world", "GET ready for 200 things", "Listening on http://0.0.0.0:80", r#"{"msg":"x","status":200}"#] { assert!(read_line(t).is_none(), "{t}"); }
    let h = |p: &str, c| Hit { ip: "1.1.1.1".into(), method: "GET".into(), path: p.into(), code: c, agent: String::new() };
    assert!(probing(&h("/.git/config", 200)) && probing(&h("/wp-login.php", 404)) && !probing(&h("/wp-login.php", 200)) && !probing(&h("/api/environment", 404)));
}
