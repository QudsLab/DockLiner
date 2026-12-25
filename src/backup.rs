//! Backups and rollback for deployed projects.
//!
//! What is stored, per project, in <backups>/projects/<project id>/:
//!
//!   release/     config, settings and image ids of the last version that ran well
//!   pending/     the source files as they were before the current deploy changed them
//!   <backup id>/ code.tar.gz, data.tar.gz (the project folder), volumes/*.tar.gz, meta.json
//!   files/       copies of files that were edited, replaced or deleted
//!   off          present when automatic backups are switched off for the project
//!
//! A backup folder is named <id>.part until its meta.json is complete, so a half-written one is never
//! offered for a restore. Backups hold .env files: the folder is private.
//!
//! Volumes are copied with `docker cp` through a container that is created but never started, so no
//! extra image is needed and nothing of the app is run.
use crate::{db, deploy::{docker_live, manifest, sha1, Say, MANIFEST}, docker, jobs::{self, Log}, projects::Project, util::*};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use serde_json::{json, Map, Value as J};
use std::{collections::{BTreeSet, HashMap, HashSet}, fs, io::{self, Read, Write}, path::{Path, PathBuf}, process::Stdio, sync::{Mutex, OnceLock}, time::Instant};

const KEEP_TAG: &str = "dockliner-keep";
const HELPER: &str = "dockliner.helper=1";
const MIN_FREE: u64 = 512 << 20;
const FILE_HISTORY: usize = 100;
const MAX_KEPT_FILE: u64 = 500 << 20;
const FIELDS: [&str; 9] = ["branch", "release_tag", "env_content", "dockerfile_content", "compose_content", "compose_file", "command_mode", "deploy_method", "direct_command"];
// How long a new version is watched before it counts as working (seconds).
const STABLE_FOR: f64 = 10.0;
const WATCH_LIMIT: f64 = 60.0;
const HEALTH_LIMIT: f64 = 180.0;
const POLL: f64 = 2.0;

pub fn root() -> PathBuf {
    static R: OnceLock<PathBuf> = OnceLock::new();
    R.get_or_init(|| real(std::env::var("DOCKLINER_BACKUP_DIR").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(crate::config::root().join("backups")))).clone()
}
fn base() -> PathBuf { root().join("projects") }
pub fn home(id: i64) -> PathBuf { base().join(id.to_string()) }
fn fail<T>(text: impl Into<String>) -> Res<T> { Err(Fail::new(500, text)) }

// ---------- docker ----------

fn dk_in(args: &[&str], cwd: Option<&Path>, timeout: f64) -> Res<String> {
    let d = jobs::run(&docker::cmd(args), cwd, timeout).map_err(|e| if e.is_stop() { e } else { Fail::new(500, format!("docker can't be run: {e}")) })?;
    if d.ok() { return Ok(d.out); }
    fail(format!("docker {} failed: {}", args[0], tail(if d.err.trim().is_empty() { &d.out } else { &d.err }.trim(), 600)))
}
fn dk(args: &[&str]) -> Res<String> { dk_in(args, None, 180.0) }
/// The same where a failure means "nothing". That Docker is silent is still an error.
fn dk_or(args: &[&str], cwd: Option<&Path>) -> Res<String> {
    let d = jobs::run(&docker::cmd(args), cwd, 180.0)?;
    Ok(if d.ok() { d.out } else { String::new() })
}
fn has_compose(p: &Project) -> bool { p.mode() == "compose" && p.path().join(p.file()).is_file() }

#[derive(Clone, Debug)]
pub struct Mount { pub kind: String, pub name: String, pub source: String, pub dest: String, pub rw: bool }
#[derive(Clone, Debug)]
pub struct Container { pub id: String, pub name: String, pub service: String, pub project: String, pub image: String, pub image_id: String, pub status: String, pub exit: i64, pub started: String, pub health: String, pub restart: String, pub mounts: Vec<Mount> }
impl Container {
    fn from(c: &J) -> Container {
        let (l, st) = (&c["Config"]["Labels"], &c["State"]);
        let name = c.s("Name").trim_start_matches('/').to_string();
        Container { id: c.s("Id"), service: l.opt("com.docker.compose.service").unwrap_or(name.clone()), name, project: l.s("com.docker.compose.project"), image: c["Config"].s("Image"), image_id: c.s("Image"),
            status: st.s("Status"), exit: st.i("ExitCode"), started: st.s("StartedAt"), health: st["Health"].s("Status"), restart: c["HostConfig"]["RestartPolicy"].opt("Name").unwrap_or("no".into()),
            mounts: c["Mounts"].as_array().into_iter().flatten().map(|m| Mount { kind: m.s("Type"), name: m.s("Name"), source: m.s("Source"), dest: m.s("Destination"), rw: m["RW"] != false }).collect() }
    }
    fn fine(&self) -> bool { (self.status == "running" && self.health != "unhealthy") || (self.status == "exited" && self.exit == 0) }
}
fn mounts_json(m: &[Mount]) -> J { json!(m.iter().map(|m| json!({"type": m.kind, "name": m.name, "source": m.source, "dest": m.dest, "rw": m.rw})).collect::<Vec<_>>()) }
fn mounts_from(v: &J) -> Vec<Mount> { v.as_array().into_iter().flatten().map(|m| Mount { kind: m.s("type"), name: m.s("name"), source: m.s("source"), dest: m.s("dest"), rw: m["rw"] != false }).collect() }

/// The project's containers, stopped ones included.
pub fn containers(p: &Project) -> Res<Vec<Container>> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut add = |s: String| ids.extend(s.split_whitespace().map(String::from));
    add(dk(&["ps", "-a", "-q", "--no-trunc", "--filter", &format!("label=com.docker.compose.project.working_dir={}", show(real(p.path())))])?);
    if has_compose(p) { add(dk_or(&["compose", "-f", &p.file(), "ps", "-a", "-q", "--no-trunc"], Some(&p.path()))?); }
    if p.mode() != "compose" { add(dk(&["ps", "-a", "-q", "--no-trunc", "--filter", &format!("name=^/?{}$", regex::escape(&p.name()))])?); }
    if ids.is_empty() { return Ok(vec![]); }
    let args: Vec<&str> = ["inspect", "--type", "container"].into_iter().chain(ids.iter().map(String::as_str)).collect();
    for left in (0..3).rev() {  // one may be removed between the two commands
        let raw = if left == 0 { dk(&args)? } else { dk_or(&args, None)? };
        if raw.is_empty() { sleep(0.5); continue; }
        let all: Vec<J> = serde_json::from_str(&raw)?;
        return Ok(all.iter().filter(|c| !c["Config"]["Labels"].s("com.docker.compose.oneoff").eq_ignore_ascii_case("true")).map(Container::from).collect());
    }
    Ok(vec![])
}

#[derive(Default)]
struct Volume { service: String, dest: String, labels: J, driver: String, options: bool, anonymous: bool }
/// Every volume the project uses, also when its containers were removed by Stop.
fn volumes(p: &Project, found: &[Container]) -> Res<Vec<(String, Volume)>> {
    let mut all: Vec<(String, Volume)> = vec![];
    fn add(all: &mut Vec<(String, Volume)>, n: String, s: &str, d: &str) { if !n.is_empty() && !all.iter().any(|v| v.0 == n) { all.push((n, Volume { service: s.into(), dest: d.into(), ..Default::default() })); } }
    for c in found { for m in &c.mounts { if m.kind == "volume" { add(&mut all, m.name.clone(), &c.service, &m.dest); } } }
    let mut names: BTreeSet<String> = found.iter().map(|c| c.project.clone()).filter(|n| !n.is_empty()).collect();
    if has_compose(p) {
        let cfg: J = serde_json::from_str(&dk_or(&["compose", "-f", &p.file(), "config", "--format", "json"], Some(&p.path()))?).unwrap_or(J::Null);
        names.extend(cfg.opt("name"));
        for v in cfg["volumes"].as_object().into_iter().flat_map(|m| m.values()) { add(&mut all, v.s("name"), "", ""); }
    }
    for n in names { for v in dk(&["volume", "ls", "-q", "--filter", &format!("label=com.docker.compose.project={n}")])?.split_whitespace() { add(&mut all, v.into(), "", ""); } }
    let mut out = vec![];
    for (n, mut v) in all {
        let info: J = serde_json::from_str(&dk_or(&["volume", "inspect", &n], None)?).unwrap_or(J::Null);
        if info[0].is_null() { continue; }
        v.labels = info[0]["Labels"].clone();
        v.driver = info[0].opt("Driver").unwrap_or("local".into());
        v.options = info[0]["Options"].as_object().is_some_and(|o| !o.is_empty());
        v.anonymous = v.labels["com.docker.volume.anonymous"].is_string() || (n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        out.push((n, v));
    }
    Ok(out)
}
/// An image that exists here, for a helper container that is never started.
fn any_image(first: Vec<String>) -> Res<String> {
    for i in first.into_iter().chain(dk(&["image", "ls", "-q", "--no-trunc"])?.split_whitespace().map(String::from)) {
        if !i.is_empty() && !dk_or(&["image", "inspect", "--format", "{{.Id}}", &i], None)?.trim().is_empty() { return Ok(i); }
    }
    fail("There is no Docker image on this server to copy the volumes with")
}
/// Use a created, never started container with one volume mounted at /dockliner/v.
fn with_helper<T>(image: &str, volume: &str, read_only: bool, f: impl FnOnce(&str) -> Res<T>) -> Res<T> {
    jobs::check()?;
    let v = format!("{volume}:/dockliner/v{}", if read_only { ":ro" } else { "" });
    let out = jobs::shield("preparing the copy", || dk(&["create", "--pull", "never", "--network", "none", "--label", HELPER, "-v", &v, image, "x"]))?;
    let cid = out.trim().lines().last().unwrap_or("").to_string();
    let r = f(&cid);
    // -v removes only the unnamed volumes the image itself declares, never the one we mounted.
    let _ = jobs::shield("tidying up", || dk_or(&["rm", "-f", "-v", &cid], None));
    r
}

// ---------- files ----------

/// A file that stops being written before the disk is full, or when the job is stopped.
struct Guarded { f: io::BufWriter<fs::File>, dir: PathBuf, since: usize }
impl Guarded { fn new(p: &Path) -> io::Result<Guarded> { Ok(Guarded { f: io::BufWriter::new(fs::File::create(p)?), dir: p.parent().unwrap().into(), since: 0 }) } }
impl Write for Guarded {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        jobs::check().map_err(|_| io::Error::other("stopped"))?;
        self.since += b.len();
        if self.since > 32 << 20 { self.since = 0; if disk_space(&self.dir).1 < MIN_FREE { return Err(io::Error::other("Not enough free disk space for the backup")); } }
        self.f.write(b)
    }
    fn flush(&mut self) -> io::Result<()> { self.f.flush() }
}
/// When writing failed because of a stop, the stop is the error.
fn or_stop<T>(r: Res<T>) -> Res<T> { if r.is_err() { jobs::check()?; } r }

fn private(p: PathBuf) -> Res<PathBuf> {
    fs::create_dir_all(&p)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700)); }
    Ok(p)
}
fn write_json(p: &Path, v: &J) -> Res<()> { Ok(write_private(p, v.to_string().as_bytes())?) }
fn read_json(p: &Path) -> Option<J> { serde_json::from_slice(&fs::read(p).ok()?).ok() }

/// Everything in a folder, without following links.
fn entries(folder: &Path, skip: &HashSet<String>) -> Res<Vec<String>> {
    let mut out = vec![];
    let it = walkdir::WalkDir::new(folder).min_depth(1).sort_by_file_name().into_iter().filter_entry(|e| !(e.file_type().is_dir() && skip.contains(&posix(e.path().strip_prefix(folder).unwrap_or(e.path())))));
    for e in it {
        match e {
            Ok(e) => out.push(posix(e.path().strip_prefix(folder).unwrap())),
            Err(e) if e.io_error().is_some_and(|x| x.kind() == io::ErrorKind::NotFound) => {}
            Err(e) => return fail(format!("Can't read {}", e)),
        }
    }
    Ok(out)
}
fn tar(folder: &Path, names: &[String], out: &Path) -> Res<()> {
    let mut b = tar::Builder::new(GzEncoder::new(Guarded::new(out)?, Compression::new(1)));
    b.follow_symlinks(false);
    for rel in names { or_stop(add(&mut b, &folder.join(rel), rel).map_err(|e| Fail::new(500, format!("Can't back up {rel}: {e}"))))?; }
    or_stop(b.into_inner().and_then(|g| g.finish()).and_then(|mut f| f.flush()).map_err(Fail::from))
}
fn add(b: &mut tar::Builder<GzEncoder<Guarded>>, path: &Path, rel: &str) -> io::Result<()> {
    let m = match fs::symlink_metadata(path) { Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), r => r? };  // removed meanwhile
    #[cfg(unix)] { use std::os::unix::fs::FileTypeExt; if m.file_type().is_socket() { return Ok(()); } }
    if !m.is_file() { return b.append_path_with_name(path, rel); }
    let f = match fs::File::open(path) { Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), r => r? };
    let mut h = tar::Header::new_gnu();
    h.set_metadata(&f.metadata()?);
    let size = h.size()?;
    // The size stands before the content, so a file that grows is cut there; one that shrank is an error.
    let mut r = f.take(size);
    b.append_data(&mut h, rel, &mut r)?;
    if r.limit() > 0 { return Err(io::Error::other("it got shorter while it was read")); }
    Ok(())
}
/// Unpack our own archive. Nothing may land outside the folder, also not through a link an app left there.
fn extract(archive: &Path, folder: &Path, only: Option<&HashSet<String>>) -> Res<()> {
    if !archive.exists() { return Ok(()); }
    let mut a = tar::Archive::new(MultiGzDecoder::new(io::BufReader::new(fs::File::open(archive)?)));
    a.set_preserve_permissions(true);
    a.set_preserve_mtime(true);
    #[cfg(unix)] a.set_preserve_ownerships(unsafe { libc::geteuid() } == 0);
    let mut folders = vec![];
    for e in a.entries()? {
        let mut e = e?;
        jobs::check()?;
        let rel = posix(&e.path()?).trim_end_matches('/').to_string();
        if only.is_some_and(|o| !o.contains(&rel)) { continue; }
        let to = folder.join(&rel);
        if e.header().entry_type().is_dir() { folders.push(e); continue; }  // their rights and times come last
        if to.is_symlink() || to.is_file() { fs::remove_file(&to)?; }
        if let Some(up) = to.parent() { if !up.exists() && inside(up, folder) { fs::create_dir_all(up)?; } }
        if !e.unpack_in(folder)? { return fail(format!("{rel} would land outside the folder")); }
    }
    for mut e in folders.into_iter().rev() { if !e.unpack_in(folder)? { return fail("A folder would land outside"); } }
    Ok(())
}
fn check_archive(a: &Path) -> Res<()> {
    let mut g = MultiGzDecoder::new(io::BufReader::new(fs::File::open(a)?));
    io::copy(&mut g, &mut io::sink()).map(|_| ()).map_err(|e| Fail::new(500, format!("This backup is damaged ({}: {e}); nothing was changed", a.file_name().unwrap().to_string_lossy())))
}
fn config_of(p: &Project) -> J {
    let mut m = Map::new();
    for n in [".env".to_string(), p.file(), "Dockerfile".into(), "run.sh".into(), ".dockerignore".into()] { let v = fs::read(p.path().join(&n)).ok().map(|b| B64.encode(b)); m.insert(n, json!(v)); }
    J::Object(m)
}

// ---------- store ----------

pub fn keep_count() -> usize { std::env::var("DOCKLINER_BACKUP_KEEP").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or_else(|| crate::config::num("BACKUP_KEEP", 1).max(1) as usize).clamp(1, 50) }
pub fn auto(id: i64) -> bool { !home(id).join("off").exists() }
pub fn set_auto(id: i64, on: bool) -> Res<()> { let f = private(home(id))?.join("off"); if on { let _ = fs::remove_file(f); } else { fs::write(f, "")?; } Ok(()) }
fn new_id() -> String { format!("{}{}", chrono::Local::now().format("%Y%m%d-%H%M%S-%6f"), random_hex(1)) }  // sorts by time
fn is_id(s: &str) -> bool { let b = s.as_bytes(); b.len() == 24 && b.iter().enumerate().all(|(i, c)| match i { 8 | 15 => *c == b'-', 0..=14 => c.is_ascii_digit(), _ => c.is_ascii_hexdigit() }) }
fn metas(folder: &Path) -> Vec<J> {
    let mut v: Vec<J> = fs::read_dir(folder).into_iter().flatten().flatten().filter(|d| is_id(&d.file_name().to_string_lossy())).filter_map(|d| read_json(&d.path().join("meta.json"))).collect();
    v.sort_by_key(|m| std::cmp::Reverse(m.s("id")));
    v
}
fn public(m: &J) -> J {
    let mut o = json!({});
    for k in ["id", "kind", "note", "created_at", "ref", "size", "was_running", "not_included"] { o[k] = m[k].clone(); }
    o["volumes"] = json!(m["volumes"].as_array().into_iter().flatten().map(|v| v.s("name")).collect::<Vec<_>>());
    o
}
pub fn list(id: i64) -> Vec<J> { metas(&home(id)).iter().map(public).collect() }
pub fn meta(folder: &Path, id: &str) -> Res<J> { is_id(id).then(|| read_json(&folder.join(id).join("meta.json"))).flatten().ok_or(Fail::new(404, "Backup not found")) }
pub fn delete(id: i64, backup: &str) -> Res<()> { meta(&home(id), backup)?; remove_tree(&home(id).join(backup)); prune_images(); Ok(()) }
/// Keep the newest automatic backup (or as many as set); the ones made by hand stay until deleted.
fn prune(id: i64) {
    for m in metas(&home(id)).iter().filter(|m| ["deploy", "before-restore"].contains(&m.s("kind").as_str())).skip(keep_count()) { remove_tree(&home(id).join(m.s("id"))); }
    prune_images();
}
/// At startup: a lower limit counts for every project at once, not only after its next deploy.
pub fn prune_all() { for d in fs::read_dir(base()).into_iter().flatten().flatten() { if let Ok(id) = d.file_name().to_string_lossy().parse() { prune(id); } } }

fn tag_of(image: &str) -> String { format!("{KEEP_TAG}:{}", cut(image.rsplit(':').next().unwrap_or(""), 16)) }
fn keep_images(images: &J) { for i in images.as_array().into_iter().flatten() { let _ = dk_or(&["tag", &i.s("id"), &tag_of(&i.s("id"))], None); } }
/// Untag kept images that no release or backup needs any more.
fn prune_images() {
    let mut needed = HashSet::new();
    let mut stores: Vec<PathBuf> = fs::read_dir(base()).into_iter().flatten().flatten().map(|d| d.path()).collect();
    stores.extend(fs::read_dir(base().join("deleted")).into_iter().flatten().flatten().map(|d| d.path()));
    for s in stores { for d in fs::read_dir(s).into_iter().flatten().flatten() { if let Some(m) = read_json(&d.path().join("meta.json")) {
        let r = if m["release"].is_object() { &m["release"] } else { &m };
        needed.extend(r["images"].as_array().into_iter().flatten().map(|i| tag_of(&i.s("id"))));
    } } }
    for t in dk_or(&["image", "ls", KEEP_TAG, "--format", "{{.Repository}}:{{.Tag}}"], None).unwrap_or_default().split_whitespace() { if !needed.contains(t) { let _ = dk_or(&["rmi", t], None); } }
}
fn images(found: &[Container]) -> J {
    let mut out: Vec<J> = vec![];
    for c in found {
        let n = &c.image;
        let bare = n.strip_prefix("sha256:").unwrap_or(n);
        if c.image_id.is_empty() || n.contains('@') || out.iter().any(|i| i["name"] == n.as_str()) || ((12..=64).contains(&bare.len()) && bare.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) { continue; }
        out.push(json!({"name": n, "id": c.image_id}));
    }
    J::Array(out)
}
/// Point the image names back at the old images. False when one is gone.
fn retag(images: &J) -> Res<bool> {
    let mut all = true;
    for i in images.as_array().into_iter().flatten() {
        if dk_or(&["image", "inspect", "--format", "{{.Id}}", &i.s("id")], None)?.trim().is_empty() { all = false; } else { dk(&["tag", &i.s("id"), &i.s("name")])?; }
    }
    Ok(all)
}
fn utc() -> String { iso(&json!(stamp())).as_str().unwrap().to_string() + "Z" }
fn release_of(p: &Project, found: &[Container]) -> J {
    let fields: Map<String, J> = FIELDS.iter().map(|f| (f.to_string(), p.v(f))).collect();
    json!({"at": utc(), "fields": fields, "config": config_of(p), "images": images(found)})
}

// ---------- pausing ----------

/// Freezes the containers while copying, so databases are copied at one single moment. The ids are written
/// down first: if DockLiner is killed meanwhile, the next start resumes them.
struct Paused<'a> { ids: Vec<String>, done: Vec<String>, say: Say<'a>, since: Instant }
fn note_paused(add: &[String], gone: &[String]) -> Res<()> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock();
    let f = private(base())?.join("paused.json");
    let mut ids: BTreeSet<String> = read_json(&f).map(|v| v["ids"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    ids.extend(add.iter().cloned());
    for g in gone { ids.remove(g); }
    if ids.is_empty() { let _ = fs::remove_file(f); } else { write_json(&f, &json!({"ids": ids}))?; }
    Ok(())
}
impl<'a> Paused<'a> {
    fn new(found: &[Container], say: Say<'a>) -> Res<Paused<'a>> {
        let mut p = Paused { ids: found.iter().filter(|c| c.status == "running").map(|c| c.id.clone()).collect(), done: vec![], say, since: Instant::now() };
        note_paused(&p.ids, &[])?;
        for c in p.ids.clone() {
            p.done.push(c.clone());
            // One that stopped by itself meanwhile needs no freezing.
            if let Err(e) = dk(&["pause", &c]) { if e.is_stop() || dk_or(&["inspect", "--format", "{{.State.Running}}", &c], None)?.trim() == "true" { return Err(e); } }
        }
        Ok(p)
    }
}
impl Drop for Paused<'_> {
    fn drop(&mut self) {
        jobs::shield("resuming the app", || {
            let mut stuck = vec![];
            for c in &self.done {
                let free = (0..3).any(|i| { if i > 0 { sleep(1.0); } let _ = dk_or(&["unpause", c], None); dk_or(&["inspect", "--format", "{{.State.Paused}}", c], None).is_ok_and(|o| o.trim() != "true") });
                if !free { stuck.push(c.clone()); }
            }
            let gone: Vec<String> = self.ids.iter().filter(|i| !stuck.contains(i)).cloned().collect();
            let _ = note_paused(&[], &gone);
            if !stuck.is_empty() { (self.say)(&format!("[BACKUP] WARNING: could not resume {}; run: docker unpause <id>", stuck.iter().map(|s| cut(s, 12)).collect::<Vec<_>>().join(", "))); }
            else if !self.ids.is_empty() { (self.say)(&format!("[BACKUP] app was paused for {:.1}s", self.since.elapsed().as_secs_f64())); }
        });
    }
}
/// On start: resume containers a killed backup left paused, drop half-written backups.
pub fn recover() {
    if !base().is_dir() { return; }
    let f = base().join("paused.json");
    if let Some(v) = read_json(&f) {
        let ok = v["ids"].as_array().into_iter().flatten().all(|c| dk_or(&["unpause", c.as_str().unwrap_or("")], None).is_ok());
        if ok { let _ = fs::remove_file(f); }
    }
    for c in dk_or(&["ps", "-a", "-q", "--filter", &format!("label={HELPER}")], None).unwrap_or_default().split_whitespace() { let _ = dk_or(&["rm", "-f", "-v", c], None); }
    for d in fs::read_dir(base()).into_iter().flatten().flatten() { for x in fs::read_dir(d.path()).into_iter().flatten().flatten() { if x.path().extension().is_some_and(|e| e == "part") { remove_tree(&x.path()); } } }
}

// ---------- volumes ----------

fn save_volume(image: &str, name: &str, out: &Path) -> Res<()> {
    with_helper(image, name, true, |cid| {
        let mut c = jobs::command(&docker::cmd(&["cp", &format!("{cid}:/dockliner/v"), "-"]), None);
        let mut p = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let t = jobs::track(p.id());
        let mut e = p.stderr.take().unwrap();
        let err = std::thread::spawn(move || { let mut s = vec![]; let _ = e.read_to_end(&mut s); String::from_utf8_lossy(&s).into_owned() });
        let mut from = p.stdout.take().unwrap();
        let r = (|| -> io::Result<()> { let mut g = GzEncoder::new(Guarded::new(out)?, Compression::new(1)); io::copy(&mut from, &mut g)?; g.finish()?.flush() })();
        if r.is_err() { let _ = p.kill(); }
        drop(from);
        let rc = p.wait()?;
        drop(t);
        or_stop(r.map_err(Fail::from))?;
        jobs::check()?;
        if !rc.success() { return fail(format!("Volume {name} could not be copied: {}", tail(err.join().unwrap_or_default().trim(), 300))); }
        Ok(())
    })
}
fn fill_volume(image: &str, name: &str, archive: &Path) -> Res<()> {
    with_helper(image, name, false, |cid| {
        let mut c = jobs::command(&docker::cmd(&["cp", "-", &format!("{cid}:/dockliner")]), None);
        let mut p = c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        let mut e = p.stderr.take().unwrap();
        let err = std::thread::spawn(move || { let mut s = vec![]; let _ = e.read_to_end(&mut s); String::from_utf8_lossy(&s).into_owned() });
        let mut to = p.stdin.take().unwrap();
        let r = io::copy(&mut MultiGzDecoder::new(io::BufReader::new(fs::File::open(archive)?)), &mut to);
        drop(to);
        let rc = p.wait()?;
        let err = err.join().unwrap_or_default();
        if !rc.success() { return fail(format!("Volume {name} could not be restored: {}", tail(err.trim(), 300))); }
        match r { Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.into()), _ => Ok(()) }
    })
}

// ---------- watching a new version ----------

/// None when the containers stay up, else what is wrong. `ignore`: services that failed before the deploy already.
pub fn watch(p: &Project, say: Say, ignore: &HashSet<String>) -> Res<Option<String>> {
    say(&format!("[CHECK] watching the containers for at least {STABLE_FOR}s..."));
    let begun = Instant::now();
    let (mut since, mut failed): (HashMap<(String, String), f64>, HashMap<String, f64>) = Default::default();
    loop {
        let now = begun.elapsed().as_secs_f64();
        let (mut waiting, mut only_health) = (vec![], true);
        let found: Vec<Container> = containers(p)?.into_iter().filter(|c| !ignore.contains(&c.service)).collect();
        if found.is_empty() { if !ignore.is_empty() { return Ok(None); } waiting.push("no container was started".to_string()); only_health = false; }
        for c in &found {
            let seen = *since.entry((c.id.clone(), c.started.clone())).or_insert(now);
            if c.status == "exited" && c.exit == 0 && ["no", "on-failure"].contains(&c.restart.as_str()) { continue; }  // a one-time job that finished
            if c.status == "running" {
                if c.health == "starting" { waiting.push(format!("{} is still starting (health check)", c.service)); }
                else if c.health == "unhealthy" { waiting.push(format!("{} is unhealthy", c.service)); only_health = false; }
                else if now - seen < STABLE_FOR { waiting.push(format!("{} keeps restarting", c.service)); only_health = false; }
                continue;
            }
            only_health = false;
            let down = ["exited", "dead"].contains(&c.status.as_str());
            waiting.push(if down || c.status == "restarting" { format!("{} stopped with exit code {}", c.service, c.exit) } else { format!("{} is {}", c.service, c.status) });
            if down && c.restart == "no" && now - *failed.entry(c.id.clone()).or_insert(now) >= 3.0 * POLL { return Ok(waiting.pop()); }
        }
        if waiting.is_empty() { say("[CHECK] the containers are up and stable"); return Ok(None); }
        if now >= if only_health { HEALTH_LIMIT } else { WATCH_LIMIT } {
            if only_health { say(&format!("[CHECK] {}; not waiting any longer", waiting[0])); return Ok(None); }
            return Ok(Some(waiting.remove(0)));
        }
        jobs::pause(POLL)?;
    }
}

// ---------- one deploy ----------

/// Protects one deploy: begin() before the files change, save_data() right before the containers are
/// replaced, then done(), cancel() or roll_back().
pub struct Guard<'a> { p: Project, say: Say<'a>, data: bool, home: PathBuf, dir: PathBuf, before: Vec<Container>, was_branch: J, release: J, pub backup_id: Option<String>, pub tolerate: HashSet<String>, pub was_running: bool }

impl<'a> Guard<'a> {
    pub fn new(p: &Project, say: Say<'a>, data: bool) -> Guard<'a> {
        Guard { say, data: data && auto(p.id()), home: home(p.id()), dir: p.path(), before: vec![], was_branch: p.v("branch"), release: J::Null, backup_id: None, tolerate: HashSet::new(), was_running: false, p: p.clone() }
    }
    pub fn begin(&mut self) -> Res<()> {
        self.before = containers(&self.p)?;
        self.tolerate = self.before.iter().filter(|c| !c.fine()).map(|c| c.service.clone()).collect();
        self.was_running = self.before.iter().any(|c| c.status == "running");
        private(self.home.clone())?;
        self.release = read_json(&self.home.join("release/meta.json")).unwrap_or(J::Null);
        let started = self.home.join("started.json");
        if let Some(mut s) = read_json(&started).filter(|_| self.was_running && self.tolerate.is_empty()) {  // restarted with edited settings, and that works
            let i = images(&self.before);
            if i != json!([]) { s["images"] = i; }
            self.release = s;
            self.save_release()?;
        }
        let _ = fs::remove_file(started);
        if self.release.is_null() { self.release = release_of(&self.p, &self.before); self.save_release()?; }
        let pending = self.home.join("pending");
        if pending.join("meta.json").exists() { return Ok(()); }
        remove_tree(&pending);
        private(pending.clone())?;
        let mut sums: Map<String, J> = manifest(&self.dir).into_iter().map(|(k, v)| (k, json!({"sha1": v["sha1"]}))).collect();
        let mut names = vec![];
        if !sums.is_empty() { names = sums.keys().filter(|r| self.dir.join(r).is_file()).cloned().collect(); names.push(MANIFEST.into()); }
        else if self.dir.is_dir() {  // never synced yet: everything but the app's data folders
            let here = real(&self.dir);
            let mut skip: HashSet<String> = self.before.iter().flat_map(|c| &c.mounts).filter_map(|m| real(&m.source).strip_prefix(&here).ok().map(posix)).filter(|r| !r.is_empty()).collect();
            skip.insert(".git".into());
            names = entries(&self.dir, &skip)?.into_iter().filter(|r| !skip.contains(r) && self.dir.join(r).is_file()).collect();
            for r in &names { sums.insert(r.clone(), json!({"sha1": sha1(&self.dir.join(r))?})); }
        }
        tar(&self.dir, &names, &pending.join("code.tar.gz"))?;
        write_json(&pending.join("meta.json"), &json!({"files": sums}))
    }

    /// Copy the folder and the volumes while the app is paused. None when there is nothing yet.
    pub fn save_data(&mut self, kind: &str, note: &str) -> Res<Option<String>> {
        let say = self.say;
        if kind == "deploy" && !self.data { say("[BACKUP] skipped: backups are switched off for this deploy"); return Ok(None); }
        let vols = volumes(&self.p, &self.before)?;
        let known = self.release["images"].as_array().is_some_and(|a| !a.is_empty()) || !metas(&self.home).is_empty();
        if self.before.is_empty() && vols.is_empty() && kind == "deploy" && !known { return Ok(None); }  // first deploy
        let last = metas(&self.home).first().map(|m| m.f("size")).unwrap_or(0.0);
        if disk_space(&self.home).1 < MIN_FREE + (last * 1.2) as u64 { return fail("Not enough free disk space for a backup"); }
        let id = new_id();
        let part = private(self.home.join(format!("{id}.part")))?;
        match self.fill(&part, &id, vols, kind, note) {
            Err(e) => { remove_tree(&part); Err(e) }
            Ok((size, n, skipped)) => {
                self.backup_id = Some(id.clone());
                say(&format!("[BACKUP] saved {id} ({:.1} MB, {n} volume(s))", size as f64 / 1048576.0));
                for s in skipped { say(&format!("[BACKUP] not included: {s}")); }
                Ok(Some(id))
            }
        }
    }
    fn fill(&self, part: &Path, id: &str, vols: Vec<(String, Volume)>, kind: &str, note: &str) -> Res<(u64, usize, BTreeSet<String>)> {
        (self.say)("[BACKUP] saving the project folder and volumes...");
        let mut skipped = BTreeSet::new();
        let (usable, other): (Vec<_>, Vec<_>) = vols.into_iter().partition(|(_, v)| v.driver == "local" && !v.options);
        for (n, v) in other { skipped.insert(format!("volume {n} (driver {} with its own storage)", v.driver)); }
        let here = real(&self.dir);
        for m in self.before.iter().flat_map(|c| &c.mounts) { if m.kind == "bind" && m.rw && !m.source.ends_with(".sock") && !Path::new(&m.source).starts_with(&here) { skipped.insert(format!("server folder {}", m.source)); } }
        let image = if usable.is_empty() { String::new() } else { any_image(self.before.iter().map(|c| c.image_id.clone()).collect())? };
        let changed = self.changed();
        let mut saved = vec![];
        private(part.join("volumes"))?;
        {
            let _paused = Paused::new(&self.before, self.say)?;
            if self.dir.is_dir() { let names: Vec<String> = entries(&self.dir, &HashSet::new())?.into_iter().filter(|r| !changed.contains(r)).collect(); tar(&self.dir, &names, &part.join("data.tar.gz"))?; }
            for (i, (n, v)) in usable.iter().enumerate() {
                let f = format!("volumes/{i}.tar.gz");
                save_volume(&image, n, &part.join(&f))?;
                saved.push(json!({"name": n, "file": f, "labels": v.labels, "anonymous": v.anonymous, "service": v.service, "dest": v.dest}));
            }
        }
        fs::copy(self.home.join("pending/code.tar.gz"), part.join("code.tar.gz"))?;
        let (size, n) = (folder_size(part), saved.len());
        write_json(&part.join("meta.json"), &json!({"id": id, "kind": kind, "note": note, "created_at": utc(), "size": size, "ref": self.release["fields"]["branch"], "mode": self.p.mode(), "was_running": self.was_running,
            "changed": changed, "volumes": saved, "not_included": skipped, "release": self.release, "mounts": self.before.first().map(|c| mounts_json(&c.mounts)).unwrap_or(json!([])), "project": self.p.all()}))?;
        fs::rename(part, self.home.join(id))?;
        Ok((size, n, skipped))
    }
    /// The new version works: it becomes the one to go back to.
    pub fn done(&mut self) {
        let r = containers(&self.p).and_then(|c| { self.release = release_of(&self.p, &c); self.save_release() });
        if let Err(e) = r { return (self.say)(&format!("[BACKUP] warning: could not record this version for a rollback: {e}")); }
        remove_tree(&self.home.join("pending"));
        prune(self.p.id());
    }
    /// Nothing was replaced (up to date, failed pull or build): the old version still runs.
    pub fn cancel(&mut self) {
        let r = (|| {
            if !self.before.is_empty() { retag(&images(&self.before))?; }
            if self.p.v("branch") != self.was_branch { self.p.set(json!({"branch": self.was_branch}))?; }
            Ok::<_, Fail>(())
        })();
        if let Err(e) = r { return (self.say)(&format!("[BACKUP] warning: {e}")); }
        if self.changed().is_empty() { remove_tree(&self.home.join("pending")); }
    }
    /// Stop what a first deploy started, keeping its containers and data.
    pub fn halt(&self) {
        let r = containers(&self.p).and_then(|c| { let ids: Vec<&str> = c.iter().filter(|c| ["running", "restarting"].contains(&c.status.as_str())).map(|c| c.id.as_str()).collect(); if ids.is_empty() { Ok(String::new()) } else { dk_or(&[&["stop"], &ids[..]].concat(), None) } });
        if let Err(e) = r { (self.say)(&format!("[BACKUP] warning: {e}")); }
    }
    /// Put the version from before back. Data is left as it is; only when that version doesn't run with it
    /// either, the data from before the deploy is restored. `running`: its container was already put back.
    pub fn roll_back(&mut self, reason: &str, running: bool) -> String {
        let say = self.say;
        say(&format!("[ROLLBACK] the new version is taken back: {reason}"));
        if !self.was_running { return "There was no running version to go back to.".into(); }
        let problem = match self.code_back(running) { Ok(None) => { remove_tree(&self.home.join("pending")); return format!("Rolled back: the previous version ({}) is running again.", self.previous()); } Ok(Some(p)) => p, Err(e) => e.text() };
        say(&format!("[ROLLBACK] the previous version doesn't run with the current data: {problem}"));
        let Some(id) = self.backup_id.clone() else { return format!("The rollback did not work ({problem}) and there is no data backup of this deploy.") };
        match restore(&self.p, &id, say) {
            Ok(()) => format!("Rolled back: the previous version and its data from backup {id} are running again."),
            Err(e) => format!("The rollback did not work: {e}. Backup {id} is kept; restore it from the Backups list."),
        }
    }
    fn previous(&self) -> String { self.release["fields"].opt("branch").unwrap_or("last working one".into()) }
    fn code_back(&mut self, running: bool) -> Res<Option<String>> {
        (self.say)(&format!("[ROLLBACK] going back to {}...", self.previous()));
        let (changed, old) = (self.changed(), self.pending_files());
        for r in changed.iter().filter(|r| !old.contains_key(*r)) { let t = self.dir.join(r); if t.is_file() || t.is_symlink() { fs::remove_file(t)?; } }
        let mut want: HashSet<String> = changed.into_iter().filter(|r| old.contains_key(r)).collect();
        want.insert(MANIFEST.into());
        extract(&self.home.join("pending/code.tar.gz"), &self.dir, Some(&want))?;
        apply(&self.p, &self.release, true)?;
        let have = retag(&self.release["images"])?;
        if !running { run_containers(&self.p, self.say, !have, &self.before.first().map(|c| c.mounts.clone()).unwrap_or_default())?; }
        watch(&self.p, self.say, &self.tolerate)
    }
    fn pending_files(&self) -> Map<String, J> { read_json(&self.home.join("pending/meta.json")).and_then(|v| v["files"].as_object().cloned()).unwrap_or_default() }
    /// Source files that differ between the version before this deploy and the folder now.
    fn changed(&self) -> BTreeSet<String> {
        let (old, new) = (self.pending_files(), manifest(&self.dir));
        if new.is_empty() { return BTreeSet::new(); }
        let sum = |m: &Map<String, J>, k: &str| m.get(k).map(|v| v["sha1"].clone()).unwrap_or(J::Null);
        old.keys().chain(new.keys()).filter(|k| sum(&old, k) != sum(&new, k)).cloned().collect()
    }
    fn save_release(&self) -> Res<()> { keep_images(&self.release["images"]); write_json(&private(self.home.join("release"))?.join("meta.json"), &self.release) }
}

/// After Start or Restart, which can apply edited settings: the next deploy may treat them as good.
pub fn note_started(p: &Project) { let _ = private(home(p.id())).and_then(|h| write_json(&h.join("started.json"), &release_of(p, &[]))); }
/// Before source files change without a deploy (Pull only): keep the deployed ones.
pub fn keep_source(p: &Project, say: Say) -> Res<()> {
    match Guard::new(p, say, true).begin() { Err(e) if !e.is_stop() => { say(&format!("[BACKUP] warning: the current source could not be kept for a rollback: {e}")); Ok(()) } r => r }
}
/// Put back config files and settings; edits that get replaced stay in the file history.
fn apply(p: &Project, release: &J, keep: bool) -> Res<()> {
    for (name, content) in release["config"].as_object().into_iter().flatten() {
        let to = p.path().join(name);
        let data = content.as_str().and_then(|c| B64.decode(c).ok());
        let now = fs::read(&to).ok();
        if now == data { continue; }
        if keep && now.is_some() { keep_file(p, &to, "rollback")?; }
        match data { None => fs::remove_file(&to)?, Some(d) => { fs::create_dir_all(to.parent().unwrap())?; fs::write(&to, d)?; } }
    }
    p.set(release["fields"].clone())
}
fn run_containers(p: &Project, say: Say, build: bool, mounts: &[Mount]) -> Res<()> {
    let (dir, name, file) = (p.path(), p.name(), p.file());
    let mut a: Vec<String>;
    if p.mode() == "compose" { a = ["compose", "-f", &file, "up", "-d", "--remove-orphans", if build { "--build" } else { "--no-build" }].map(String::from).to_vec(); }
    else {
        if build && docker_live(&["build", "-t", &name, "."], &dir, say)? != 0 { return fail("The image could not be built again"); }
        dk_or(&["rm", "-f", &name], None)?;
        a = ["run", "-d", "--name", &name].map(String::from).to_vec();
        for m in mounts { a.extend(["-v".into(), format!("{}:{}{}", if m.kind == "volume" { &m.name } else { &m.source }, m.dest, if m.rw { "" } else { ":ro" })]); }
        a.push(name);
    }
    if docker_live(&a.iter().map(String::as_str).collect::<Vec<_>>(), &dir, say)? != 0 { return fail("The containers could not be started"); }
    Ok(())
}

// ---------- backup and restore on request ----------

pub fn create(p: &Project, say: Say, kind: &str, note: &str) -> Res<String> {
    let mut g = Guard::new(p, say, true);
    g.begin()?;
    let mut now = release_of(p, &g.before);  // as it is now, not as last deployed
    if now["images"] == json!([]) { now["images"] = g.release["images"].clone(); }
    g.release = now;
    keep_images(&g.release["images"]);
    let r = g.save_data(kind, note);
    if g.changed().is_empty() { remove_tree(&g.home.join("pending")); }
    r.map(|id| id.unwrap_or_default())
}
/// Put the project folder, volumes, settings and images back as they were in a backup.
pub fn restore(p: &Project, id: &str, say: Say) -> Res<()> {
    let base = home(p.id());
    let src = base.join(id);
    let m = meta(&base, id)?;
    let dir = p.path();
    let vols: Vec<J> = m["volumes"].as_array().cloned().unwrap_or_default();
    say(&format!("[RESTORE] checking backup {id}..."));
    for a in ["code.tar.gz", "data.tar.gz"].map(|f| src.join(f)).into_iter().filter(|a| a.exists()).chain(vols.iter().map(|v| src.join(v.s("file")))) { check_archive(&a)?; }
    let own = containers(p)?;
    for v in &vols {
        let n = v.s("name");
        let users = dk(&["ps", "-a", "-q", "--no-trunc", "--filter", &format!("volume={n}")])?;
        if let Some(u) = users.split_whitespace().find(|u| !own.iter().any(|c| c.id == *u)).filter(|_| !v.b("anonymous")) { return fail(format!("Volume {n} is also used by a container of another app ({}); nothing was changed", cut(u, 12))); }
    }
    let safety = create(p, say, "before-restore", &format!("before restoring {id}"))?;
    say(&format!("[RESTORE] the state from now is saved as {safety}"));
    let beside = |s: &str| dir.with_file_name(format!("{}{s}", dir.file_name().unwrap_or_default().to_string_lossy()));
    let (fresh, old) = (beside(".restore"), beside(".before-restore"));
    remove_tree(&fresh);
    remove_tree(&old);
    fs::create_dir_all(&fresh)?;
    let r = (|| {
        extract(&src.join("data.tar.gz"), &fresh, None)?;
        let mut only: HashSet<String> = m["changed"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        only.insert(MANIFEST.into());
        extract(&src.join("code.tar.gz"), &fresh, Some(&only))?;
        if let Ok(st) = fs::metadata(&dir) {
            fs::set_permissions(&fresh, st.permissions())?;
            #[cfg(unix)] { use std::os::unix::fs::MetadataExt; std::os::unix::fs::chown(&fresh, Some(st.uid()), Some(st.gid()))?; }
        }
        Ok(())
    })();
    if let Err(e) = r { remove_tree(&fresh); return if Fail::is_stop(&e) { Err(e) } else { fail(format!("The files could not be unpacked ({e}); nothing was changed")) }; }

    let done = jobs::shield("finishing the restore, because half a restore would damage the data", || -> Res<Option<String>> {
        say("[RESTORE] stopping the containers...");
        if !own.is_empty() && has_compose(p) { dk_or(&["compose", "-f", &p.file(), "down"], Some(&dir))?; }
        let left: Vec<String> = containers(p)?.into_iter().map(|c| c.id).collect();
        if !left.is_empty() { dk(&["rm", "-f"].into_iter().chain(left.iter().map(String::as_str)).collect::<Vec<_>>())?; }
        if dir.exists() { fs::rename(&dir, &old)?; }
        fs::rename(&fresh, &dir)?;
        let rel = &m["release"];
        let image = if vols.is_empty() { String::new() } else { any_image(rel["images"].as_array().into_iter().flatten().map(|i| i.s("id")).collect())? };
        let mut later = vec![];
        for v in &vols {
            let n = v.s("name");
            if v.b("anonymous") && m.s("mode") == "compose" { later.push(v); continue; }  // Compose gives these a new name: filled once the containers exist
            say(&format!("[RESTORE] volume {n}..."));
            if !dk(&["volume", "ls", "-q", "--filter", &format!("name=^{}$", regex::escape(&n))])?.trim().is_empty() { dk(&["volume", "rm", &n])?; }
            let mut a = vec!["volume".to_string(), "create".into()];
            for (k, x) in v["labels"].as_object().into_iter().flatten() { a.extend(["--label".into(), format!("{k}={}", x.as_str().unwrap_or(""))]); }
            a.push(n.clone());
            dk(&a.iter().map(String::as_str).collect::<Vec<_>>())?;
            fill_volume(&image, &n, &src.join(v.s("file")))?;
        }
        apply(p, rel, false)?;
        let have = retag(&rel["images"])?;
        if !later.is_empty() && has_compose(p) {
            let file = p.file();
            let mut a = vec!["compose", "-f", &file, "up", "--no-start"];
            if !have { a.push("--build"); }
            dk_in(&a, Some(&dir), 1800.0)?;
            let now = containers(p)?;
            for v in later { if let Some(x) = now.iter().filter(|c| c.service == v.s("service")).flat_map(|c| &c.mounts).find(|x| x.kind == "volume" && x.dest == v.s("dest")) { fill_volume(&image, &x.name, &src.join(v.s("file")))?; } }
        }
        let mut problem = None;
        if m.b("was_running") {
            say("[RESTORE] starting the containers...");
            run_containers(p, say, !have, &mounts_from(&m["mounts"]))?;
            problem = watch(p, say, &HashSet::new())?;
        }
        remove_tree(&old);
        remove_tree(&base.join("pending"));
        Ok(problem)
    });
    match done {
        Err(e) => { if !dir.exists() && old.exists() { let _ = fs::rename(&old, &dir); } remove_tree(&fresh); fail(format!("Restore stopped: {e}. The state from before it is backup {safety}")) }
        Ok(problem) => {
            write_json(&private(base.join("release"))?.join("meta.json"), &m["release"])?;
            if let Some(x) = problem { return fail(format!("Everything was restored, but {x}. The state from before is backup {safety}")); }
            say("[RESTORE] done");
            Ok(())
        }
    }
}
/// Make or restore a backup as an operation that can be followed. `arg`: the note, or the backup.
pub fn operation(p: Project, key: &str, what: &str, arg: &str) -> Res<()> {
    let log = Log::new(Some(p.id()), what, key);
    let (say, up) = (|t: &str| log.line(t), what.to_uppercase());
    say(&format!("[{up}] started"));
    let r = if what == "restore" { restore(&p, arg, &say).map(|_| { crate::deploy::remember(&p); log.end("success", &format!("[RESTORE] backup {arg} is restored")); }) }
        else { create(&p, &say, "manual", arg).map(|id| log.end("success", &format!("[BACKUP] {id} is ready"))) };
    r.map_err(|e| if e.is_stop() { jobs::stopped_tidy(if what == "restore" { "Nothing was changed." } else { "The unfinished backup was removed; the app goes on." }) } else { Fail::new(500, format!("[{up}] {e}")) })
}

// ---------- deleted projects ----------

/// Move a deleted project's backups away: its id can be given to a new project.
pub fn retire(p: &Project) -> Res<()> {
    let src = home(p.id());
    if !src.exists() { return Ok(()); }
    remove_tree(&src.join("pending"));
    let name: String = p.name().chars().map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '_' }).take(80).collect();
    Ok(fs::rename(src, private(base().join("deleted"))?.join(format!("{}-{name}", new_id())))?)
}
pub fn deleted() -> Vec<J> {
    let mut d: Vec<PathBuf> = fs::read_dir(base().join("deleted")).into_iter().flatten().flatten().map(|d| d.path()).collect();
    d.sort();
    d.iter().rev().filter_map(|d| { let m = metas(d); Some(json!({"key": d.file_name()?.to_string_lossy(), "name": m.first()?["project"]["name"], "backup": public(&m[0]), "size": m.iter().map(|m| m.i("size")).sum::<i64>()})) }).collect()
}
fn deleted_dir(key: &str) -> Res<PathBuf> {
    let d = base().join("deleted").join(key);
    if key.is_empty() || key == "." || key == ".." || !key.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) || !d.is_dir() { return missing("Deleted project not found"); }
    Ok(d)
}
pub fn purge(key: &str) -> Res<()> { remove_tree(&deleted_dir(key)?); prune_images(); Ok(()) }
/// Bring a deleted project back into the list; gives it and the backup to restore.
pub fn revive(key: &str) -> Res<(Project, String)> {
    let d = deleted_dir(key)?;
    let m = metas(&d);
    let Some(m) = m.first() else { return conflict("This project has no usable backup") };
    let mut row = m["project"].clone();
    let columns: Vec<String> = db::schema("sqlite", "app").iter().find(|t| t["name"] == "projects").unwrap()["columns"].as_array().unwrap().iter().map(|c| c[0].as_str().unwrap().into()).collect();
    let o = row.as_object_mut().unwrap();
    o.retain(|k, _| k != "id" && columns.contains(k));
    let main = db::main();
    if main.val("SELECT COUNT(*) FROM projects WHERE name = ?", &[row["name"].clone()])? != 0 || Path::new(&row.s("deploy_path")).exists() { return conflict(format!("A project or folder named {} exists already", row.s("name"))); }
    if main.get("access_tokens", row.i("token_id"))?.is_none() { row["token_id"] = J::Null; }
    let p = Project::get(main.insert("projects", row)?)?;
    remove_tree(&home(p.id()));  // leftovers of an older project with this id
    fs::rename(d, home(p.id()))?;
    Ok((p, m.s("id")))
}

// ---------- file history ----------

/// Copy a file or folder before it is changed or deleted.
pub fn keep_file(p: &Project, target: &Path, action: &str) -> Res<Option<String>> {
    if !target.exists() { return Ok(None); }
    let rel = real(target).strip_prefix(real(p.path())).map(posix).map_err(|_| Fail::new(400, "Invalid path"))?;
    let is_dir = target.is_dir();
    let size = if is_dir { folder_size(target) } else { fs::metadata(target)?.len() };
    let too_big = || Fail::new(507, format!("{rel} is too large to keep a copy of ({} MB); make a backup and remove it with the project terminal", size >> 20));
    if size > MAX_KEPT_FILE || disk_space(&home(p.id())).1 < MIN_FREE / 16 + size { return Err(too_big()); }
    let hist = private(private(home(p.id()))?.join("files"))?;
    let id = new_id();
    let d = private(hist.join(&id))?;
    let r = (|| {
        if is_dir { tar(target, &entries(target, &HashSet::new())?, &d.join("folder.tar.gz"))?; } else { copy_file(target, &d.join("content"))?; }
        write_json(&d.join("meta.json"), &json!({"id": id, "path": rel, "action": action, "is_dir": is_dir, "size": size, "created_at": utc()}))
    })();
    if r.is_err() { remove_tree(&d); }
    for m in metas(&hist).iter().skip(FILE_HISTORY) { remove_tree(&hist.join(m.s("id"))); }
    r.map(|_| Some(id))
}
pub fn file_history(id: i64, path: &str) -> Vec<J> { metas(&home(id).join("files")).into_iter().filter(|m| path.is_empty() || m.s("path") == path).collect() }
/// Put an old copy back; what it replaces is kept as well.
pub fn restore_file(p: &Project, id: &str) -> Res<String> {
    let hist = home(p.id()).join("files");
    let m = meta(&hist, id)?;
    let (rel, dir) = (m.s("path"), real(p.path()));
    let to = real(dir.join(&rel));
    if to == dir || !to.starts_with(&dir) { return conflict("That path now leads outside the project folder"); }
    if to.exists() && to.is_dir() != m.b("is_dir") { return conflict(format!("{rel} is now a {}; move it first", if to.is_dir() { "folder" } else { "file" })); }
    keep_file(p, &to, "restore")?;
    if m.b("is_dir") { fs::create_dir_all(&to)?; extract(&hist.join(id).join("folder.tar.gz"), &to, None)?; return Ok(rel); }
    let data = fs::read(hist.join(id).join("content"))?;
    fs::create_dir_all(to.parent().unwrap())?;
    fs::write(&to, &data)?;  // in place: a new inode would detach a bind-mounted file
    let field = match rel.as_str() { ".env" => "env_content", "Dockerfile" => "dockerfile_content", r if r == p.s("compose_file") => "compose_content", _ => "" };
    if !field.is_empty() { let mut v = json!({}); v[field] = json!(String::from_utf8_lossy(&data)); p.set(v)?; }
    Ok(rel)
}

#[test]
fn ids_and_archives() {
    assert!(is_id(&new_id()) && !is_id("../x"));
    let t = std::env::temp_dir().join(format!("dl-{}", random_hex(4)));
    let (a, b) = (t.join("a"), t.join("b"));
    fs::create_dir_all(a.join("x/y")).unwrap();
    fs::create_dir_all(&b).unwrap();
    fs::write(a.join("x/y/1"), "one").unwrap();
    fs::write(a.join("2"), vec![7; 300_000]).unwrap();
    let n = entries(&a, &HashSet::new()).unwrap();
    assert_eq!(n, ["2", "x", "x/y", "x/y/1"]);
    tar(&a, &n, &t.join("t.gz")).unwrap();
    check_archive(&t.join("t.gz")).unwrap();
    extract(&t.join("t.gz"), &b, Some(&HashSet::from(["x/y/1".to_string()]))).unwrap();
    assert!(!b.join("2").exists() && fs::read(b.join("x/y/1")).unwrap() == b"one");
    extract(&t.join("t.gz"), &b, None).unwrap();
    assert_eq!(fs::read(b.join("2")).unwrap().len(), 300_000);
    remove_tree(&t);
}
/// Every kept image: its tag, and the id of the project it belongs to.
pub fn kept() -> Vec<(String, String)> {
    let mut out = vec![];
    for s in fs::read_dir(base()).into_iter().flatten().flatten().map(|d| d.path()) { for d in fs::read_dir(&s).into_iter().flatten().flatten() { if let Some(m) = read_json(&d.path().join("meta.json")) {
        let r = if m["release"].is_object() { &m["release"] } else { &m };
        for i in r["images"].as_array().into_iter().flatten() { out.push((tag_of(&i.s("id")).split(':').nth(1).unwrap().into(), s.file_name().unwrap().to_string_lossy().into_owned())); }
    } } }
    out
}
