//! The pages, from the templates in app/templates. Most come without data and load it as JSON.
use crate::{auth, config, db, docker, util::*, web::*};
use minijinja::{value::{Value as V, ValueKind}, AutoEscape, Environment, Output, State};
use serde_json::{json, Value as J};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, path::Path, sync::{Mutex, OnceLock}, time::SystemTime};
use Who::*;

const GROUPS: &[(&str, &str, &str, &[(&str, &str, &str)])] = &[
    ("overview", "Overview", "space_dashboard", &[("/", "Dashboard", "space_dashboard"), ("/monitor", "Monitor", "monitoring"), ("/timeline", "Timeline", "timeline"), ("/requests", "Requests", "travel_explore"), ("/alerts", "Alerts", "notifications")]),
    ("projects", "Projects", "deployed_code", &[("/projects", "Projects", "folder"), ("/projects/add", "Add project", "add_box"), ("/downloads", "Downloads", "cloud_download")]),
    ("docker", "Docker", "stacks", &[("/hub", "Containers", "view_in_ar"), ("/images", "Images", "layers")]),
    ("server", "Server", "dns", &[("/files", "Files", "folder_open"), ("/logs", "Logs", "article"), ("/cleanup", "Cleanup", "cleaning_services")]),
    ("settings", "Settings", "settings", &[("/settings", "Settings", "settings"), ("/settings/database", "Database", "database"), ("/settings/config", "Config", "tune")]),
];
/// The groups, with the link of `path` marked: the longest address it begins with.
fn nav(path: String) -> V {
    let here = GROUPS.iter().flat_map(|g| g.3).map(|l| l.0).filter(|h| path == *h || (*h != "/" && path.starts_with(&format!("{h}/")))).max_by_key(|h| h.len()).unwrap_or("");
    let groups: Vec<J> = GROUPS.iter().map(|(id, label, icon, links)| json!({"id": id, "label": label, "icon": icon, "current": links.iter().any(|l| l.0 == here),
        "links": links.iter().map(|(h, t, i)| json!({"href": h, "title": t, "icon": i, "active": *h == here})).collect::<Vec<_>>()})).collect();
    let current = groups.iter().find(|g| g["current"] == true).unwrap_or(&groups[0]).clone();
    V::from_serialize(json!({"groups": groups, "current": current}))
}
/// A link browsers may keep for good: the version in it follows the content.
fn static_url(name: String) -> String {
    static SEEN: Mutex<Option<HashMap<String, (SystemTime, String)>>> = Mutex::new(None);
    let path = Path::new("app/static").join(&name);
    let Ok(at) = fs::metadata(&path).and_then(|m| m.modified()) else { return format!("/static/{name}") };
    let mut g = SEEN.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.get(&name).is_none_or(|x| x.0 != at) { m.insert(name.clone(), (at, hex(&Sha256::digest(fs::read(&path).unwrap_or_default()))[..10].into())); }
    format!("/static/{name}?v={}", m[&name].1)
}

fn escape(out: &mut impl std::fmt::Write, s: &str) -> std::fmt::Result {
    for c in s.chars() { match c { '&' => out.write_str("&amp;")?, '<' => out.write_str("&lt;")?, '>' => out.write_str("&gt;")?, '"' => out.write_str("&#34;")?, '\'' => out.write_str("&#39;")?, c => out.write_char(c)? } }
    Ok(())
}
fn text(v: &V) -> String { match v.kind() { ValueKind::Undefined => String::new(), ValueKind::None => "None".into(), ValueKind::Bool => if v.is_true() { "True".into() } else { "False".into() }, _ => v.to_string() } }
fn print(out: &mut Output, state: &State, v: &V) -> Result<(), minijinja::Error> {
    let r = if v.is_safe() || state.auto_escape() != AutoEscape::Html { out.write_str(&text(v)) } else { escape(out, &text(v)) };
    r.map_err(|e| minijinja::Error::new(minijinja::ErrorKind::WriteFailure, e.to_string()))
}
fn environment() -> &'static Environment<'static> {
    static E: OnceLock<Environment<'static>> = OnceLock::new();
    E.get_or_init(|| {
        let mut e = Environment::new();
        e.set_loader(minijinja::path_loader("app/templates"));
        e.set_formatter(print);
        e.set_unknown_method_callback(|s, v, name, args| match (name, v.as_str()) {
            ("strftime", Some(t)) => Ok(V::from(cut(t, 16))),
            _ => minijinja_contrib::pycompat::unknown_method_callback(s, v, name, args),
        });
        for n in ["e", "escape"] { e.add_filter(n, |v: V| { if v.is_safe() { return v; } let mut o = String::new(); let _ = escape(&mut o, &text(&v)); V::from_safe_string(o) }); }
        e.add_function("static_url", static_url);
        e.add_function("nav", nav);
        e
    })
}
pub fn render(r: &Req, name: &str, mut data: J) -> Answer {
    let cookies: HashMap<&str, String> = [("dockliner-theme", r.cookie("dockliner-theme")), ("dockliner_user", String::new())].into_iter().filter(|c| !c.1.is_empty()).collect();
    data["request"] = json!({"url": {"path": r.path}, "query_params": r.query, "cookies": cookies});
    environment().get_template(name).and_then(|t| t.render(V::from_serialize(&data))).map(Resp::html).map_err(|e| Fail::new(500, format!("{name}: {e:#}")))
}

pub fn tokens() -> Res<Vec<J>> { db::main().q("SELECT * FROM access_tokens ORDER BY id", &[]) }
fn project(r: &Req) -> Res<J> { db::main().get("projects", r.id("pid")?)?.map(|p| db::shape("projects", p, false)).ok_or(Fail::new(404, "Project not found")) }

pub fn routes(r: &mut Routes) {
    macro_rules! plain { ($($path:literal $file:literal)*) => { $( r.add("GET", $path, User, |r| render(r, $file, json!({}))); )* } }
    r.add("GET", "/login", Anyone, |r| render(r, "login.html", json!({})));
    r.add("GET", "/logout", Anyone, |r| render(r, "login.html", json!({})));
    plain! { "/" "dashboard.html" "/projects" "projects.html" "/settings/database" "settings_database.html" "/settings/config" "settings_config.html" "/logs" "system_logs.html" "/hub" "hub.html"
             "/images" "images.html" "/monitor" "monitor.html" "/timeline" "timeline.html" "/requests" "requests.html" "/alerts" "alerts.html" "/files" "files.html" "/cleanup" "cleanup.html" }
    // From here, not /static: a worker only covers the pages below its own address.
    r.add("GET", "/sw.js", Anyone, |_| Ok(Resp::new(200, "text/javascript; charset=utf-8", fs::read("app/static/sw.js")?).head("cache-control", "no-cache")));
    r.add("GET", "/projects/add", User, |r| render(r, "project_add.html", json!({"tokens": tokens()?})));
    r.add("GET", "/projects/setup", User, setup);
    r.add("GET", "/downloads", User, |r| render(r, "downloads.html", json!({"downloads": crate::downloads::list()?})));
    r.add("GET", "/settings", User, |r| render(r, "settings.html", json!({"tokens": tokens()?, "sec": {"containers_checked": 0, "issues": [], "score": 100}, "version": {"current": "", "latest": "", "has_update": false, "url": null},
        "git_info": crate::upgrade::info(), "app_version": config::VERSION})));
    r.add("GET", "/projects/{pid}", User, |r| { let p = project(r)?; let b = crate::projects::build_status(p.i("id"))?;
        render(r, "project_detail.html", json!({"tokens": tokens()?, "container_status": p.opt("status").unwrap_or("idle".into()), "build_status": b, "project": p})) });
    r.add("GET", "/projects/{pid}/editor", User, |r| render(r, "project_editor.html", json!({"project": project(r)?})));
    r.add("GET", "/projects/{pid}/logs", User, |r| {
        let p = db::main().get("projects", r.id("pid")?)?.unwrap_or(J::Null);
        let l = if p.is_null() { String::new() } else { docker::compose_logs(Path::new(&p.s("deploy_path")), &p.s("compose_file"), 200) };
        render(r, "logs.html", json!({"project": p, "logs": l}))
    });
    r.add("GET", "/migration", User, |r| { let ops = db::PENDING.read().unwrap().clone(); render(r, "migration.html", json!({"count": ops.len(), "ops": ops})) });
    // ---------- login ----------
    r.add("POST", "/api/login", Anyone, |r| {
        let b = r.json()?;
        let (user, pass) = (need(&b, "user")?, need(&b, "pass")?);
        logs(r, "ATTEMPT", &user, "");
        if !auth::allow(&format!("login:{}", r.ip), 5, 60) {
            r_audit(r, "login_denied", &user, "rate limited"); logs(r, "FAILURE", &user, " reason=rate_limited");
            return Err(Fail::new(429, "Too many login attempts. Try again in a minute."));
        }
        if !auth::verify(&user, &pass) { r_audit(r, "login_failed", &user, ""); logs(r, "FAILURE", &user, " reason=invalid_credentials"); return Err(Fail::new(401, "Invalid credentials")); }
        logs(r, "SUCCESS", &user, "");
        crate::logs::audit("login", &user, "", &user, &r.ip, &r.agent());
        Ok(signed_in(r, &user, json!({"ok": true, "user": user})))
    });
    r.add("POST", "/api/logout", Anyone, |r| {
        if !r.user.is_empty() { r.audit("logout", &r.user, ""); }
        let gone = "=\"\"; Max-Age=0; Path=/; SameSite=lax";
        Ok(Resp::from(ok()).head("set-cookie", &format!("dockliner_user{gone}")).head("set-cookie", &format!("dockliner_login{gone}")))
    });
}
/// An answer with the cookies of a login.
pub fn signed_in(r: &Req, user: &str, v: J) -> Resp {
    let more = format!("; Max-Age={}; Path=/; SameSite=lax{}", auth::MAX_AGE, if r.https { "; Secure" } else { "" });
    Resp::from(v).head("set-cookie", &format!("dockliner_user=\"{}\"; HttpOnly{more}", auth::session(user))).head("set-cookie", &format!("dockliner_login=1{more}"))
}
fn logs(r: &Req, what: &str, user: &str, more: &str) { crate::logs::login(what, user, &r.ip, &r.agent(), more); }
fn r_audit(r: &Req, action: &str, user: &str, more: &str) { crate::logs::audit(action, user, more, "", &r.ip, &r.agent()); }

fn setup(r: &Req) -> Answer {
    let (source, path, id) = (r.arg_or("source", "github"), decode(&r.arg("path"), false), r.arg_i("download_id", 0)?);
    if !["github", "local", "download"].contains(&source.as_str()) { return bad("Invalid source"); }
    let (mut root, mut url) = (None, None);
    if source == "local" {
        if path.is_empty() { return bad("Path required"); }
        if !Path::new(&path).exists() { return bad("Directory does not exist"); }
        root = Some(path.clone());
    } else {
        let d = if id > 0 { db::main().get("downloads", id)?.filter(|d| d.opt("extracted_path").is_some()) } else { None };
        if d.is_none() && source == "download" { return missing("Download not ready"); }
        if let Some(d) = d { url = Some(format!("https://github.com/{}/{}.git", d.s("owner"), d.s("repo"))); root = d.opt("extracted_path"); }
    }
    let mut scan = root.as_ref().map(|p| crate::projects::scan(Path::new(p))).unwrap_or(json!({}));
    scan["file_map"] = root.as_ref().map(|p| file_map(Path::new(p), &scan["files"])).unwrap_or(json!({}));
    if let Some(u) = url { scan["clone_url"] = json!(u); }
    render(r, "project_setup.html", json!({"source": source, "path": path, "download_id": id, "source_path": root.unwrap_or(path.clone()), "scan_json": scan.to_string(), "tokens": tokens()?}))
}
/// The contents of the files the setup page can switch between.
fn file_map(root: &Path, files: &J) -> J {
    let mut out = json!({});
    for f in files.as_array().into_iter().flatten().filter_map(|f| f.as_str()) {
        let l = f.to_lowercase().replace('\\', "/");
        let name = l.rsplit('/').next().unwrap_or("");
        if !(l.ends_with("compose.yml") || l.ends_with("compose.yaml") || ["dockerfile", ".env", "env", ".env.example", ".env.sample", ".env.template"].contains(&name)) { continue; }
        let p = real(root.join(f));
        if !p.starts_with(real(root)) { continue; }
        if let Ok(b) = fs::read(&p) { out[f] = json!(String::from_utf8_lossy(&b)); }
    }
    out
}
