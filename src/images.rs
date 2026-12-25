//! Docker images: search, download, and a look inside (settings, layers, files) without running them.
use crate::{docker, jobs, util::*};
use serde_json::{json, Value as J};
use std::{collections::{BTreeMap, HashMap}, io::{BufReader, Read}, path::Path, process::Stdio, sync::{Arc, Mutex}, time::Instant};

const LABEL: &str = "dockliner.look=1";  // containers made only to read an image; they are never started
const MAX_ENTRIES: usize = 400_000;
const MAX_VIEW: u64 = 1 << 20;

fn dk(args: &[&str], timeout: f64) -> Res<String> {
    let d = docker::try_run(args, None, timeout)?;
    if d.ok() { Ok(d.out) } else { bad(tail(if d.all().trim().is_empty() { "Docker did not answer" } else if d.err.trim().is_empty() { &d.out } else { &d.err }.trim(), 400)) }
}
fn name(r: &str) -> Res<&str> {
    let r = r.trim();
    if r.len() <= 330 && regex::Regex::new(r"^[a-z0-9][A-Za-z0-9_.\-/:]*(@sha256:[0-9a-f]+)?$").unwrap().is_match(r) { Ok(r) } else { bad("Write an image name such as nginx, nginx:1.27 or ghcr.io/owner/app:latest") }
}
fn lines(t: String) -> Vec<J> { t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect() }
pub fn search(term: &str) -> Res<Vec<J>> {
    let t = term.trim();
    if !regex::Regex::new(r"^\w[\w.\-/ ]{0,80}$").unwrap().is_match(t) { return bad("Search with letters and numbers"); }
    Ok(lines(dk(&["search", "--limit", "25", "--no-trunc", "--format", "{{json .}}", t], 25.0)?).iter().map(|i| json!({"name": i["Name"], "about": i.s("Description"), "stars": i.i("StarCount"), "official": (["true", "[ok]"].contains(&i.s("IsOfficial").to_lowercase().as_str()))})).collect())
}

// ---------- download ----------

static PULLS: Mutex<Vec<(J, HashMap<String, bool>)>> = Mutex::new(vec![]);
pub fn pulls() -> Vec<J> { PULLS.lock().unwrap().iter().rev().map(|p| p.0.clone()).collect() }
pub fn pull(image: &str) -> Res<J> {
    let mut r = name(image)?.to_string();
    if !r.rsplit('/').next().unwrap().contains(':') && !r.contains('@') { r += ":latest"; }
    let key = format!("image-pull:{r}");
    jobs::claim(&key, "An image download", "image", &key, None).map_err(|_| Fail::new(400, format!("{r} is being downloaded already")))?;
    {
        let mut g = PULLS.lock().unwrap();
        g.retain(|p| p.0["ref"] != r.as_str());
        if g.len() >= 20 { g.remove(0); }
        g.push((json!({"ref": r, "job": key, "state": "running", "done": 0, "total": 0, "line": "Asking the registry", "at": now()}), HashMap::new()));
    }
    let what = r.clone();
    let set = move |f: &dyn Fn(&mut J, &mut HashMap<String, bool>)| { if let Some(p) = PULLS.lock().unwrap().iter_mut().find(|p| p.0["ref"] == what.as_str()) { f(&mut p.0, &mut p.1); } };
    let image = r.clone();
    jobs::start(key, move || {
        let done = jobs::stream(&docker::cmd(&["pull", &image]), Path::new("."), &|l| set(&|p, layers| {
            p["line"] = json!(tail(l, 300));
            if let Some((id, s)) = l.split_once(": ").filter(|x| x.0.len() == 12 && x.0.bytes().all(|b| b.is_ascii_hexdigit())) {
                layers.insert(id.into(), s.starts_with("Pull complete") || s.starts_with("Already exists"));
                p["done"] = json!(layers.values().filter(|x| **x).count());
                p["total"] = json!(layers.len());
            }
        }));
        docker::clear();
        match done {
            Ok(0) => set(&|p, _| { p["state"] = json!("done"); p["line"] = json!("Downloaded"); p["done"] = p["total"].clone(); }),
            Ok(_) => set(&|p, _| p["state"] = json!("error")),
            Err(e) => { let (s, l) = if e.is_stop() { ("stopped", "Stopped".into()) } else { ("error", tail(&e.text(), 300)) }; set(&|p, _| { p["state"] = json!(s); p["line"] = json!(l); }) }
        }
        Ok(())
    });
    Ok(json!({"ref": r}))
}

// ---------- what is inside ----------

fn inspect(r: &str) -> Res<J> { Ok(serde_json::from_str::<J>(&dk(&["image", "inspect", name(r)?], 60.0)?)?[0].clone()) }
pub fn details(r: &str) -> Res<J> {
    let (i, made) = (inspect(r)?, regex::Regex::new(r"^/bin/sh -c (#\(nop\)\s*)?").unwrap());
    let c = &i["Config"];
    let mut layers: Vec<J> = lines(dk(&["history", "--no-trunc", "--format", "{{json .}}", &i.s("Id")], 60.0)?).iter()
        .map(|h| json!({"step": cut(&made.replace(&h.s("CreatedBy"), "").split_whitespace().collect::<Vec<_>>().join(" "), 2000), "size": h.s("Size"), "created": h.s("CreatedSince")})).collect();
    layers.reverse();
    let or = |v: &J, d: J| if v.is_null() { d } else { v.clone() };
    let keys = |v: &J| { let mut k: Vec<String> = v.as_object().into_iter().flat_map(|m| m.keys().cloned()).collect(); k.sort(); k };
    Ok(json!({"id": i["Id"], "tags": or(&i["RepoTags"], json!([])), "digests": or(&i["RepoDigests"], json!([])), "created": i["Created"], "size": i.i("Size"), "os": i["Os"], "arch": i["Architecture"], "env": or(&c["Env"], json!([])),
        "entrypoint": or(&c["Entrypoint"], json!([])), "cmd": or(&c["Cmd"], json!([])), "workdir": c.opt("WorkingDir").unwrap_or("/".into()), "user": c.opt("User").unwrap_or("root".into()), "ports": keys(&c["ExposedPorts"]), "volumes": keys(&c["Volumes"]), "labels": or(&c["Labels"], json!({})), "layers": layers}))
}
/// A container of the image that is never started, only to read its files; removed at the end.
struct Look(String);
impl Look {
    fn new(image: &str) -> Res<Look> {
        // The command is never run, but some images have none and Docker wants one.
        let o = dk(&["create", "--pull", "never", "--network", "none", "--label", LABEL, "--name", &format!("dockliner-look-{}", random_hex(4)), image, "look"], 60.0)?;
        Ok(Look(o.trim().lines().last().unwrap_or("").into()))
    }
}
impl Drop for Look { fn drop(&mut self) { docker::run(&["rm", "-f", "-v", &self.0], None, 60.0); } }

#[derive(Default)]
struct Index { state: &'static str, seen: usize, cut: bool, error: String, at: Option<Instant>, folders: HashMap<String, BTreeMap<String, J>>, sizes: HashMap<String, u64> }
fn index(image: &str, into: &Mutex<Index>) -> Res<()> {
    let look = Look::new(image)?;
    let mut p = jobs::command(&docker::cmd(&["export", &look.0]), None).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut folders: HashMap<String, BTreeMap<String, J>> = HashMap::from([(String::new(), BTreeMap::new())]);
    let (mut n, mut short) = (0, false);
    let r = (|| -> Res<()> {
        for e in tar::Archive::new(BufReader::with_capacity(1 << 20, p.stdout.take().unwrap())).entries()? {
            let e = e?;
            let path = posix(&e.path()?);
            let path = path.trim_matches('/').trim_start_matches("./").to_string();
            if path.is_empty() || path == "." { continue; }
            let (up, name) = path.rsplit_once('/').unwrap_or(("", &path));
            let (h, t) = (e.header(), e.header().entry_type());
            let to = if t.is_symlink() || t.is_hard_link() { e.link_name()?.map(|l| posix(&l)).unwrap_or_default() } else { String::new() };
            folders.entry(up.into()).or_default().insert(name.into(), json!({"name": name, "kind": if t.is_dir() { "dir" } else if t.is_symlink() { "link" } else { "file" }, "size": e.size(), "mode": format!("{:o}", h.mode()? & 0o7777), "to": to}));
            if t.is_dir() { folders.entry(path).or_default(); }
            n += 1;
            if n % 500 == 0 { into.lock().unwrap().seen = n; }
            if n >= MAX_ENTRIES { short = true; break; }
        }
        Ok(())
    })();
    let _ = p.kill();
    let _ = p.wait();
    r?;
    let mut sizes: HashMap<String, u64> = HashMap::new();
    for (folder, items) in &folders {
        let own: u64 = items.values().filter(|i| i["kind"] == "file").map(|i| i.i("size") as u64).sum();
        let mut key = folder.as_str();
        loop { *sizes.entry(key.into()).or_default() += own; if key.is_empty() { break; } key = key.rsplit_once('/').map(|x| x.0).unwrap_or(""); }
    }
    let mut g = into.lock().unwrap();
    (g.folders, g.sizes, g.seen, g.cut, g.state) = (folders, sizes, n, short, "ready");
    Ok(())
}
/// The files in one folder. The first time all of the image is read: `state` is then "reading".
pub fn files(r: &str, path: &str) -> Res<J> {
    static ALL: Mutex<Vec<(String, Arc<Mutex<Index>>)>> = Mutex::new(vec![]);
    let image = inspect(r)?.s("Id");
    let e = {
        let mut g = ALL.lock().unwrap();
        g.retain(|x| { let i = x.1.lock().unwrap(); x.0 != image || i.state != "error" || i.at.is_some_and(|a| a.elapsed().as_secs() <= 5) });
        let e = match g.iter().position(|x| x.0 == image) { Some(i) => g.remove(i), None => {
            let new = Arc::new(Mutex::new(Index { state: "reading", at: Some(Instant::now()), ..Default::default() }));
            let (i, n) = (image.clone(), new.clone());
            thread("read image", move || if let Err(e) = index(&i, &n) { let mut g = n.lock().unwrap(); g.state = "error"; g.error = cut(&e.text(), 400); g.at = Some(Instant::now()); });
            (image, new)
        } };
        g.push(e.clone());
        if g.len() > 3 { g.remove(0); }
        e.1
    };
    let g = e.lock().unwrap();
    if g.state != "ready" { return Ok(json!({"state": g.state, "seen": g.seen, "error": g.error})); }
    let path = path.trim_matches('/');
    let Some(items) = g.folders.get(path) else { return bad("This folder is not in the image") };
    let mut out: Vec<J> = items.values().cloned().map(|mut i| { if i["kind"] == "dir" { i["size"] = json!(g.sizes.get(format!("{path}/{}", i.s("name")).trim_matches('/')).unwrap_or(&0)); } i }).collect();
    out.sort_by_key(|i| (i["kind"] != "dir", i.s("name").to_lowercase()));
    Ok(json!({"state": "ready", "path": path, "cut": g.cut, "total": g.seen, "items": out}))
}
pub fn read(r: &str, path: &str) -> Res<J> {
    let image = inspect(r)?.s("Id");
    if path.trim_matches('/').is_empty() || path.contains('\0') { return bad("Choose a file"); }
    let look = Look::new(&image)?;
    let mut p = jobs::command(&docker::cmd(&["cp", "-L", &format!("{}:/{}", look.0, path.trim_matches('/')), "-"]), None).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let got = (|| -> Res<(u64, Vec<u8>)> {
        let mut a = tar::Archive::new(p.stdout.take().unwrap());
        let Some(e) = a.entries()?.next() else { return bad("The file could not be read") };
        let e = e.map_err(|_| Fail::new(400, "The file could not be read"))?;
        if !e.header().entry_type().is_file() { return bad("This is not a file"); }
        let (size, mut b) = (e.size(), vec![]);
        e.take(MAX_VIEW).read_to_end(&mut b)?;
        Ok((size, b))
    })();
    let _ = p.kill();
    let _ = p.wait();
    let (size, b) = got?;
    let binary = b[..b.len().min(8000)].contains(&0);
    Ok(json!({"path": path, "size": size, "binary": binary, "cut": size > b.len() as u64, "text": if binary { String::new() } else { String::from_utf8_lossy(&b).into_owned() }}))
}
/// Containers of a look that was cut short by a restart.
pub fn sweep() { for c in dk(&["ps", "-a", "-q", "--filter", &format!("label={LABEL}")], 60.0).unwrap_or_default().split_whitespace() { docker::run(&["rm", "-f", "-v", c], None, 60.0); } }
