//! Getting the source, building it and exchanging the running version.
use crate::{backup::{self, Guard}, db, docker, jobs::{self, Log}, projects::Project, util::*};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Map, Value as J};
use sha1::{Digest, Sha1};
use std::{collections::BTreeSet, fs, io::Read, path::{Path, PathBuf}, sync::Mutex};

pub type Say<'a> = &'a dyn Fn(&str);

/// Written into each deploy folder: which files came from the source, so that a sync copies only what
/// changed and deletes only files the source removed, never data the app itself wrote there.
pub const MANIFEST: &str = ".dockliner-manifest.json";

pub fn sha1(p: &Path) -> std::io::Result<String> {
    let (mut f, mut h, mut b) = (fs::File::open(p)?, Sha1::new(), vec![0u8; 256 << 10]);
    loop { let n = f.read(&mut b)?; if n == 0 { return Ok(hex(&h.finalize())); } h.update(&b[..n]); }
}
fn mtime(m: &fs::Metadata) -> i64 { m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i64).unwrap_or(0) }
fn write_if_changed(p: &Path, text: &str) -> Res<()> { if fs::read(p).is_ok_and(|b| b == text.as_bytes()) { return Ok(()); } Ok(fs::write(p, text)?) }

// ---------- source ----------

/// Owner and name of https://github.com/owner/repo(.git)
pub fn github(url: &str) -> Option<(String, String)> {
    let rest = url.trim().split_once("://")?.1;
    let (host, path) = rest.split_once('/')?;
    if !host.eq_ignore_ascii_case("github.com") { return None; }
    let p: Vec<&str> = path.split(['?', '#']).next()?.split('/').filter(|x| !x.is_empty()).collect();
    Some((p.first()?.to_string(), p.get(1)?.replace(".git", "")))
}
fn source_of(p: &Project) -> Res<(String, String, String)> {
    let (o, r) = github(&p.s("github_repo_url")).ok_or_else(|| Fail::new(500, format!("invalid github repo url: {}", p.s("github_repo_url"))))?;
    Ok((o, r, p.opt("branch").or(p.opt("release_tag")).unwrap_or("main".into())))
}
fn token_id(p: &Project) -> Res<i64> { Ok(match p.i("token_id") { 0 => db::main().val("SELECT MIN(id) FROM access_tokens", &[])?.as_i64().unwrap_or(0), t => t }) }

/// The source of a GitHub project: what it has, a finished download of the same version, or a new one.
fn github_source(p: &Project, token: &str) -> Res<PathBuf> {
    if let Some(s) = p.opt("source_path") { if Path::new(&s).exists() { return Ok(s.into()); } }
    let (o, r, v) = source_of(p)?;
    let have = db::main().one("SELECT * FROM downloads WHERE owner = ? AND repo = ? AND `ref` = ? AND status = 'done' ORDER BY created_at DESC LIMIT 1", &[json!(o), json!(r), json!(v)])?;
    let d = match have { Some(d) => d, None => { let id = crate::downloads::create(token_id(p)?, &o, &r, &v)?; crate::downloads::fetch(id, token)? } };
    match d.opt("extracted_path") { Some(s) if Path::new(&s).exists() => Ok(s.into()), _ => Err(Fail::new(500, "github source download missing")) }
}
/// Download the newest snapshot. The one before goes when no other project uses it.
fn new_snapshot(p: &Project, token: &str, say: Say) -> Res<()> {
    let (o, r, v) = source_of(p)?;
    say(&format!("[PULL] downloading latest {o}/{r}@{v} ..."));
    let id = crate::downloads::create(token_id(p)?, &o, &r, &v)?;
    let d = crate::downloads::fetch(id, token).map_err(|e| if e.is_stop() { e } else { Fail::new(500, format!("download failed: {e}")) })?;
    say(&format!("[PULL] snapshot ready ({})", human(d.f("size_bytes"))));
    set_source(p, &d.s("extracted_path"))
}
fn set_source(p: &Project, new: &str) -> Res<()> {
    let old = p.s("source_path");
    if old == new { return Ok(()); }
    p.set(json!({"source_path": new}))?;
    let d = db::main();
    if !old.is_empty() && d.val("SELECT COUNT(*) FROM projects WHERE source_path = ?", &[json!(old)])? == 0 && real(&old) != real(crate::config::downloads_dir()) && inside(&old, crate::config::downloads_dir()) {
        d.x("DELETE FROM downloads WHERE extracted_path = ?", &[json!(old)])?;
        remove_tree(Path::new(&old));
    }
    Ok(())
}

/// The login for private repositories goes through the environment: it never lands in .git/config or in `ps`.
fn git_env(token: &str) -> Vec<(String, String)> {
    // No stored credentials: there is nobody to answer a helper that asks.
    let mut c = vec![("credential.helper".to_string(), String::new())];
    if !token.is_empty() { c.push(("http.https://github.com/.extraheader".into(), format!("AUTHORIZATION: basic {}", B64.encode(format!("x-access-token:{token}"))))); }
    let mut e = vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()), ("GCM_INTERACTIVE".into(), "never".into()), ("GIT_CONFIG_COUNT".into(), c.len().to_string())];
    for (i, (k, v)) in c.into_iter().enumerate() { e.push((format!("GIT_CONFIG_KEY_{i}"), k)); e.push((format!("GIT_CONFIG_VALUE_{i}"), v)); }
    e
}
pub fn git(args: &[&str], cwd: &Path, token: &str, timeout: f64) -> Res<String> {
    let cmd: Vec<String> = std::iter::once("git").chain(args.iter().copied()).map(String::from).collect();
    let d = jobs::run_in(&cmd, Some(cwd), timeout, None, &git_env(token))?;
    if d.ok() { return Ok(d.out.trim().into()); }
    let all = if d.err.trim().is_empty() { d.out } else { d.err };
    Err(Fail::new(500, all.trim().lines().last().map(String::from).unwrap_or(format!("git {} failed", args[0]))))
}

/// Keep one small git copy per project and fetch only what is new.
fn git_pull(p: &Project, token: &str, say: Say) -> Res<J> {
    let (o, r, v) = source_of(p)?;
    if v.starts_with('-') { return bad("invalid branch name"); }
    let dir = real(crate::config::downloads_dir()).join("_git").join(format!("{}_{o}_{r}", p.id()));
    // If the saved token is refused, once more without it: enough for a public repository.
    let network = |args: &[&str], cwd: &Path| match git(args, cwd, token, 600.0) {
        Err(e) if !e.is_stop() && !token.is_empty() && ["authentication", "401", "403", "could not read username"].iter().any(|k| e.text().to_lowercase().contains(k)) => {
            say("[PULL] the saved GitHub token was rejected; retrying without it (works for public repos)");
            if args[0] == "clone" { remove_tree(&dir); }
            git(args, cwd, "", 600.0)
        }
        r => r,
    };
    let (old, new);
    if !dir.join(".git").exists() {
        let up = dir.parent().unwrap();
        fs::create_dir_all(up)?;
        remove_tree(&dir);
        say(&format!("[PULL] first run: shallow clone of {o}/{r}@{v}"));
        if let Err(e) = network(&["clone", "--depth", "1", "--branch", &v, "--single-branch", &format!("https://github.com/{o}/{r}.git"), &show(&dir)], up) {
            if e.is_stop() { remove_tree(&dir); }  // half a clone can't be fetched into later
            return Err(e);
        }
        new = git(&["rev-parse", "HEAD"], &dir, "", 60.0)?;
        old = String::new();
    } else {
        old = git(&["rev-parse", "HEAD"], &dir, "", 60.0)?;
        say(&format!("[PULL] git fetch {v} (downloads only what changed)"));
        if let Err(e) = network(&["fetch", "--depth", "1", "--force", "origin", &v], &dir) {
            if e.is_stop() { for f in fs::read_dir(dir.join(".git"))?.flatten().filter(|f| f.path().extension().is_some_and(|x| x == "lock")) { let _ = fs::remove_file(f.path()); } }
            return Err(e);
        }
        new = jobs::shield("updating the source files", || -> Res<String> {
            let new = git(&["rev-parse", "FETCH_HEAD"], &dir, "", 60.0)?;
            if new != old { git(&["reset", "--hard", "FETCH_HEAD"], &dir, "", 600.0)?; git(&["clean", "-fdxq"], &dir, "", 600.0)?; }
            Ok(new)
        })?;
    }
    let subject = git(&["log", "-1", "--format=%s"], &dir, "", 60.0)?;
    let (a, b) = (cut(&old, 7), cut(&new, 7));
    say(&if old == new { format!("[PULL] already at the latest commit {b} ({subject})") } else { format!("[PULL] {} -> {b}: {subject}", if a.is_empty() { "new" } else { &a }) });
    set_source(p, &show(&dir))?;
    Ok(json!({"changed": old != new, "from": a, "to": b}))
}

/// Fetch the newest source and put only the changed files into the deploy folder. "changed" is false
/// when nothing is different, so that a rebuild can be left out.
pub fn pull_latest(p: &Project, token: &str, say: Say) -> Res<J> {
    let mut out = json!({"changed": false});
    let kind = p.s("source_type");
    if kind == "github" && p.opt("github_repo_url").is_some() {
        if docker::which("git").is_none() { say("[PULL] git is not installed; downloading the full archive instead"); new_snapshot(p, token, say)?; }
        else { match git_pull(p, token, say) {
            Ok(v) => out = v,
            Err(e) if e.is_stop() => return Err(e),
            Err(e) => { say(&format!("[PULL] git fetch failed ({e}); downloading the full archive instead")); new_snapshot(p, token, say)?; }
        } }
    } else if let (true, Some(src)) = (["local", "download"].contains(&kind.as_str()), p.opt("source_path")) {
        let src = PathBuf::from(src);
        if src.join(".git").exists() {
            let before = git(&["rev-parse", "HEAD"], &src, "", 60.0).unwrap_or_default();
            say("$ git pull --ff-only");
            say(&git(&["pull", "--ff-only"], &src, token, 180.0).map_err(|e| if e.is_stop() { e } else { Fail::new(500, format!("git pull failed: {e}")) })?);
            out["from"] = json!(cut(&before, 7));
            out["to"] = json!(cut(&git(&["rev-parse", "HEAD"], &src, "", 60.0).unwrap_or_default(), 7));
        } else { say("[PULL] source folder is not a git repo; syncing files as they are"); }
    }
    if let Some(s) = sync(p, token)? {
        say(&format!("[SYNC] {} file(s) updated, {} removed, {} tracked", s["copied"], s["removed"], s["total"]));
        for (k, v) in s.as_object().unwrap() { out[k] = v.clone(); }
        out["changed"] = json!(out.b("changed") || s.i("copied") > 0 || s.i("removed") > 0);
    }
    write_edited(p)?;
    Ok(out)
}

pub fn manifest(folder: &Path) -> Map<String, J> {
    fs::read(folder.join(MANIFEST)).ok().and_then(|b| serde_json::from_slice::<J>(&b).ok()).and_then(|v| v["files"].as_object().cloned()).unwrap_or_default()
}
/// Copy the changed files, and delete those an earlier sync put there and the source no longer has.
fn mirror(src: &Path, dst: &Path) -> Res<J> {
    fs::create_dir_all(dst)?;
    let old = manifest(dst);
    let (mut new, mut copied, mut removed) = (Map::new(), 0, 0);
    for e in walkdir::WalkDir::new(src).min_depth(1).into_iter().filter_entry(|e| !(e.file_type().is_dir() && e.file_name() == ".git")).flatten() {
        let Ok(m) = fs::metadata(e.path()) else { continue };
        if !m.is_file() { continue; }
        let rel = posix(e.path().strip_prefix(src).unwrap());
        if rel == MANIFEST { continue; }
        let (to, at) = (dst.join(&rel), mtime(&m));
        let known = old.get(&rel).filter(|k| to.exists() && k["size"] == m.len());
        if let Some(k) = known.filter(|k| k["mtime"] == at) { new.insert(rel, k.clone()); continue; }
        let sum = sha1(e.path())?;
        let entry = json!({"size": m.len(), "mtime": at, "sha1": sum});
        if known.is_some_and(|k| k["sha1"] == sum.as_str()) { new.insert(rel, entry); continue; }
        fs::create_dir_all(to.parent().unwrap())?;
        if to.is_symlink() { fs::remove_file(&to)?; } else if to.is_dir() { remove_tree(&to); } else if let Ok(m) = fs::metadata(&to) { open_up(&to, &m); }
        copy_file(e.path(), &to).map_err(|x| Fail::new(500, format!("{rel}: {x}")))?;
        new.insert(rel, entry);
        copied += 1;
    }
    for rel in old.keys().filter(|r| !new.contains_key(*r)) {
        let to = dst.join(rel);
        if !to.is_file() { continue; }
        if fs::remove_file(&to).is_ok() { removed += 1; }
        let mut up = to.parent();
        while let Some(d) = up.filter(|d| *d != dst) { if fs::remove_dir(d).is_err() { break; } up = d.parent(); }  // only goes when it is empty
    }
    let total = new.len();
    fs::write(dst.join(MANIFEST), json!({"source": show(src), "files": new}).to_string())?;
    Ok(json!({"copied": copied, "removed": removed, "total": total, "first_sync": old.is_empty()}))
}
fn sync(p: &Project, token: &str) -> Res<Option<J>> {
    let src = match p.s("source_type").as_str() {
        "github" => github_source(p, token)?,
        "download" | "local" if p.opt("source_path").is_some() => p.s("source_path").into(),
        _ => { fs::create_dir_all(p.path())?; return Ok(None); }  // only the files made in the editor
    };
    if !src.exists() { return Err(Fail::new(500, format!("source missing: {}", src.display()))); }
    jobs::check()?;
    jobs::shield("copying the source files", || mirror(&src, &p.path())).map(Some)  // half a copy would mix two versions
}
/// The files the user edits in DockLiner win over those of the source.
fn write_edited(p: &Project) -> Res<()> {
    let (dir, mode) = (p.path(), p.mode());
    fs::create_dir_all(&dir)?;
    if let Some(t) = p.opt("env_content") { write_if_changed(&dir.join(".env"), &t)?; }
    match mode.as_str() {
        "compose" => if let Some(t) = p.opt("compose_content") { write_if_changed(&dir.join(p.file()), &t)? },
        "dockerfile" => if let Some(t) = p.opt("dockerfile_content") { write_if_changed(&dir.join("Dockerfile"), &t)? },
        "direct" => if let Some(t) = p.opt("direct_command") { write_if_changed(&dir.join("run.sh"), &t)? },
        _ => {}
    }
    Ok(())
}
fn prepare(p: &Project, token: &str) -> Res<()> { sync(p, token)?; write_edited(p) }

// ---------- what was deployed ----------

/// A fingerprint of all a deploy is made from: source files, edited files and commands. Files the
/// running app writes are not in it. The same as in the Python version, so an upgrade rebuilds nothing.
pub fn fingerprint(p: &Project) -> String {
    let dir = p.path();
    let file = p.file();
    let whole = [".env", &file, "Dockerfile", "run.sh", ".dockerignore"];
    let mut names: BTreeSet<String> = manifest(&dir).keys().cloned().collect();
    names.extend(whole.iter().map(|s| s.to_string()));
    let mut h = sha2::Sha256::new();
    for rel in names {
        let f = dir.join(&rel);
        let line = if whole.contains(&rel.as_str()) { if !f.is_file() { continue; } sha1(&f).map(|s| format!("{rel}\0{s}\n")) } else { fs::metadata(&f).map(|m| format!("{rel}\0{}\0{}\n", m.len(), mtime(&m))) };
        h.update(line.unwrap_or(format!("{rel}\0missing\n")));
    }
    h.update(py_json(&json!([p.mode(), file, p.list("build_commands"), p.list("deploy_commands"), p.s("direct_command"), null])));
    hex(&h.finalize())
}
fn state_file() -> PathBuf { crate::config::logs_dir().join("deploy_state.json") }
fn state() -> J { fs::read(state_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).filter(|v: &J| v.is_object()).unwrap_or(json!({})) }
pub fn deployed(p: &Project) -> Option<String> { state()[p.id().to_string()].opt("inputs") }
/// After a deploy that built and started the files as they are now.
pub fn remember(p: &Project) {
    static ONE: Mutex<()> = Mutex::new(());
    let f = fingerprint(p);
    let _one = ONE.lock();
    let mut s = state();
    s[p.id().to_string()] = json!({"inputs": f, "at": iso(&json!(stamp())).as_str().unwrap().to_string() + "Z"});
    let _ = write_private(&state_file(), s.to_string().as_bytes());
}

/// The commands a deploy (or only a build) will run.
pub fn preview(p: &Project, build_only: bool) -> Vec<String> {
    let own = p.list(if build_only { "build_commands" } else { "deploy_commands" });
    if !own.is_empty() { return own; }
    let (dir, mode, file, name) = (p.s("deploy_path"), p.mode(), p.file(), p.name());
    let mut c = vec![match (p.s("source_type").as_str(), p.opt("source_path")) {
        ("github", _) => format!("# sync source to {dir}"), ("download" | "local", Some(s)) => format!("cp -r {s} {dir}"), _ => "# no source configured; deploy_path left empty".into() }, "# write .env".into()];
    match mode.as_str() {
        "compose" => c.extend([format!("cd {dir}"), format!("docker compose -f {file} build")]),
        "dockerfile" => c.extend([format!("cd {dir}"), format!("docker build -t {name} .")]),
        "direct" => c.extend([format!("cd {dir}"), p.opt("direct_command").unwrap_or("# no direct command provided".into())]),
        _ => c.push("# unknown command mode".into()),
    }
    if !build_only { match mode.as_str() { "compose" => c.push(format!("docker compose -f {file} up -d --build")), "dockerfile" => c.push(format!("docker run -d --name {name} {name}")), _ => {} } }
    c
}

// ---------- running it ----------

pub fn docker_live(args: &[&str], cwd: &Path, say: Say) -> Res<i32> { jobs::stream(&docker::cmd(args), cwd, say) }
fn shell(command: &str, cwd: &Path, say: Say) -> Res<i32> { jobs::stream(&["bash".into(), "-c".into(), command.into()], cwd, say) }
fn commands(list: &[String], p: &Project, say: Say) -> Res<bool> {
    for c in list.iter().map(|c| c.trim()).filter(|c| !c.is_empty() && !c.starts_with('#')) {
        say(&format!("$ {c}"));
        if shell(c, &p.path(), say)? != 0 { say(&format!("command failed: {c}")); return Ok(false); }
    }
    Ok(true)
}
/// The user stopped a deploy. Unless that was dealt with where it happened, nothing was replaced yet.
fn tidy(g: &mut Guard, r: Res<()>) -> Res<()> {
    match r {
        Err(e) if e.is_stop() && !e.is_tidy() => { jobs::shield("tidying up", || g.cancel()); Err(jobs::stopped_tidy("Nothing was replaced; the app keeps running the version it had.")) }
        r => r,
    }
}
fn fail(text: String) -> Fail { Fail::new(500, text) }

pub fn build(p: Project, key: &str, token: &str) -> Res<()> {
    let log = Log::new(Some(p.id()), "build", key);
    let say = |t: &str| log.line(t);
    let r = (|| {
        say("[BUILD] preparing source...");
        Guard::new(&p, &say, true).begin()?;  // keeps the source from before for a later rollback
        prepare(&p, token)?;
        let (dir, own, mode) = (p.path(), p.list("build_commands"), p.mode());
        let done = if !own.is_empty() { say("[BUILD] running custom build commands..."); commands(&own, &p, &say)? }
            else if mode == "direct" { say("[BUILD] running direct command..."); shell(&p.s("direct_command"), &dir, &say)? == 0 }
            else if mode == "compose" { say("[BUILD] docker compose build..."); docker_live(&["compose", "-f", &p.file(), "build"], &dir, &say)? == 0 }
            else { say("[BUILD] docker build..."); docker_live(&["build", "-t", &p.name(), "."], &dir, &say)? == 0 };
        if !done { return Err(fail("[BUILD] failed".into())); }
        log.end("success", "[BUILD] done");
        Ok(())
    })();
    r.map_err(|e| if e.is_stop() { jobs::stopped_tidy("The app keeps running the version it had.") } else { e })
}
pub fn deploy(p: Project, key: &str, token: &str) -> Res<()> {
    let log = Log::new(Some(p.id()), "deploy", key);
    let say = |t: &str| log.line(t);
    let mut g = Guard::new(&p, &say, true);
    let r = (|| {
        g.begin()?;
        say("[DEPLOY] preparing source...");
        prepare(&p, token)?;
        start_project(&p, &mut g, &say)?;
        p.set(json!({"last_deployed": stamp()}))?;
        log.end("success", "[DEPLOY] done");
        Ok(())
    })();
    tidy(&mut g, r).map_err(|e| if e.is_stop() { e } else { fail(format!("[DEPLOY] {e}")) })
}
/// Build what is needed and start it.
fn start_project(p: &Project, g: &mut Guard, say: Say) -> Res<()> {
    let (mode, dir, own) = (p.mode(), p.path(), p.list("deploy_commands"));
    if !own.is_empty() { custom(g, || commands(&own, p, say))?; }
    else if mode == "direct" { custom(g, || Ok(shell(&p.s("direct_command"), &dir, say)? == 0))?; }
    else {
        if mode == "compose" && docker_live(&["compose", "-f", &p.file(), "build"], &dir, say)? != 0 { g.cancel(); return Err(fail("build failed; the previous version is still running".into())); }
        replace(p, g, say, false)?;
    }
    if !own.is_empty() || mode != "dockerfile" { remember(p); }  // `docker run` takes the image that was built last
    Ok(())
}
/// Pull the newest source, rebuild, and exchange the running app. The build comes first: when it fails
/// the app was not touched. A new version that doesn't stay up is replaced by the one before.
pub fn update(p: Project, key: &str, token: &str, force: bool, version: Option<&str>, with_backup: bool) -> Res<()> {
    let log = Log::new(Some(p.id()), "update", key);
    let say = |t: &str| log.line(t);
    let mut g = Guard::new(&p, &say, with_backup);
    let r = (|| {
        g.begin()?;
        if let Some(v) = version.filter(|v| !v.is_empty()) { p.set(json!({"branch": v}))?; }
        say("[UPDATE] 1/3 pulling latest source...");
        let pulled = match pull_latest(&p, token, &say) { Err(e) if !e.is_stop() => { g.cancel(); return Err(fail(format!("pull failed: {e}"))); } r => r? };
        if !force {
            let last = deployed(&p);
            let changed = last.as_ref().is_none_or(|l| *l != fingerprint(&p));
            if changed && !pulled.b("changed") { say(if last.is_none() { "[UPDATE] no record of the last deploy yet; rebuilding once to be safe" } else { "[UPDATE] no new commits, but the files or settings differ from the last successful deploy; rebuilding" }); }
            if !changed {
                if is_running(&p)? != Some(false) { g.cancel(); log.end("success", "[UPDATE] already up to date; nothing changed, so no rebuild or redeploy was needed"); return Ok(()); }
                say("[UPDATE] no new changes, but the app isn't running; starting it");
            }
        }
        let (dir, mode, builds, deploys) = (p.path(), p.mode(), p.list("build_commands"), p.list("deploy_commands"));
        if !builds.is_empty() || !deploys.is_empty() {
            say("[UPDATE] 2/3 running build commands...");
            if !commands(&builds, &p, &say)? { g.cancel(); return Err(fail("a build command failed; the deploy was not started".into())); }
            say("[UPDATE] 3/3 running deploy commands...");
            custom(&mut g, || commands(&deploys, &p, &say))?;
        } else if mode == "compose" || mode == "dockerfile" {
            let (file, name) = (p.file(), p.name());
            let args: &[&str] = if mode == "compose" { &["compose", "-f", &file, "build", "--pull"] } else { &["build", "--pull", "-t", &name, "."] };
            say(&format!("[UPDATE] 2/3 docker {}build --pull ...", if mode == "compose" { "compose " } else { "" }));
            if docker_live(args, &dir, &say)? != 0 { g.cancel(); return Err(fail("build failed; the previous version is still running".into())); }
            say("[UPDATE] 3/3 replacing the containers...");
            replace(&p, &mut g, &say, force)?;
        } else {
            say("[UPDATE] 2/3 running direct command...");
            custom(&mut g, || Ok(shell(&p.s("direct_command"), &dir, &say)? == 0))?;
        }
        p.set(json!({"last_deployed": stamp()}))?;
        remember(&p);
        log.end("success", "[UPDATE] done, running the latest version");
        Ok(())
    })();
    tidy(&mut g, r).map_err(|e| if e.is_stop() { e } else { fail(format!("[UPDATE] {e}")) })
}
/// None when Docker can't tell (own commands).
fn is_running(p: &Project) -> Res<Option<bool>> {
    let mode = p.mode();
    if !p.list("deploy_commands").is_empty() || mode == "direct" { return Ok(None); }
    let d = if mode == "compose" { docker::try_run(&["compose", "-f", &p.file(), "ps", "-q", "--status", "running"], Some(&p.path()), 30.0)? }
        else { docker::try_run(&["ps", "-q", "--filter", &format!("name=^{}$", p.name()), "--filter", "status=running"], None, 30.0)? };
    Ok(d.ok().then(|| !d.out.trim().is_empty()))
}

/// `docker run` again under the same name. The old container is set aside, not removed, and its volumes
/// and folders are attached to the new one, so no data is left behind.
fn swap(name: &str, cwd: &Path, say: Say) -> Res<(i32, bool)> {
    let docker = |a: &[&str]| docker::run(a, None, 120.0);
    let there = |n: &str| docker(&["container", "ls", "-aq", "--filter", &format!("name=^/?{n}$")]).out.trim() != "";
    let aside = format!("{name}-previous");
    if there(&aside) { if there(name) { docker(&["rm", "-f", &aside]); } else { docker(&["rename", &aside, name]); } }  // left by an interrupted deploy
    let had = there(name);
    if had {
        say(&format!("$ docker stop {name}"));
        docker(&["stop", name]);
        let r = docker(&["rename", name, &aside]);
        if !r.ok() { docker(&["start", name]); say(r.err.trim()); return Ok((1, had)); }
    }
    let mut a = vec!["run", "-d", "--name", name];
    if had { a.extend(["--volumes-from", &aside]); }
    a.push(name);
    Ok((docker_live(&a, cwd, say)?, had))
}
fn swap_back(name: &str) -> bool {
    docker::run(&["rm", "-f", name], None, 120.0);
    docker::run(&["rename", &format!("{name}-previous"), name], None, 120.0).ok() && docker::run(&["start", name], None, 120.0).ok()
}
/// Back up the data, start the new containers and watch them. When they fail, the version before is put back.
fn replace(p: &Project, g: &mut Guard, say: Say, force: bool) -> Res<()> {
    let (dir, name) = (p.path(), p.name());
    if let Err(e) = g.save_data("deploy", "") { if e.is_stop() { return Err(e); } g.cancel(); return Err(fail(format!("backup failed: {e}. Nothing was replaced; the previous version is still in place"))); }
    let (mut had, mut stopped, mut rc) = (false, false, 1);
    if p.mode() == "compose" {
        let file = p.file();
        let mut a = vec!["compose", "-f", &file, "up", "-d", "--remove-orphans"];
        if force { a.push("--force-recreate"); }
        match docker_live(&a, &dir, say) { Ok(c) => rc = c, Err(e) if e.is_stop() => stopped = true, Err(e) => say(&e.text()) }
    } else {
        jobs::check()?;
        match jobs::shield("exchanging the container", || swap(&name, &dir, say)) { Ok(r) => (rc, had) = r, Err(e) => say(&e.text()) }
    }
    let reason = if stopped { Some("it was stopped".to_string()) } else if rc != 0 { Some("the containers could not be started".into()) } else {
        match backup::watch(p, say, &g.tolerate) {
            Ok(r) => r,
            Err(e) if e.is_stop() => { stopped = true; Some("it was stopped".into()) }
            Err(e) => return Err(fail(format!("the new version was started, but could not be checked: {e}"))),  // Docker is silent: change nothing more
        }
    };
    if let Some(reason) = reason {
        let text = jobs::shield("putting the previous version back", || {
            if stopped && !g.was_running { g.halt(); return "No version ran before this one, so the containers it started were stopped.".into(); }
            let back = had && swap_back(&name);
            g.roll_back(&reason, back)
        });
        return Err(if stopped { jobs::stopped_tidy(&text) } else { fail(format!("{reason}. {text}")) });
    }
    jobs::shield("finishing", || {  // the new version runs: too late to stop
        if had { docker::run(&["rm", "-f", &format!("{name}-previous")], None, 120.0); }
        g.done();
    });
    Ok(())
}
/// Own commands: DockLiner can't know what they start, so the data is saved first, but a failure is only reported.
fn custom(g: &mut Guard, run: impl FnOnce() -> Res<bool>) -> Res<()> {
    if let Err(e) = g.save_data("deploy", "") { if e.is_stop() { return Err(e); } g.cancel(); return Err(fail(format!("backup failed: {e}. Nothing was run"))); }
    let saved = g.backup_id.as_ref().map(|b| format!(" Data from before is in backup {b}.")).unwrap_or_default();
    match run() {
        Err(e) if e.is_stop() => Err(jobs::stopped_tidy(&format!("A command was cut short; what it already did stays.{saved}"))),
        Err(e) => Err(fail(format!("{e}.{saved}"))),
        Ok(false) => Err(fail(format!("a command failed.{saved}"))),
        Ok(true) => { jobs::shield("finishing", || g.done()); Ok(()) }
    }
}

// ---------- start and stop ----------

pub fn start(p: Project, key: &str, restart: bool) -> Res<()> {
    let log = Log::new(Some(p.id()), if restart { "restart" } else { "start" }, key);
    let say = |t: &str| log.line(t);
    let (dir, file) = (p.path(), p.s("compose_file"));
    let r = (|| {
        if restart {
            say("[RESTART] stopping containers...");
            let rc = docker_live(&docker::compose_args(&file, &["down"]), &dir, &say)?;
            if rc != 0 { return Err(fail(format!("docker compose down exited {rc}"))); }
            say("[RESTART] containers stopped");
        }
        say("[START] docker compose up -d...");
        let rc = docker_live(&docker::compose_args(&file, &["up", "-d"]), &dir, &say)?;
        if rc != 0 { return Err(fail(format!("docker compose up exited {rc}"))); }
        say("[START] containers up");
        backup::note_started(&p);
        // A short piece of the log, so the user sees the app come up.
        let logs = docker::try_run(&docker::compose_args(&file, &["logs", "--tail", "30"]), Some(&dir), 60.0)?.all();
        if !logs.trim().is_empty() { say("--- runtime logs ---"); let l: Vec<&str> = logs.lines().filter(|l| !l.trim().is_empty()).collect(); for x in &l[l.len().saturating_sub(30)..] { say(x); } }
        docker::clear();
        log.end("success", "start complete");
        Ok(())
    })();
    docker::clear();
    r.map_err(|e| if e.is_stop() { jobs::stopped_tidy("The app may be down or only partly started; press Start to bring it up.") } else { fail(format!("start failed: {e}")) })
}
pub fn stop(p: Project, key: &str) -> Res<()> {
    let log = Log::new(Some(p.id()), "stop", key);
    let say = |t: &str| log.line(t);
    say("[STOP] docker compose down...");
    let r = docker_live(&docker::compose_args(&p.s("compose_file"), &["down"]), &p.path(), &say);
    docker::clear();
    match r { Ok(0) => { log.end("success", "containers stopped"); Ok(()) } Ok(rc) => Err(fail(format!("docker compose down exited {rc}"))), Err(e) if e.is_stop() => Err(jobs::stopped_tidy("Some containers may still be running.")), Err(e) => Err(fail(format!("stop failed: {e}"))) }
}
/// Start, stop or restart at once, for a request that waits for it.
pub fn power(p: &Project, what: &str) -> Res<(i32, String)> {
    let (dir, file) = (p.path(), p.s("compose_file"));
    let go = |a: &[&str], t: f64| -> Res<(i32, String)> { let d = docker::try_run(&docker::compose_args(&file, a), Some(&dir), t)?; docker::clear(); Ok((d.rc, if d.ok() { d.out } else { d.all() })) };
    if what != "start" { let r = go(&["down"], 120.0)?; if what == "stop" { return Ok(r); } }
    go(&["up", "-d", "--build"], 1800.0)
}
