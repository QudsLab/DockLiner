//! Projects: their rows, states, files and the operations the pages start.
use crate::{oplog, backup, config, db, deploy, docker, jobs::{self, FINAL}, util::*, web::*};
use serde_json::{json, Value as J};
use std::{collections::HashMap, fs, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Duration, Instant}};
use Who::*;

/// One project. Copies share the same values, so a change made while deploying is seen everywhere.
#[derive(Clone)]
pub struct Project(Arc<Mutex<J>>);
impl Project {
    pub fn get(id: i64) -> Res<Project> { Ok(Project::from(db::main().get("projects", id)?.ok_or(Fail::new(404, "Not found"))?)) }
    pub fn from(row: J) -> Project { Project(Arc::new(Mutex::new(db::shape("projects", row, false)))) }
    pub fn all_of() -> Res<Vec<Project>> { Ok(db::main().q("SELECT * FROM projects ORDER BY id", &[])?.into_iter().map(Project::from).collect()) }
    pub fn all(&self) -> J { self.0.lock().unwrap().clone() }
    pub fn v(&self, k: &str) -> J { self.0.lock().unwrap()[k].clone() }
    pub fn s(&self, k: &str) -> String { self.0.lock().unwrap().s(k) }
    pub fn opt(&self, k: &str) -> Option<String> { self.0.lock().unwrap().opt(k) }
    pub fn i(&self, k: &str) -> i64 { self.0.lock().unwrap().i(k) }
    pub fn id(&self) -> i64 { self.i("id") }
    pub fn name(&self) -> String { self.s("name") }
    pub fn locked(&self) -> bool { self.0.lock().unwrap().b("locked") }
    pub fn list(&self, k: &str) -> Vec<String> { self.v(k).as_array().into_iter().flatten().map(|x| x.as_str().map(String::from).unwrap_or(x.to_string())).collect() }
    pub fn path(&self) -> PathBuf { self.s("deploy_path").into() }
    pub fn file(&self) -> String { self.opt("compose_file").unwrap_or("compose.yml".into()) }
    pub fn mode(&self) -> String { self.opt("command_mode").or(self.opt("deploy_method")).unwrap_or("compose".into()) }
    /// Save some fields, here and in the database.
    pub fn set(&self, values: J) -> Res<()> {
        db::main().update("projects", self.id(), values.clone())?;
        let mut g = self.0.lock().unwrap();
        for (k, v) in values.as_object().into_iter().flatten() { g[k] = v.clone(); }
        Ok(())
    }
    /// The token for its repository: its own, else the first one.
    pub fn token(&self) -> String {
        let d = db::main();
        d.get("access_tokens", self.i("token_id")).ok().flatten().or_else(|| d.one("SELECT * FROM access_tokens ORDER BY id LIMIT 1", &[]).ok().flatten()).map(|t| t.s("token").trim().to_string()).unwrap_or_default()
    }
    /// As the API gives it.
    pub fn out(&self) -> Res<J> {
        let row = db::shape("projects", self.all(), true);
        let mut o = json!({});
        for k in ["id", "name", "github_repo_url", "branch", "deploy_path", "compose_file", "status", "build_status", "last_deployed", "env_vars", "labels", "token_id", "port", "deploy_method", "release_tag", "command_mode", "raw_mode",
                  "direct_command", "source_type", "source_path", "deploy_commands", "build_commands", "locked", "created_at"] { o[k] = row[k].clone(); }
        o["build_status"] = json!(build_status(self.id())?);
        Ok(o)
    }
}

// ---------- states ----------

pub fn build_label(status: &str) -> &'static str { match status { "success" => "build_success", "error" => "build_failed", "stopped" => "build_stopped", _ => "building" } }
pub fn build_status(id: i64) -> Res<String> {
    let r = db::main().val("SELECT status FROM operation_logs WHERE project_id = ? AND op_type IN ('build','deploy','update') ORDER BY id DESC LIMIT 1", &[json!(id)])?;
    Ok(r.as_str().map(build_label).unwrap_or("not_built").into())
}
/// Compose makes its project name from the folder.
pub fn compose_name(folder: &str) -> String { let s: String = folder.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(*c)).collect(); s.trim_start_matches(['_', '-']).into() }
pub fn label(c: &J, name: &str) -> String { c.s("Labels").split(',').find_map(|l| l.strip_prefix(name)?.strip_prefix('=').map(String::from)).unwrap_or_default() }
/// The containers of a project, from the `docker ps` list.
pub fn containers(p: &Project) -> Vec<J> {
    let folder = p.path().file_name().unwrap_or_default().to_string_lossy().into_owned();
    let (path, compose, plain, name) = (posix(&real(p.path())).to_lowercase(), compose_name(&folder), folder.replace('-', "_"), p.name());
    let own = compose_name(&p.s("env_content").lines().filter_map(|l| l.trim().strip_prefix("COMPOSE_PROJECT_NAME=").map(|v| v.trim().trim_matches(['"', '\'']).to_string())).last().unwrap_or_default());
    docker::containers().into_iter().filter(|c| {
        let (dir, proj, names) = (label(c, "com.docker.compose.project.working_dir").replace('\\', "/").to_lowercase(), label(c, "com.docker.compose.project"), c.s("Names"));
        if proj.is_empty() { return names == name || names.contains(&plain); }
        dir == path || proj == compose || (!own.is_empty() && proj == own)
    }).collect()
}
fn state_of(p: &Project) -> (String, Option<J>) {
    let all = containers(p);
    match all.iter().find(|c| c.s("State").eq_ignore_ascii_case("running")).or(all.first()) { None => ("idle".into(), None), Some(c) => {
        let s = c.opt("State").unwrap_or("created".into()).to_lowercase();
        (if s == "exited" || s == "dead" { "stopped".into() } else { s }, Some(c.clone()))
    } }
}
/// Ask Docker, save the state, and give it with the last build.
pub fn sync(p: &Project) -> Res<J> {
    let s = state_of(p).0;
    if p.s("status") != s { p.set(json!({"status": s}))?; }
    Ok(json!({"container_status": s, "build_status": build_status(p.id())?}))
}
/// The list of the Projects page. Without `live` it shows the last saved states and does not ask Docker.
pub fn overview(live: bool) -> Res<Vec<J>> {
    let d = db::main();
    let mut builds = HashMap::new();
    for r in d.q("SELECT project_id, status FROM operation_logs WHERE id IN (SELECT MAX(id) FROM operation_logs WHERE op_type IN ('build','deploy','update') GROUP BY project_id)", &[])? { builds.insert(r.i("project_id"), build_label(&r.s("status"))); }
    Project::all_of()?.iter().map(|p| {
        if live { let s = state_of(p).0; if p.s("status") != s { p.set(json!({"status": s}))?; } }
        Ok(json!({"id": p.id(), "name": p.name(), "labels": p.s("labels"), "repo": p.s("github_repo_url"), "branch": p.s("branch"), "locked": p.locked(), "status": p.opt("status").unwrap_or("idle".into()), "build_status": builds.get(&p.id()).unwrap_or(&"not_built")}))
    }).collect()
}
pub fn status(id: i64) -> Res<J> {
    let p = Project::get(id)?;
    let mut s = sync(&p)?;
    for (k, v) in [("name", json!(p.name())), ("locked", json!(p.locked())), ("path", json!(p.s("deploy_path"))), ("mode", json!(p.opt("command_mode").unwrap_or("compose".into())))] { s[k] = v; }
    Ok(s)
}
fn stats_of(c: &J) -> Option<J> { let id = c.s("ID"); docker::stats().into_iter().find(|s| !id.is_empty() && (s.s("Container") == id || s.s("ID") == id || s.s("Name") == c.s("Names"))) }
fn resources(p: &Project) -> J {
    let mut o = json!({"cpu": null, "ram": null, "ram_total": null, "disk": null, "net": null, "pids": null, "ports": []});
    let ("running", Some(c)) = (state_of(p).0.as_str(), state_of(p).1) else { return o };
    let Some(s) = stats_of(&c) else { return o };
    let mem = s.s("MemUsage");
    let (used, all) = mem.split_once('/').map(|(a, b)| (a.trim(), Some(b.trim()))).unwrap_or((mem.trim(), None));
    let mut ports: Vec<String> = vec![];
    for x in docker::ports(&c.s("ID")) { let t = if x.s("host_port").is_empty() { x.s("container_port") } else { format!("{}→{}", x.s("host_port"), x.s("container_port")) }; if !t.is_empty() && !ports.contains(&t) { ports.push(t); } }
    for (k, v) in [("cpu", s["CPUPerc"].clone()), ("ram", json!(used)), ("ram_total", json!(all)), ("disk", s["BlockIO"].clone()), ("net", s["NetIO"].clone()), ("pids", s["PIDs"].clone()), ("ports", json!(ports))] { o[k] = v; }
    o
}

// ---------- what a folder holds ----------

/// The compose, .env and Dockerfile of a folder, and the list of its files.
pub fn scan(root: &Path) -> J {
    let first = |names: &[&str], needs_text: bool| names.iter().find_map(|n| { let f = root.join(n); if !f.is_file() { return None; } let t = fs::read_to_string(&f).unwrap_or_default(); (!needs_text || !t.is_empty()).then(|| (n.to_string(), t)) });
    let env = first(&[".env", "env", "ENV"], false).unwrap_or_default();
    let example = first(&[".env.example", "env.example", ".env.sample", "env.sample", ".env.template", "env.template"], false).unwrap_or_default();
    let compose = first(&["compose.yml", "compose.yaml", "docker-compose.yml", "docker-compose.yaml"], true);
    let dockerfile = fs::read_to_string(root.join("Dockerfile")).unwrap_or_default();
    let (mut files, mut size) = (vec![], 0);
    for e in walkdir::WalkDir::new(root).into_iter().flatten().filter(|e| e.file_type().is_file()) { files.push(show(e.path().strip_prefix(root).unwrap())); size += e.metadata().map(|m| m.len()).unwrap_or(0); }
    let (name, text) = compose.clone().unwrap_or_default();
    json!({"root": show(root), "env": env.1, "env_path": env.0, "example_env": example.1, "example_env_path": example.0, "dockerfile": dockerfile, "dockerfile_exists": !dockerfile.is_empty(),
        "compose": text, "compose_path": name, "compose_exists": compose.is_some(), "compose_file": compose.map(|c| c.0), "files": files, "size_bytes": size, "repo_name": root.file_name().unwrap_or_default().to_string_lossy()})
}
/// The first port of this server a compose file uses.
pub fn host_port(text: &str) -> Option<i64> {
    let doc: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    let doc: J = serde_json::to_value(doc).ok()?;
    let var = regex::Regex::new(r"\$\{([^}]+)\}").unwrap();
    let fill = |s: &str| var.replace_all(s, |c: &regex::Captures| { let e = &c[1]; e.split_once(":-").or(e.split_once('-')).map(|x| x.1.to_string()).unwrap_or_default() }).into_owned();
    for s in doc["services"].as_object()?.values() { for p in s["ports"].as_array().into_iter().flatten() { match p {
        J::Number(n) => return n.as_i64(),
        J::String(t) => {
            let t = fill(t);
            let b: Vec<&str> = t.split(':').collect();
            let h = if b.len() >= 3 { b[b.len() - 2] } else { b[0] };
            if let Ok(n) = h.split('/').next().unwrap_or("").trim().parse() { return Some(n); }
        }
        J::Object(_) => { let v = if p.has("published") { &p["published"] } else { &p["target"] }; if let Some(n) = v.as_i64().or_else(|| fill(v.as_str()?).parse().ok()) { return Some(n); } }
        _ => {}
    } } }
    None
}

// ---------- making projects ----------

pub fn clean_name(s: &str) -> String { let mut o = String::new(); for c in s.chars() { let c = if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }; if !(c == '_' && o.ends_with('_')) { o.push(c); } } cut(o.trim_matches(['.', '_', '-']), 100) }
/// A name becomes a folder: no path in it, and not taken.
pub fn free_name(name: &str) -> Res<()> {
    if name.is_empty() { return bad("Project name required"); }
    if name.contains(['/', '\\', ':', '\0', '\n']) || name.starts_with('.') || name.starts_with('-') || name.trim() != name { return bad("This name can't be used for a folder"); }
    if db::main().val("SELECT COUNT(*) FROM projects WHERE name = ?", &[json!(name)])? != 0 { return conflict("Project name already exists"); }
    Ok(())
}
pub fn folder_for(name: &str) -> PathBuf { { let d = config::projects_dir(); d.strip_prefix("./").unwrap_or(&d).join(name) } }
/// A new project takes this folder's place: an old one with content is renamed, not deleted. It shows up on the Cleanup page.
pub fn set_aside(folder: &Path) -> Res<()> {
    if fs::read_dir(folder).is_ok_and(|mut d| d.next().is_some()) { fs::rename(folder, folder.with_file_name(format!("{}.old-{}", folder.file_name().unwrap_or_default().to_string_lossy(), chrono::Local::now().format("%Y%m%d-%H%M%S"))))?; } else { remove_tree(folder); }
    Ok(())
}
pub fn insert(mut row: J) -> Res<Project> {
    let base = json!({"github_repo_url": "", "branch": "main", "compose_file": "docker-compose.yml", "status": "idle", "env_vars": {}, "env_content": "", "example_env_content": "", "dockerfile_content": "", "compose_content": "", "labels": "", "token_id": null,
        "deploy_method": "compose", "release_tag": null, "command_mode": "compose", "raw_mode": false, "direct_command": "", "source_type": "github", "source_path": null, "deploy_commands": [], "build_commands": [], "locked": false, "created_at": stamp()});
    for (k, v) in base.as_object().unwrap() { if !row.has(k) { row[k] = v.clone(); } }
    if !row.has("deploy_path") { row["deploy_path"] = json!(show(folder_for(&row.s("name")))); }
    Project::get(db::main().insert("projects", row)?)
}

/// What may be set from outside, and of which kind it is.
const FIELDS: &[(&str, char)] = &[("name", 's'), ("github_repo_url", 's'), ("branch", 's'), ("compose_file", 's'), ("env_vars", 'o'), ("env_content", 's'), ("example_env_content", 's'), ("dockerfile_content", 's'), ("compose_content", 's'), ("labels", 's'),
    ("token_id", 'i'), ("deploy_method", 's'), ("release_tag", 's'), ("command_mode", 's'), ("raw_mode", 'b'), ("direct_command", 's'), ("source_type", 's'), ("source_path", 's'), ("deploy_commands", 'l'), ("build_commands", 'l'), ("locked", 'b')];
fn checked(b: &J) -> Res<J> {
    let mut o = json!({});
    for (k, kind) in FIELDS {
        let Some(v) = b.get(k) else { continue };
        let ok = v.is_null() || match kind { 's' => v.is_string(), 'i' => v.is_i64(), 'b' => v.is_boolean(), 'o' => v.is_object(), _ => v.as_array().is_some_and(|a| a.iter().all(|x| x.is_string())) };
        if !ok { return Err(wrong("body", k, "Input has the wrong type")); }
        o[*k] = v.clone();
    }
    let file = o.s("compose_file");
    if file.starts_with(['/', '-']) || file.contains(':') || file.split(['/', '\\']).any(|x| x == "..") { return Err(wrong("body", "compose_file", "It has to be a file in the project folder")); }
    Ok(o)
}
fn create(r: &Req) -> Answer {
    let mut b = checked(&r.json()?)?;
    let name = b.opt("name").or_else(|| deploy::github(&b.s("github_repo_url")).map(|g| g.1)).unwrap_or_default();
    free_name(&name)?;
    b["name"] = json!(name);
    b["locked"] = json!(false);
    b["github_repo_url"] = json!(b.s("github_repo_url").trim());
    let p = insert(b)?;
    let dir = p.path();
    set_aside(&dir)?;
    let src = p.opt("source_path").map(PathBuf::from).filter(|s| s.exists());
    fs::create_dir_all(&dir)?;
    if let Some(s) = src { copy_tree(&s, &dir)?; }
    for (field, file, mode) in [("env_content", ".env".to_string(), ""), ("compose_content", p.file(), "compose"), ("dockerfile_content", "Dockerfile".into(), "dockerfile"), ("direct_command", "run.sh".into(), "direct")] {
        if let Some(t) = p.opt(field).filter(|_| mode.is_empty() || p.mode() == mode) { fs::write(dir.join(file), t)?; }
    }
    r.audit("project_create", &p.name(), "");
    Ok(p.out()?.into())
}
/// A project from a finished download or a folder, copied as it is.
fn create_from(r: &Req, quick: bool) -> Answer {
    let b = r.json()?;
    let source = if quick { "download".into() } else { need(&b, "source")? };
    let mut row = json!({});
    let (src, mut name) = match source.as_str() {
        "download" | "github" => {
            let d = db::main().get("downloads", b.i("download_id"))?.filter(|d| d.opt("extracted_path").is_some()).ok_or(Fail::new(404, "Download not ready"))?;
            let (o, n, v) = (d.s("owner"), d.s("repo"), d.s("ref"));
            row = json!({"github_repo_url": format!("https://github.com/{o}/{n}.git"), "branch": v, "token_id": d["token_id"]});
            (PathBuf::from(d.s("extracted_path")), if quick { n } else { format!("{o}_{n}_{v}") })
        }
        "local" => { let p = decode(&b.s("path"), false); if p.is_empty() { return bad("Path required"); } let p = PathBuf::from(p); let n = p.file_name().unwrap_or_default().to_string_lossy().into_owned(); (p, n) }
        _ => return bad("Invalid source"),
    };
    if !src.exists() { return if source == "local" { bad("Directory does not exist") } else { missing("Source path missing") }; }
    if let Some(n) = b.opt("name") { name = n; }
    let name = clean_name(name.trim());
    if name.is_empty() { return bad("Could not determine project name"); }
    free_name(&name)?;
    let s = scan(&src);
    if !quick {
        if host_port(&s.s("compose")).is_none() { return bad("No host port declared in docker-compose.yml. Add a ports mapping like '50021:3000'."); }
        let (mode, method) = if s.b("compose_exists") { ("compose", "compose") } else if s.b("dockerfile_exists") { ("dockerfile", "build") } else { ("direct", "direct") };
        row["command_mode"] = json!(mode);
        row["deploy_method"] = json!(method);
    }
    row["compose_file"] = json!(s.opt("compose_file").unwrap_or("docker-compose.yml".into()));
    row["name"] = json!(name);
    row["source_type"] = json!(if quick { "github" } else { &source });
    row["source_path"] = json!(show(&src));
    let p = insert(row)?;
    set_aside(&p.path())?;
    copy_tree(&src, &p.path())?;
    r.audit(if quick { "project_quick_create" } else { "project_direct_create" }, &p.name(), "");
    Ok(p.out()?.into())
}

/// Compose names volumes after the folder. When a project is renamed, keep the old name, or the app would start with new, empty volumes.
fn pin_compose_name(p: &Project) -> Res<()> {
    let dir = p.path();
    if p.opt("command_mode").unwrap_or("compose".into()) != "compose" || !dir.is_dir() { return Ok(()); }
    let env = dir.join(".env");
    let text = if env.is_file() { String::from_utf8_lossy(&fs::read(&env)?).into_owned() } else { p.s("env_content") };
    let has = |t: &str, re: &str| regex::Regex::new(re).unwrap().is_match(t);
    let Ok(compose) = fs::read(dir.join(p.file())) else { return Ok(()) };
    if has(&text, r"(?m)^\s*COMPOSE_PROJECT_NAME\s*=") || has(&String::from_utf8_lossy(&compose), r"(?m)^name\s*:") { return Ok(()); }
    let name = compose_name(&real(&dir).file_name().unwrap_or_default().to_string_lossy());
    if name.is_empty() { return Ok(()); }
    let text = format!("{text}{}COMPOSE_PROJECT_NAME={name}\n", if text.is_empty() || text.ends_with('\n') { "" } else { "\n" });
    fs::write(env, &text)?;
    p.set(json!({"env_content": text}))
}
fn change(r: &Req) -> Answer {
    let p = Project::get(r.id("pid")?)?;
    let mut b = checked(&r.json()?)?;
    let name = b.as_object_mut().unwrap().remove("name").and_then(|v| v.as_str().map(String::from)).filter(|n| *n != p.name());
    if let Some(n) = &name { free_name(n)?; let to = folder_for(n); if to.exists() && real(&to) != real(p.path()) { return conflict(format!("A folder named {n} already exists")); } }
    p.set(b)?;
    if let Some(n) = &name {
        claim(&p, "A rename")?;
        jobs::as_job(&p.id().to_string(), || {
            let to = folder_for(n);
            if p.path().exists() { pin_compose_name(&p)?; fs::rename(p.path(), &to)?; }
            p.set(json!({"name": n, "deploy_path": show(&to)}))
        })?;
    }
    r.audit(if name.is_some() { "project_rename" } else { "project_update" }, &p.name(), "");
    Ok(p.out()?.into())
}
fn remove(r: &Req) -> Answer {
    let p = Project::get(r.id("pid")?)?;
    claim(&p, "A delete")?;
    jobs::as_job(&p.id().to_string(), || {
        if r.arg_b("backup", true) { backup::create(&p, &|_| {}, "deleted", "before the project was deleted").map_err(|e| if e.is_stop() { e } else { Fail::new(409, format!("Not deleted, because the backup failed: {e}")) })?; }
        jobs::shield("deleting the project", || {
            if p.opt("deploy_path").is_some() && real(p.path()) != real(config::projects_dir()) { remove_tree(&p.path()); }
            backup::retire(&p)?;
            db::main().tx(|c| { for t in ["deployments", "operation_logs", "operation_texts", "health_checks"] { c.x(&format!("DELETE FROM {t} WHERE project_id = ?"), &[json!(p.id())])?; } c.x("DELETE FROM projects WHERE id = ?", &[json!(p.id())]) })
        })
    })?;
    r.audit("project_delete", &p.name(), "");
    Ok(ok().into())
}

// ---------- operations ----------

pub fn claim(p: &Project, what: &str) -> Res<()> {
    let id = p.id();
    jobs::claim(&id.to_string(), what, "", "", Some(id)).map_err(|busy| Fail::new(409, format!("{busy} is already running for this project; wait for it to finish or stop it.")))
}
/// The project, when it may be changed.
fn open(r: &Req) -> Res<Project> { let p = Project::get(r.id("pid")?)?; if p.locked() { return Err(Fail::new(423, "Project is locked")); } Ok(p) }
/// Start `f` in the background and tell where its lines can be read.
pub fn launch(p: &Project, what: &str, op: &str, f: impl FnOnce(Project, String) -> Res<()> + Send + 'static) -> Res<J> {
    claim(p, what)?;
    let key = random_hex(4);
    let (p, k) = (p.clone(), key.clone());
    jobs::start(p.id().to_string(), move || f(p, k));
    Ok(json!({"op_key": key, "op_type": op}))
}
fn power(r: &Req, what: &'static str) -> Answer {
    let p = open(r)?;
    claim(&p, &format!("A {what}"))?;
    let (_, out) = jobs::as_job(&p.id().to_string(), || deploy::power(&p, what))?;
    let s = sync(&p)?;
    r.audit(what, &p.name(), "");
    Ok(json!({"status": s["container_status"], "build_status": s["build_status"], "output": out}).into())
}
fn pull(r: &Req) -> Answer {
    let p = open(r)?;
    claim(&p, "A pull")?;
    let lines = Mutex::new(Vec::<String>::new());
    let say = |t: &str| lines.lock().unwrap().push(t.into());
    let out = jobs::as_job(&p.id().to_string(), || { backup::keep_source(&p, &say)?; deploy::pull_latest(&p, &p.token(), &say) });
    let log = lines.into_inner().unwrap();
    Ok(match out {
        Err(e) if e.code == 409 => json!({"status": "stopped", "detail": "Stopped. The app keeps running the version it had.", "log": log}),
        Err(e) => json!({"status": "error", "detail": e.text(), "log": log}),
        Ok(mut o) => { r.audit("pull", &p.name(), ""); o["status"] = json!("success"); o["log"] = json!(log); o }
    }.into())
}
/// Lines of an operation as they come. The browser goes on from the last one it has when this ends.
fn follow(r: &Req) -> Answer {
    let (id, key, mut last) = (r.id("pid")?, r.arg("op_key"), r.arg_i("last_id", 0)?);
    if key.is_empty() { return Err(wrong("query", "op_key", "Field required")); }
    Ok(Resp::stream("text/event-stream; charset=utf-8", move |tx| {
        let end = Instant::now() + Duration::from_secs(600);
        while Instant::now() < end {
            let Ok(rows) = (if last == 0 { oplog::lines(id, &key, 0) } else { db::main().q("SELECT id, line, status FROM operation_logs WHERE project_id = ? AND op_key = ? AND id > ? ORDER BY id", &[json!(id), json!(key), json!(last)]) }) else { return };
            for x in &rows {
                last = x.i("id");
                if !tx.send(format!("id: {last}\ndata: {}\n\n", json!({"line": x["line"], "status": x["status"]}))) { return; }
                if ["success", "error", "stopped"].contains(&x.s("status").as_str()) { tx.send(format!("id: {last}\ndata: {}\n\n", json!({"line": "", "status": x["status"], "done": true}))); return; }
            }
            if rows.is_empty() {
                // It may have ended before `last_id`.
                let done = db::main().val(&format!("SELECT status FROM operation_logs WHERE project_id = ? AND op_key = ? AND status IN {FINAL} ORDER BY id DESC LIMIT 1"), &[json!(id), json!(key)]).unwrap_or(J::Null);
                if !done.is_null() { tx.send(format!("id: {last}\ndata: {}\n\n", json!({"line": "", "status": done, "done": true}))); return; }
                if !tx.send(": keep-alive\n\n") { return; }
            }
            sleep(0.5);
        }
    }))
}
fn operations(r: &Req) -> Answer {
    let rows = db::main().q("SELECT op_key, op_type, MAX(id) AS last_id, MAX(created_at) AS last_at, COUNT(id) AS line_count FROM operation_logs WHERE project_id = ? AND op_key IS NOT NULL GROUP BY op_key, op_type ORDER BY last_id DESC LIMIT ?", &[json!(r.id("pid")?), json!(r.arg_i("limit", 30)?.clamp(1, 500))])?;
    let mut out = vec![];
    for x in rows {
        let s = db::main().val("SELECT status FROM operation_logs WHERE id = ?", &[x["last_id"].clone()])?;
        out.push(json!({"op_key": x["op_key"], "op_type": x["op_type"], "last_at": iso(&x["last_at"]).as_str().map(|t| format!("{t}Z")), "line_count": x.i("line_count") + oplog::packed(r.id("pid")?, &x.s("op_key"))?, "status": s}));
    }
    Ok(J::Array(out).into())
}
fn operation(r: &Req) -> Answer {
    let (id, key) = (r.id("pid")?, r.part("op_key"));
    let kind = db::main().val("SELECT op_type FROM operation_logs WHERE project_id = ? AND op_key = ? LIMIT 1", &[json!(id), json!(key)])?;
    let rows = oplog::lines(id, &key, 0)?;
    let Some(last) = rows.last() else { return missing("Not found") };
    Ok(json!({"op_key": r.part("op_key"), "op_type": kind, "status": last["status"], "line_count": rows.len(), "lines": rows.iter().map(|x| json!({"id": x["id"], "line": x["line"], "status": x["status"], "created_at": iso(&x["created_at"])})).collect::<Vec<_>>()}).into())
}
fn exec(r: &Req) -> Answer {
    let p = open(r)?;
    let cmd = r.form.get("cmd").cloned().ok_or(wrong("body", "cmd", "Field required"))?;
    let (state, c) = state_of(&p);
    let Some(c) = c.filter(|_| state == "running") else { return bad("No running container for this project") };
    let key = format!("exec-{}", random_hex(8));
    let _ = jobs::claim(&key, &format!("A command in {}", p.name()), "command", "", Some(p.id()));
    let d = jobs::as_job(&key, || docker::try_run(&["exec", &c.s("ID"), "sh", "-c", "command -v bash >/dev/null && exec bash -c \"$0\" || exec sh -c \"$0\"", &cmd], None, 60.0))?;
    Ok(json!({"rc": d.rc, "output": d.all()}).into())
}

// ---------- files ----------

/// The path of a file in the project folder; nothing outside of it.
pub fn place(p: &Project, rel: &str) -> Res<PathBuf> { let to = real(p.path().join(rel.trim_start_matches('/'))); if !to.starts_with(real(p.path())) { return bad("Invalid path"); } Ok(to) }
fn files(r: &Req) -> Answer {
    let p = Project::get(r.id("pid")?)?;
    let root = p.path();
    let mut v: Vec<(PathBuf, J)> = walkdir::WalkDir::new(&root).min_depth(1).into_iter().flatten().map(|e| { let m = fs::metadata(e.path()).ok(); let rel = e.path().strip_prefix(&root).unwrap().to_path_buf(); let dir = m.as_ref().is_some_and(|m| m.is_dir());
        (rel.clone(), json!({"path": posix(&rel), "size": m.filter(|m| m.is_file()).map(|m| m.len()).unwrap_or(0), "is_dir": dir})) }).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(json!({"files": v.into_iter().map(|x| x.1).collect::<Vec<_>>()}).into())
}
fn read(r: &Req) -> Answer {
    let (p, rel) = (Project::get(r.id("pid")?)?, r.part("path"));
    let f = place(&p, &rel)?;
    if !f.exists() { return missing("File not found"); }
    if f.is_dir() { return Ok(json!({"path": rel, "is_dir": true}).into()); }
    let b = fs::read(&f)?;
    Ok(json!({"path": rel, "content": String::from_utf8_lossy(&b), "is_dir": false, "size": b.len()}).into())
}
/// Write a file, keeping a copy of what was there. The files DockLiner keeps in the database change with it.
pub fn write(p: &Project, rel: &str, text: &str) -> Res<()> {
    let f = place(p, rel)?;
    if f.is_dir() { return bad("This is a folder"); }
    if f.is_file() && fs::read(&f)? != text.as_bytes() { keep(p, &f, "edit")?; }
    fs::create_dir_all(f.parent().unwrap())?;
    fs::write(&f, text)?;
    mirror(p, rel, Some(text))
}
pub fn mirror(p: &Project, rel: &str, text: Option<&str>) -> Res<()> {
    let t = json!(text.unwrap_or(""));
    match rel.to_lowercase().as_str() {
        "compose.yml" | "compose.yaml" | "docker-compose.yml" | "docker-compose.yaml" if text.is_some() => p.set(json!({"compose_content": t, "compose_file": rel})),
        "dockerfile" => p.set(json!({"dockerfile_content": t})),
        ".env" | "env" => p.set(json!({"env_content": t})),
        _ => Ok(()),
    }
}
pub fn keep(p: &Project, f: &Path, action: &str) -> Res<()> { backup::keep_file(p, f, action).map(|_| ()).map_err(|e| Fail::new(507, format!("Not changed: {e}"))) }
fn put(r: &Req) -> Answer { let (p, rel) = (Project::get(r.id("pid")?)?, r.part("path")); write(&p, &rel, &need(&r.json()?, "content")?)?; r.audit("project_file_update", &format!("{}/{rel}", p.name()), ""); Ok(ok().into()) }
fn post(r: &Req) -> Answer {
    let (p, rel) = (Project::get(r.id("pid")?)?, r.part("path"));
    let (f, text) = (place(&p, &rel)?, need(&r.json()?, "content")?);
    if f.exists() { return conflict("Already exists"); }
    fs::create_dir_all(f.parent().unwrap())?;
    fs::write(f, text)?;
    r.audit("project_file_create", &format!("{}/{rel}", p.name()), "");
    Ok(ok().into())
}
fn mkdir(r: &Req) -> Answer {
    let (p, rel) = (Project::get(r.id("pid")?)?, r.part("path"));
    let f = place(&p, &rel)?;
    if f.exists() { return conflict("Already exists"); }
    fs::create_dir_all(f)?;
    r.audit("project_folder_create", &format!("{}/{rel}", p.name()), "");
    Ok(ok().into())
}
fn delete_file(r: &Req) -> Answer {
    let (p, rel) = (Project::get(r.id("pid")?)?, r.part("path"));
    let f = place(&p, &rel)?;
    if !f.exists() { return missing("Not found"); }
    if f == real(p.path()) { return bad("Invalid path"); }
    keep(&p, &f, "delete")?;
    if f.is_dir() { fs::remove_dir_all(f)?; } else { fs::remove_file(f)?; }
    r.audit("project_file_delete", &format!("{}/{rel}", p.name()), "");
    Ok(ok().into())
}
/// Both paths of a move or a copy, checked.
pub fn from_to(p: &Project, from: &str, to: &str) -> Res<(PathBuf, PathBuf)> {
    let (a, b) = (place(p, from)?, place(p, to)?);
    if !a.exists() { return missing("Source not found"); }
    if a == real(p.path()) || b.starts_with(&a) && a != b { return bad("Invalid path"); }
    if b.exists() { return conflict("Destination already exists"); }
    fs::create_dir_all(b.parent().unwrap())?;
    Ok((a, b))
}
fn relocate(r: &Req, copy: bool) -> Answer {
    let (p, b) = (Project::get(r.id("pid")?)?, r.json()?);
    let (from, to) = (need(&b, "source")?, need(&b, "destination")?);
    let (x, y) = from_to(&p, &from, &to)?;
    if !copy { fs::rename(x, y)?; } else if x.is_dir() { copy_tree(&x, &y)?; } else { copy_file(&x, &y)?; }
    r.audit(if copy { "project_file_copy" } else { "project_file_move" }, &format!("{}: {from} -> {to}", p.name()), "");
    Ok(ok().into())
}

fn deployments(r: &Req, limit: i64) -> Answer { Ok(J::Array(db::main().rows("deployments", "WHERE project_id = ? ORDER BY timestamp DESC LIMIT ?", &[json!(r.id("pid")?), json!(limit)])?).into()) }
/// Build or deploy while the request waits, kept as a deployment.
fn at_once(r: &Req, build: bool) -> Answer {
    let p = open(r)?;
    claim(&p, if build { "A build" } else { "A deploy" })?;
    let key = random_hex(4);
    let run = jobs::as_job(&p.id().to_string(), || if build { deploy::build(p.clone(), &key, &p.token()) } else { deploy::deploy(p.clone(), &key, &p.token()) });
    let mut lines: Vec<String> = db::main().q("SELECT line FROM operation_logs WHERE op_key = ? ORDER BY id", &[json!(key)])?.iter().map(|x| x.s("line")).collect();
    let (what, status) = (if build { "build" } else { "deploy" }, if run.is_ok() { "success" } else { "error" });
    if let Err(e) = &run { lines.push(format!("ERROR: {e}")); jobs::Log { project: Some(p.id()), op_type: what.into(), op_key: key }.end("error", &e.text()); }
    let id = db::main().insert("deployments", json!({"project_id": p.id(), "timestamp": stamp(), "status": status, "logs": lines.join("\n")}))?;
    Ok(json!({"deployment_id": id, "status": status}).into())
}

pub fn routes(r: &mut Routes) {
    r.add("GET", "/api/overview/projects", User, |r| Ok(json!({"projects": overview(r.arg_b("live", true))?}).into()));
    r.add("GET", "/api/overview/projects/{pid}", User, |r| Ok(status(r.id("pid")?)?.into()));
    r.add("GET", "/api/projects", User, |_| { let mut o = vec![]; for p in Project::all_of()? { sync(&p)?; o.push(p.out()?); } Ok(J::Array(o).into()) });
    r.add("POST", "/api/projects", User, create);
    r.add("POST", "/api/projects/quick-create", User, |r| create_from(r, true));
    r.add("POST", "/api/projects/direct-create", User, |r| create_from(r, false));
    r.add("GET", "/api/projects/{pid}", User, |r| Ok(Project::get(r.id("pid")?)?.out()?.into()));
    r.add("PATCH", "/api/projects/{pid}", User, change);
    r.add("DELETE", "/api/projects/{pid}", User, remove);
    r.add("POST", "/api/projects/{pid}/build-stream", User, |r| { let p = open(r)?; r.audit("build", &p.name(), ""); Ok(launch(&p, "A build", "build", |p, k| { let t = p.token(); deploy::build(p, &k, &t) })?.into()) });
    r.add("POST", "/api/projects/{pid}/deploy-stream", User, |r| { let p = open(r)?; r.audit("deploy", &p.name(), ""); Ok(launch(&p, "A deploy", "deploy", |p, k| { let t = p.token(); deploy::deploy(p, &k, &t) })?.into()) });
    r.add("POST", "/api/projects/{pid}/update-stream", User, |r| { let (p, force) = (open(r)?, r.arg_b("force", false)); let o = launch(&p, "An update", "update", move |p, k| { let t = p.token(); deploy::update(p, &k, &t, force, None, true) })?; r.audit("pull_rebuild", &p.name(), ""); Ok(o.into()) });
    r.add("POST", "/api/projects/{pid}/start-stream", User, |r| { let p = open(r)?; let o = launch(&p, "A start", "start", |p, k| deploy::start(p, &k, false))?; r.audit("start_stream", &p.name(), ""); Ok(o.into()) });
    r.add("POST", "/api/projects/{pid}/restart-stream", User, |r| { let p = open(r)?; let o = launch(&p, "A restart", "restart", |p, k| deploy::start(p, &k, true))?; r.audit("restart_stream", &p.name(), ""); Ok(o.into()) });
    r.add("POST", "/api/projects/{pid}/pull", User, pull);
    r.add("POST", "/api/projects/{pid}/build", User, |r| at_once(r, true));
    r.add("POST", "/api/projects/{pid}/deploy", User, |r| at_once(r, false));
    r.add("POST", "/api/projects/{pid}/start", User, |r| power(r, "start"));
    r.add("POST", "/api/projects/{pid}/stop", User, |r| power(r, "stop"));
    r.add("POST", "/api/projects/{pid}/restart", User, |r| power(r, "restart"));
    r.add("POST", "/api/projects/{pid}/lock", User, |r| { Project::get(r.id("pid")?)?.set(json!({"locked": true}))?; Ok(json!({"locked": true}).into()) });
    r.add("POST", "/api/projects/{pid}/unlock", User, |r| { Project::get(r.id("pid")?)?.set(json!({"locked": false}))?; Ok(json!({"locked": false}).into()) });
    r.add("POST", "/api/projects/{pid}/exec", User, exec);
    r.add("GET", "/api/projects/{pid}/current-build", User, |r| {
        let d = db::main();
        let Some(x) = d.one("SELECT * FROM operation_logs WHERE project_id = ? AND op_type = 'build' ORDER BY id DESC LIMIT 1", &[json!(Project::get(r.id("pid")?)?.id())])? else { return Ok(json!({"exists": false}).into()) };
        let n = d.val("SELECT COUNT(*) FROM operation_logs WHERE project_id = ? AND op_key = ?", &[x["project_id"].clone(), x["op_key"].clone()])?;
        Ok(json!({"exists": true, "op_key": x["op_key"], "status": x["status"], "last_at": iso(&x["created_at"]), "line_count": n.as_i64().unwrap_or(0) + oplog::packed(x.i("project_id"), &x.s("op_key"))?}).into())
    });
    r.add("GET", "/api/projects/{pid}/op-log", User, follow);
    r.add("GET", "/api/projects/{pid}/operations", User, operations);
    r.add("GET", "/api/projects/{pid}/operations/{op_key}", User, operation);
    r.add("DELETE", "/api/projects/{pid}/operations/{op_key}", User, |r| { oplog::delete(Project::get(r.id("pid")?)?.id(), &r.part("op_key"))?; Ok(ok().into()) });
    r.add("GET", "/api/projects/{pid}/deploy-preview", User, |r| Ok(json!({"commands": deploy::preview(&Project::get(r.id("pid")?)?, false)}).into()));
    r.add("GET", "/api/projects/{pid}/build-preview", User, |r| Ok(json!({"commands": deploy::preview(&Project::get(r.id("pid")?)?, true)}).into()));
    r.add("GET", "/api/projects/{pid}/deployments", User, |r| deployments(r, 1000));
    r.add("GET", "/api/projects/{pid}/deploy-logs", User, |r| deployments(r, r.arg_i("limit", 50)?));
    r.add("GET", "/api/projects/{pid}/logs", User, |r| { let p = Project::get(r.id("pid")?)?; Ok(json!({"logs": docker::compose_logs(&p.path(), &p.s("compose_file"), r.arg_i("tail", 200)?.clamp(1, 20000))}).into()) });
    r.add("GET", "/api/projects/{pid}/stats", User, |r| {
        let p = Project::get(r.id("pid")?)?;
        let na = |s: &Option<J>, k: &str| s.as_ref().and_then(|s| s.opt(k)).unwrap_or("N/A".into());
        Ok(json!({"containers": containers(&p).iter().map(|c| { let s = stats_of(c); json!({"name": c["Names"], "cpu": na(&s, "CPUPerc"), "mem": na(&s, "MemUsage"), "mem_pct": na(&s, "MemPerc"), "net_io": na(&s, "NetIO"), "block_io": na(&s, "BlockIO")}) }).collect::<Vec<_>>()}).into())
    });
    r.add("GET", "/api/projects/{pid}/files-changed", User, |r| { let p = Project::get(r.id("pid")?)?; Ok(json!({"changed": deploy::deployed(&p).is_some_and(|f| f != deploy::fingerprint(&p))}).into()) });
    r.add("GET", "/api/projects/{pid}/resources", User, |r| Ok(resources(&Project::get(r.id("pid")?)?).into()));
    r.add("GET", "/api/projects/{pid}/timeline", User, |r| {
        let (id, d) = (r.id("pid")?, db::main());
        let pick = |rows: Vec<J>, k: [&str; 3]| rows.into_iter().map(|x| json!({k[0]: x[k[0]], k[1]: x[k[1]], k[2]: x[k[2]]})).collect::<Vec<_>>();
        Ok(json!({"deployments": pick(d.rows("deployments", "WHERE project_id = ? ORDER BY timestamp DESC LIMIT 50", &[json!(id)])?, ["id", "timestamp", "status"]), "events": pick(d.rows("audit_logs", "WHERE target = ? ORDER BY timestamp DESC LIMIT 50", &[json!(id.to_string())])?, ["action", "timestamp", "user"])}).into())
    });
    r.add("GET", "/api/projects/{pid}/files", User, files);
    r.add("POST", "/api/projects/{pid}/files/move", User, |r| relocate(r, false));
    r.add("POST", "/api/projects/{pid}/files/copy", User, |r| relocate(r, true));
    r.add("GET", "/api/projects/{pid}/files/{*path}", User, read);
    r.add("PUT", "/api/projects/{pid}/files/{*path}", User, put);
    r.add("POST", "/api/projects/{pid}/files/{*path}", User, post);
    r.add("DELETE", "/api/projects/{pid}/files/{*path}", User, delete_file);
    r.add("POST", "/api/projects/{pid}/mkdir/{*path}", User, mkdir);

    // ---------- backups ----------
    r.add("GET", "/api/projects/{pid}/backups", User, |r| { let id = Project::get(r.id("pid")?)?.id(); Ok(json!({"auto": backup::auto(id), "keep": backup::keep_count(), "backups": backup::list(id), "files": backup::file_history(id, "")}).into()) });
    r.add("POST", "/api/projects/{pid}/backups", User, |r| { let (p, note) = (open(r)?, format!("by {}", r.user)); let o = launch(&p, "A backup", "backup", move |p, k| backup::operation(p, &k, "backup", &note))?; r.audit("project_backup", &p.name(), ""); Ok(o.into()) });
    r.add("PUT", "/api/projects/{pid}/backups/auto", User, |r| { let (p, on) = (open(r)?, r.arg_b("on", false)); if r.arg("on").is_empty() { return Err(wrong("query", "on", "Field required")); } backup::set_auto(p.id(), on)?; r.audit("project_backup_auto", &format!("{}: {}", p.name(), if on { "on" } else { "off" }), ""); Ok(json!({"auto": on}).into()) });
    r.add("POST", "/api/projects/{pid}/backups/{bid}/restore", User, |r| {
        let (p, b) = (open(r)?, r.part("bid"));
        backup::meta(&backup::home(p.id()), &b)?;
        let id = b.clone();
        let o = launch(&p, "A restore", "restore", move |p, k| backup::operation(p, &k, "restore", &id))?;
        r.audit("project_restore", &format!("{}: {b}", p.name()), "");
        Ok(o.into())
    });
    r.add("DELETE", "/api/projects/{pid}/backups/{bid}", User, |r| { let (p, b) = (open(r)?, r.part("bid")); claim(&p, "A backup delete")?; jobs::as_job(&p.id().to_string(), || backup::delete(p.id(), &b))?; r.audit("project_backup_delete", &format!("{}: {b}", p.name()), ""); Ok(ok().into()) });
    r.add("POST", "/api/projects/{pid}/file-history/{fid}/restore", User, |r| { let p = open(r)?; let f = backup::restore_file(&p, &r.part("fid")).map_err(|e| Fail::new(409, e.text()))?; r.audit("project_file_restore", &format!("{}/{f}", p.name()), ""); Ok(json!({"path": f}).into()) });
    r.add("GET", "/api/deleted-projects", User, |_| Ok(json!({"projects": backup::deleted()}).into()));
    r.add("POST", "/api/deleted-projects/{key}/restore", User, |r| {
        let (p, id) = backup::revive(&r.part("key")).map_err(|e| Fail::new(409, e.text()))?;
        r.audit("project_undelete", &p.name(), "");
        let mut o = launch(&p, "A restore", "restore", move |p, k| backup::operation(p, &k, "restore", &id))?;
        o["project_id"] = json!(p.id());
        Ok(o.into())
    });
    r.add("DELETE", "/api/deleted-projects/{key}", User, |r| { backup::purge(&r.part("key"))?; r.audit("deleted_project_purge", &r.part("key"), ""); Ok(ok().into()) });
}

#[test]
fn names_and_ports() {
    assert_eq!(clean_name("a b//c_"), "a_b_c");
    assert_eq!(compose_name("_My.App-2"), "myapp-2");
    assert_eq!(host_port("services:\n  a:\n    ports: ['127.0.0.1:${P:-8080}:80']"), Some(8080));
    assert_eq!(host_port("services:\n  a:\n    ports:\n    - target: 80\n      published: '91'"), Some(91));
    assert_eq!(host_port("services: {}"), None);
}
