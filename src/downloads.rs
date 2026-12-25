//! Sources from GitHub: the lists the pages show, downloads, and clearing away what nobody needs.
use crate::{config, db, jobs, logs, net, projects::{self, Project}, util::*, web::*};
use md5::Md5;
use serde_json::{json, Value as J};
use sha2::{Digest, Sha256};
use std::{collections::{HashMap, HashSet}, fs, io::{Read, Write}, path::{Path, PathBuf}, sync::Mutex, time::{Duration, Instant}};
use Who::*;

fn row(id: i64) -> Res<J> { db::main().get("downloads", id)?.ok_or(Fail::new(404, "Download not found")) }
fn public(d: &J) -> J {
    let d = db::shape("downloads", d.clone(), true);
    let mut o = json!({});
    for k in ["id", "token_id", "owner", "repo", "ref", "status", "size_bytes", "total_bytes", "error_message", "download_path", "extracted_path", "md5_hash", "sha256_hash", "created_at", "updated_at"] { o[k] = d[k].clone(); }
    o
}
pub fn create(token: i64, owner: &str, repo: &str, version: &str) -> Res<i64> {
    db::main().insert("downloads", json!({"token_id": token, "owner": owner, "repo": repo, "ref": version, "status": "pending", "size_bytes": 0, "error_message": "", "created_at": stamp(), "updated_at": stamp()}))
}
/// Do the download; gives its row. When it fails, the row says why.
pub fn fetch(id: i64, token: &str) -> Res<J> {
    let d = row(id)?;
    let name = format!("{}_{}_{}_{}", d.s("owner"), d.s("repo"), d.s("ref"), chrono::Local::now().format("%Y%m%d_%H%M%S")).replace(['/', '\\', ':', ' '], "_");
    let base = config::downloads_dir().join(&name);
    let zip = config::downloads_dir().join(format!("{name}.zip"));
    let r = get(id, &d, token, &base, &zip);
    if let Err(e) = r {
        remove_tree(&base);
        remove_tree(&zip);
        db::main().update("downloads", id, json!({"status": "error", "error_message": if e.is_stop() { "Stopped".into() } else { e.text() }, "updated_at": stamp()}))?;
        return Err(e);
    }
    row(id)
}
fn get(id: i64, d: &J, token: &str, base: &Path, zip: &Path) -> Res<()> {
    let main = db::main();
    fs::create_dir_all(config::downloads_dir())?;
    main.update("downloads", id, json!({"status": "downloading", "download_path": show(zip), "updated_at": stamp()}))?;
    let mut q = net::agent().get(&format!("https://api.github.com/repos/{}/{}/zipball/{}", d.s("owner"), d.s("repo"), d.s("ref"))).set("Accept", "application/vnd.github.v3+json");
    if !token.is_empty() { q = q.set("Authorization", &format!("Bearer {token}")); }
    let a = q.call().map_err(net::said)?;
    let total = a.header("content-length").and_then(|v| v.parse::<u64>().ok());
    main.update("downloads", id, json!({"total_bytes": total}))?;
    let (mut from, mut to) = (a.into_reader(), fs::File::create(zip)?);
    let (mut h5, mut h2, mut size, mut b, mut told) = (Md5::new(), Sha256::new(), 0u64, vec![0u8; 64 << 10], Instant::now());
    loop {
        jobs::check()?;
        let n = from.read(&mut b)?;
        if n == 0 { break; }
        to.write_all(&b[..n])?;
        h5.update(&b[..n]);
        h2.update(&b[..n]);
        size += n as u64;
        if told.elapsed() > Duration::from_secs(1) { told = Instant::now(); main.update("downloads", id, json!({"size_bytes": size, "updated_at": stamp()}))?; }
    }
    drop(to);
    main.update("downloads", id, json!({"size_bytes": size, "md5_hash": hex(&h5.finalize()), "sha256_hash": hex(&h2.finalize())}))?;
    jobs::check()?;
    unpack(zip, base)?;
    let _ = fs::remove_file(zip);
    main.update("downloads", id, json!({"status": "done", "extracted_path": show(base), "updated_at": stamp()}))?;
    Ok(())
}
/// GitHub puts everything into one folder named after the commit; that folder is left out.
fn unpack(zip: &Path, base: &Path) -> Res<()> {
    let broken = |e: zip::result::ZipError| Fail::new(500, format!("Downloaded archive is corrupt: {e}"));
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(fs::File::open(zip)?)).map_err(broken)?;
    fs::create_dir_all(base)?;
    for i in 0..z.len() {
        jobs::check()?;
        let mut f = z.by_index(i).map_err(broken)?;
        let Some(rel) = f.enclosed_name() else { continue };
        let rel: PathBuf = rel.components().skip(1).collect();
        if rel.as_os_str().is_empty() { continue; }
        let to = base.join(rel);
        if f.is_dir() { fs::create_dir_all(to)?; continue; }
        fs::create_dir_all(to.parent().unwrap())?;
        std::io::copy(&mut f, &mut fs::File::create(&to)?)?;
        #[cfg(unix)] if let Some(m) = f.unix_mode().filter(|m| m & 0o111 != 0) { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&to, fs::Permissions::from_mode(m & 0o755)); }
    }
    Ok(())
}
fn start(r: &Req) -> Answer {
    let b = r.json()?;
    let (t, o, n, v) = (b.i("token_id"), b.s("owner"), b.s("repo"), b.s("ref"));
    if t == 0 || o.is_empty() || n.is_empty() || v.is_empty() { return bad("Missing token_id, owner, repo, or ref"); }
    let token = db::main().get("access_tokens", t)?.ok_or(Fail::new(404, "Token not found"))?.s("token");
    let id = create(t, &o, &n, &v)?;
    let key = format!("download-{id}");
    let _ = jobs::claim(&key, &format!("The download of {o}/{n}"), "download", &key, None);
    jobs::start(key, move || { let _ = fetch(id, token.trim()); Ok(()) });
    Ok(json!({"download_id": id, "status": "pending", "owner": o, "repo": n, "ref": v}).into())
}

// ---------- the list ----------

/// Which of the usual files a folder has.
fn holds(p: Option<&Path>) -> J {
    let Some(p) = p.filter(|p| p.exists()) else { return json!({"exists": false, "compose_file": null, "dockerfile_exists": false, "env_exists": false, "example_env_exists": false}) };
    let any = |n: &[&str]| n.iter().find(|n| fs::metadata(p.join(n)).is_ok_and(|m| m.len() > 0)).map(|n| n.to_string());
    json!({"exists": true, "compose_file": any(&["compose.yml", "compose.yaml", "docker-compose.yml", "docker-compose.yaml"]), "dockerfile_exists": any(&["Dockerfile"]).is_some(), "env_exists": any(&[".env", "env", "ENV"]).is_some(),
        "example_env_exists": any(&[".env.example", "env.example", ".env.sample", "env.sample", ".env.template", "env.template"]).is_some()})
}
fn with(mut o: J, more: J) -> J { for (k, v) in more.as_object().unwrap() { o[k] = v.clone(); } o }
/// The folder below downloads/ a path is in.
fn top_folder(p: &str) -> Option<String> { real(p).strip_prefix(real(config::downloads_dir())).ok()?.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()) }
fn folders() -> Vec<PathBuf> { let mut v: Vec<PathBuf> = fs::read_dir(config::downloads_dir()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir() && !["_git", ".upload"].contains(&p.file_name().unwrap().to_str().unwrap_or(""))).collect(); v.sort(); v }
/// Downloads, and folders beside them that nothing tracks.
pub fn list() -> Res<Vec<J>> {
    let (mut out, mut known) = (vec![], HashSet::new());
    for d in db::main().q("SELECT * FROM downloads ORDER BY created_at DESC, id DESC", &[])? {
        let p = d.s("extracted_path");
        let top = top_folder(&p).unwrap_or_else(|| Path::new(&p).file_name().unwrap_or_default().to_string_lossy().into_owned());
        if !p.is_empty() { known.insert(top.clone()); }
        let mut o = with(public(&d), holds((!p.is_empty()).then_some(Path::new(&p))));
        o["folder_name"] = json!(if p.is_empty() { String::new() } else { top });
        out.push(o);
    }
    for f in folders() {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        if known.contains(&name) { continue; }
        let sub: Vec<PathBuf> = fs::read_dir(&f)?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        let at = if sub.len() == 1 && ["compose.yml", "compose.yaml", "docker-compose.yml", "docker-compose.yaml", "Dockerfile"].iter().any(|n| sub[0].join(n).exists()) { sub[0].clone() } else { f.clone() };
        out.push(with(json!({"id": null, "token_id": null, "owner": "", "repo": at.file_name().unwrap().to_string_lossy(), "ref": "", "folder_name": name, "status": "untracked", "size_bytes": folder_size(&at), "total_bytes": null, "error_message": "",
            "download_path": null, "extracted_path": show(&at), "md5_hash": null, "sha256_hash": null, "created_at": null, "updated_at": null}), holds(Some(&at))));
    }
    Ok(out)
}
/// The row with what the setup page needs from its folder.
fn detail(d: &J) -> J {
    let o = public(d);
    let Some(p) = d.opt("extracted_path") else { return o };
    with(with(o, projects::scan(Path::new(&p))), json!({"download_id": d["id"], "status": d["status"], "size_bytes": d["size_bytes"], "total_bytes": d["total_bytes"]}))
}
fn delete(id: i64) -> Res<()> {
    let d = row(id)?;
    jobs_stop(id);
    let root = real(config::downloads_dir());
    for p in [d.s("extracted_path"), d.s("download_path")] {
        // Only what lies in downloads/, and not what a project still uses.
        if p.is_empty() || real(&p) == root || !real(&p).starts_with(&root) || used(&protected()?, Path::new(&p)) { continue; }
        remove_tree(Path::new(&p));
        if let Some(t) = top_folder(&p).filter(|t| !t.starts_with('_') && !t.starts_with('.')) { let t = root.join(t); if fs::read_dir(&t).is_ok_and(|mut r| r.next().is_none()) { remove_tree(&t); } }
    }
    db::main().delete("downloads", id)?;
    Ok(())
}
fn jobs_stop(id: i64) { if let Some(j) = jobs::get(&format!("download-{id}")) { j.stop("the user"); for _ in 0..50 { if jobs::get(&j.key).is_none() { break; } sleep(0.1); } } }

// ---------- clearing away ----------

/// What projects depend on: never deleted, nor anything above it.
fn protected() -> Res<Vec<PathBuf>> { Ok(Project::all_of()?.iter().flat_map(|p| [p.opt("source_path"), p.opt("deploy_path")]).flatten().map(real).collect()) }
fn used(keep: &[PathBuf], p: &Path) -> bool { let p = real(p); keep.iter().any(|k| k.starts_with(&p) || p.starts_with(k)) }
fn age(p: &Path) -> i64 { fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs() as i64).unwrap_or(0) }
fn size(p: &Path) -> u64 { if p.is_file() { fs::metadata(p).map(|m| m.len()).unwrap_or(0) } else { folder_size(p) } }
fn seconds_since(t: &str) -> i64 { chrono::NaiveDateTime::parse_from_str(&cut(t, 19), "%Y-%m-%d %H:%M:%S").map(|t| (chrono::Utc::now().naive_utc() - t).num_seconds()).unwrap_or(0) }

static LAST: Mutex<Option<J>> = Mutex::new(None);
/// Delete (or with `dry` only list) what is left of downloads: failed or stuck ones, older copies of the same
/// version that no project uses, forgotten archives and git copies of deleted projects. Only inside
/// downloads/. Two more kinds only when they are switched on in .env.
pub fn clean(dry: bool) -> J {
    static ONE: Mutex<()> = Mutex::new(());
    let Ok(_one) = ONE.try_lock() else { return json!({"skipped": "cleanup already running"}) };
    let mut removed: Vec<J> = vec![];
    if let Err(e) = clean_into(dry, &mut removed) { return json!({"error": e.text(), "removed": removed}); }
    let freed: i64 = removed.iter().map(|r| r.i("bytes")).sum();
    let out = json!({"removed": removed, "count": removed.len(), "freed_bytes": freed, "dry_run": dry, "ran_at": iso(&json!(stamp())).as_str().unwrap().to_string() + "Z"});
    if !dry {
        if !removed.is_empty() { logs::system("cleanup", "info", &format!("auto-cleanup removed {} item(s), freed {freed} bytes", removed.len()), "", None); }
        *LAST.lock().unwrap() = Some(out.clone());
    }
    out
}
fn clean_into(dry: bool, removed: &mut Vec<J>) -> Res<()> {
    let (root, keep, main) = (real(config::downloads_dir()), protected()?, db::main());
    if !root.exists() { return Ok(()); }
    let days = config::num("DOWNLOAD_RETENTION_DAYS", 0);
    let rows = main.q("SELECT * FROM downloads ORDER BY created_at DESC, id DESC", &[])?;
    let mut newest = HashSet::new();
    for d in &rows {
        let old = seconds_since(&d.opt("updated_at").unwrap_or(d.s("created_at")));
        let reason = match d.s("status").as_str() {
            "error" if old > 3600 => "failed download".to_string(),
            "pending" | "downloading" if old > 6 * 3600 => "stuck download".into(),
            "done" if !newest.insert((d.s("owner"), d.s("repo"), d.s("ref"))) => "superseded by a newer copy".into(),
            "done" if days > 0 && old > days * 86400 => format!("unused for {days}+ days"),
            _ => continue,
        };
        let paths: Vec<PathBuf> = [d.opt("extracted_path"), d.opt("download_path")].into_iter().flatten().map(PathBuf::from).collect();
        if paths.iter().any(|p| used(&keep, p) || real(p) == root || !real(p).starts_with(&root)) { continue; }
        removed.push(json!({"name": format!("{}/{}@{}", d.s("owner"), d.s("repo"), d.s("ref")), "reason": reason, "bytes": paths.iter().map(|p| size(p)).sum::<u64>(), "id": d["id"]}));
        if !dry { for p in &paths { remove_tree(p); } main.delete("downloads", d.i("id"))?; }
    }
    // Files and folders nothing tracks.
    let gone: HashSet<i64> = removed.iter().map(|r| r.i("id")).collect();
    let tracked: Vec<PathBuf> = rows.iter().filter(|d| !gone.contains(&d.i("id"))).flat_map(|d| [d.opt("extracted_path"), d.opt("download_path")]).flatten().map(real).collect();
    let ids: HashSet<i64> = main.q("SELECT id FROM projects", &[])?.iter().map(|r| r.i("id")).collect();
    let git = root.join("_git");
    for e in fs::read_dir(&root)?.flatten().chain(fs::read_dir(&git).into_iter().flatten().flatten()).map(|e| e.path()) {
        let name = e.file_name().unwrap().to_string_lossy().into_owned();
        if e == git || used(&keep, &e) || tracked.iter().any(|t| t.starts_with(real(&e))) { continue; }
        let reason = if name == ".upload" { if age(&e) < 86400 { continue; } "broken off uploads" }
            else if e.is_file() { if !name.to_lowercase().ends_with(".zip") || age(&e) < 3600 { continue; } "leftover archive" }
            else if e.parent() == Some(&git) {
                // "<project id>_owner_repo". The copy a project uses is protected above; one it moved away from stays a day.
                let Ok(id) = name.split('_').next().unwrap_or("").parse::<i64>() else { continue };
                let there = ids.contains(&id);
                if age(&e) < if there { 86400 } else { 3600 } { continue; }
                if there { "git copy no longer used by its project" } else { "git copy of a deleted project" }
            }
            else if config::flag("CLEANUP_UNTRACKED_FOLDERS", false) && age(&e) > 86400 { "untracked folder" } else { continue };
        removed.push(json!({"name": name, "reason": reason, "bytes": size(&e)}));
        if !dry { remove_tree(&e); }
    }
    Ok(())
}
pub fn keep_clean() {
    if !config::flag("AUTO_CLEANUP", true) { return; }
    thread("cleanup", || { sleep(90.0); loop { clean(false); sleep(3600.0); } });
}

// ---------- the Cleanup page ----------

/// Size of everything inside, remembered for a few minutes: a big folder takes long.
fn known_size(p: &Path) -> u64 {
    static SEEN: Mutex<Option<HashMap<PathBuf, (Instant, u64)>>> = Mutex::new(None);
    if let Some((t, s)) = SEEN.lock().unwrap().as_ref().and_then(|m| m.get(p).copied()) { if t.elapsed().as_secs() < 300 { return s; } }
    let s = folder_size(p);
    SEEN.lock().unwrap().get_or_insert_with(HashMap::new).insert(p.into(), (Instant::now(), s));
    s
}
fn describe(kind: &str, p: &Path, sizes: bool) -> J {
    let r = real(p);
    let s = if sizes { known_size(&r) } else { 0 };
    let at = fs::metadata(&r).and_then(|m| m.modified()).map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%dT%H:%M:%S%.6f").to_string()).unwrap_or_default();
    json!({"type": kind, "path": show(&r), "name": p.file_name().unwrap_or_default().to_string_lossy(), "size_bytes": s, "size": human(s as f64), "modified_at": at})
}
/// Project folders no project uses.
pub fn loose_projects(sizes: bool) -> Res<Vec<J>> {
    let own: Vec<PathBuf> = Project::all_of()?.iter().filter_map(|p| p.opt("deploy_path")).map(real).collect();
    let mut v: Vec<PathBuf> = fs::read_dir(config::projects_dir()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir() && !own.iter().any(|o| o.starts_with(real(p)))).collect();
    v.sort();
    Ok(v.iter().map(|p| describe("project", p, sizes)).collect())
}
/// Download folders without a row.
pub fn loose_downloads(sizes: bool) -> Res<Vec<J>> {
    let own: HashSet<String> = db::main().q("SELECT extracted_path FROM downloads WHERE extracted_path IS NOT NULL", &[])?.iter().filter_map(|d| top_folder(&d.s("extracted_path"))).collect();
    Ok(folders().iter().filter(|p| !own.contains(p.file_name().unwrap().to_str().unwrap_or(""))).map(|p| describe("download", p, sizes)).collect())
}
fn cleanup(_: &Req) -> Answer {
    let (p, d) = (loose_projects(true)?, loose_downloads(true)?);
    let total: i64 = p.iter().chain(&d).map(|x| x.i("size_bytes")).sum();
    Ok(json!({"total_count": p.len() + d.len(), "total_size": human(total as f64), "total_size_bytes": total, "projects": p, "downloads": d}).into())
}
/// Delete folders of the Cleanup page: only ones that are still on its list.
fn cleanup_bulk(r: &Req) -> Answer {
    let b = r.json()?;
    let (mut deleted, mut errors) = (0, vec![]);
    let loose: Vec<J> = loose_projects(false)?.into_iter().chain(loose_downloads(false)?).collect();
    for i in b["items"].as_array().into_iter().flatten() {
        let found = loose.iter().find(|x| x["type"] == i["type"] && x["name"] == i["name"]).map(|x| PathBuf::from(x.s("path")));
        if let Some(p) = found { remove_tree(&p); if !p.exists() { deleted += 1; continue; } }
        errors.push(format!("{}/{}", i.s("type"), i.s("name")));
    }
    r.audit("cleanup_bulk", &format!("deleted={deleted} failed={}", errors.len()), "");
    Ok(json!({"deleted": deleted, "failed": errors.len(), "errors": errors}).into())
}

// ---------- GitHub lists ----------

fn token(id: Option<i64>) -> Res<String> {
    let d = db::main();
    let t = match id { Some(i) => d.get("access_tokens", i)?.ok_or(Fail::new(404, "Token not found"))?, None => d.one("SELECT * FROM access_tokens ORDER BY id LIMIT 1", &[])?.ok_or(Fail::new(404, "No token configured"))? };
    Ok(t.s("token").trim().into())
}
fn orgs(r: &Req) -> Answer {
    let (id, d) = (r.id("tid")?, db::main());
    let t = token(Some(id))?;
    let me = net::github("user", &t)?.0;
    let old = d.one("SELECT * FROM github_cache WHERE token_id = ? AND endpoint = 'orgs'", &[json!(id)])?;
    let list = match old.as_ref().filter(|o| seconds_since(&o.s("created_at")) < 600).map(|o| parsed(&o["payload_json"], json!([]))) { Some(v) => v, None => {
        let v = net::github("user/orgs?per_page=100", &t)?.0;
        let keep = json!({"token_id": id, "endpoint": "orgs", "payload_json": v.to_string(), "created_at": stamp()});
        match &old { Some(o) => { d.update("github_cache", o.i("id"), keep)?; } None => { d.insert("github_cache", keep)?; } }
        v
    } };
    let saved: Vec<String> = d.q("SELECT org_login FROM saved_orgs WHERE token_id = ?", &[json!(id)])?.iter().map(|s| s.s("org_login")).collect();
    let show = |o: &J, kind: &str| json!({"login": o["login"], "type": kind, "avatar_url": o["avatar_url"], "saved": saved.contains(&o.s("login"))});
    Ok(J::Array(std::iter::once(show(&me, "user")).chain(list.as_array().into_iter().flatten().map(|o| show(o, "org"))).collect()).into())
}
/// Repositories of an account the token can see.
pub fn repos_of(org: &str, t: &str) -> Res<(Vec<J>, String)> {
    let me = net::github("user", t)?.0.s("login");
    let list = |p: String| net::github(&p, t).map(|(v, s)| (v.as_array().cloned().unwrap_or_default(), s));
    if org.is_empty() || org.eq_ignore_ascii_case(&me) { return list("user/repos?per_page=100&sort=updated&affiliation=owner,collaborator,organization_member".into()); }
    let o = encode(org);
    // The list of an organisation also has private ones when the token belongs to a member.
    match list(format!("orgs/{o}/repos?per_page=100&sort=updated")) { Ok(r) if !r.0.is_empty() => Ok(r), _ => Ok(list(format!("users/{o}/repos?per_page=100&sort=updated")).unwrap_or_default()) }
}
fn repos(r: &Req) -> Answer {
    let org = r.arg("org");
    if org.is_empty() { return Err(wrong("query", "org", "Field required")); }
    let (all, scopes) = repos_of(&org, &token(Some(r.id("tid")?))?)?;
    let out: Vec<J> = all.iter().map(|x| json!({"id": x["id"], "name": x["name"], "full_name": x["full_name"], "description": x.s("description"), "private": x["private"], "html_url": x["html_url"], "clone_url": x["clone_url"], "default_branch": x["default_branch"],
        "stargazers_count": x.i("stargazers_count"), "language": x.s("language"), "updated_at": x["updated_at"]})).collect();
    let scopes: Vec<&str> = scopes.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    Ok(json!({"has_private": out.iter().any(|x| x["private"] == true), "count": out.len(), "repos": out, "repo_scope_ok": scopes.contains(&"repo") || scopes.contains(&"repo:read"), "scopes": scopes}).into())
}
fn of_repo(r: &Req, what: &str) -> Res<Vec<J>> { Ok(net::github(&format!("repos/{}/{}/{what}?per_page=100", encode(&r.part("owner")), encode(&r.part("repo"))), &token(None)?)?.0.as_array().cloned().unwrap_or_default()) }

pub fn routes(r: &mut Routes) {
    r.add("GET", "/api/github/token/{tid}/orgs", User, orgs);
    r.add("GET", "/api/github/token/{tid}/repos", User, repos);
    r.add("GET", "/api/github/users/{name}", User, |r| {
        let n = r.part("name");
        match net::github(&format!("users/{}", encode(&n)), &token(None)?) {
            Ok((d, _)) => Ok(json!({"login": d["login"], "type": d.opt("type").unwrap_or("user".into()), "avatar_url": d["avatar_url"], "name": d.opt("name").unwrap_or(d.s("login")), "public_repos": d.i("public_repos"), "html_url": d["html_url"], "found": true}).into()),
            Err(e) if e.text().starts_with("HTTP 404") => Ok(json!({"found": false, "login": n}).into()),
            Err(e) => Err(e),
        }
    });
    r.add("GET", "/api/github/repos/{owner}/{repo}/branches", User, |r| Ok(J::Array(of_repo(r, "branches")?.iter().map(|b| json!({"name": b["name"], "commit_sha": cut(&b["commit"].s("sha"), 7)})).collect()).into()));
    r.add("GET", "/api/github/repos/{owner}/{repo}/releases", User, |r| Ok(J::Array(of_repo(r, "releases")?.iter().map(|x| json!({"id": x["id"], "tag_name": x["tag_name"], "name": x["name"], "published_at": x["published_at"], "prerelease": x["prerelease"], "draft": x["draft"], "body": cut(&x.s("body"), 200)})).collect()).into()));
    r.add("POST", "/api/github/download", User, start);
    r.add("GET", "/api/github/download/{id}", User, |r| Ok(detail(&row(r.id("id")?)?).into()));
    r.add("DELETE", "/api/github/download/{id}", User, |r| { delete(r.id("id")?)?; Ok(ok().into()) });
    r.add("GET", "/api/github/downloads", User, |r| Ok(J::Array(db::main().q("SELECT * FROM downloads ORDER BY created_at DESC LIMIT ?", &[json!(r.arg_i("limit", 50)?)])?.iter().map(detail).collect()).into()));
    r.add("GET", "/api/downloads", User, |_| Ok(json!({"downloads": list()?}).into()));
    r.add("GET", "/api/downloads/{id}", User, |r| { let d = row(r.id("id")?)?; let p = d.s("extracted_path"); Ok(with(public(&d), holds((!p.is_empty()).then_some(Path::new(&p)))).into()) });
    r.add("DELETE", "/api/downloads/{id}", User, |r| { delete(r.id("id")?)?; Ok(ok().into()) });
    r.add("DELETE", "/api/downloads/folder/{name}", User, |r| {
        let n = r.part("name");
        let p = config::downloads_dir().join(&n);
        if n.contains(['/', '\\']) || n.starts_with('.') || n.starts_with('_') { return bad("Invalid folder name"); }
        if !p.is_dir() || used(&protected()?, &p) { return missing("Folder not found or could not be deleted"); }
        remove_tree(&p);
        Ok(ok().into())
    });
    r.add("GET", "/api/downloads-cleanup", User, |_| Ok(with(clean(true), json!({"last_run": *LAST.lock().unwrap(), "auto": config::flag("AUTO_CLEANUP", true), "retention_days": config::num("DOWNLOAD_RETENTION_DAYS", 0)})).into()));
    r.add("POST", "/api/downloads-cleanup", User, |r| { let o = clean(false); r.audit("downloads_cleanup", &format!("{} item(s)", o.i("count")), ""); Ok(o.into()) });
    r.add("GET", "/api/cleanup", User, cleanup);
    r.add("POST", "/api/cleanup/bulk", User, cleanup_bulk);
    r.add("GET", "/api/overview/folders", User, |_| Ok(json!({"folders": loose_projects(true)?.iter().map(|o| json!({"name": o["name"], "type": o["type"], "path": o["path"], "size": o["size"]})).collect::<Vec<_>>()}).into()));
}
