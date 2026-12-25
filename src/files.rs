//! The files of the whole server, for the administrator in the browser. There is no MCP tool for this.
use crate::{config, util::*};
use serde_json::{json, Value as J};
use std::{fs, io::{self, ErrorKind, Read, Write}, path::{Component, Path, PathBuf}, time::{Duration, Instant, UNIX_EPOCH}};

const MAX_EDIT: usize = 3 << 20;
const MAX_ZIP: u64 = 4 << 30;
const MAX_LIST: usize = 5000;
// Without these the server, or DockLiner, does not start again.
const KEEP: &[&str] = &["/", "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib32", "/lib64", "/opt", "/proc", "/root", "/run", "/sbin", "/srv", "/sys", "/tmp", "/usr", "/var", "/usr/bin", "/usr/lib", "/usr/sbin", "/var/lib", "/var/lib/docker", "/etc/ssh", "/www", "/www/server", "/www/wwwroot"];

fn trash_dir() -> PathBuf { config::root().join("backups/trash") }
/// Problems of the file system as answers a person can use.
pub fn plain(e: io::Error) -> Fail { if e.kind() == ErrorKind::PermissionDenied { Fail::new(403, "DockLiner may not do this here (permission denied)") } else { let t = e.to_string(); Fail::new(400, t.split(" (os error").next().unwrap()) } }
fn there(p: &Path) -> bool { fs::symlink_metadata(p).is_ok() }
fn real_dir(p: &Path) -> bool { fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) }

/// Links in the folders are followed, the last part is not: a link is handled as a link.
pub fn resolve(path: &str) -> Res<PathBuf> {
    let p = Path::new(path);
    if path.contains('\0') || !p.is_absolute() { return bad("Give the full path"); }
    let mut clean = PathBuf::new();
    for c in p.components() { match c { Component::ParentDir => { clean.pop(); } Component::CurDir => {} c => clean.push(c) } }
    match (clean.parent(), clean.file_name()) {
        (Some(up), Some(name)) => if up.exists() { Ok(real(up).join(name)) } else { bad("That folder does not exist") },
        _ => Ok(clean),
    }
}
fn guard(p: &Path) -> Res<()> {
    let (root, t) = (config::root(), show(p));
    let system = if cfg!(windows) { ["SystemRoot", "ProgramFiles", "ProgramData", "ProgramFiles(x86)", "USERPROFILE"].iter().filter_map(|k| std::env::var(k).ok()).chain(["C:\\Users".into()]).any(|s| s.eq_ignore_ascii_case(&t)) } else { KEEP.contains(&t.as_str()) || ["/proc", "/sys", "/dev"].iter().any(|k| p.starts_with(k)) };
    #[cfg(unix)] let mounted = { use std::os::unix::fs::MetadataExt; matches!((fs::symlink_metadata(p), p.parent().map(fs::symlink_metadata)), (Ok(a), Some(Ok(b))) if a.is_dir() && a.dev() != b.dev()) };
    #[cfg(not(unix))] let mounted = false;
    if p.parent().is_none() || system || root.starts_with(p) || mounted { return bad(format!("{t} is needed by the server, so it can't be moved or deleted here")); }
    Ok(())
}
fn name_ok(n: &str) -> Res<&str> { if n.is_empty() || n == "." || n == ".." || n.contains(['/', '\\', '\0']) || n.len() > 255 { bad("This name can't be used") } else { Ok(n) } }

#[cfg(unix)]
fn owner(uid: u32, gid: u32) -> String {
    let look = |file: &str, id: u32| fs::read_to_string(file).unwrap_or_default().lines().find_map(|l| { let c: Vec<&str> = l.split(':').collect(); (c.get(2)?.parse() == Ok(id)).then(|| c[0].to_string()) }).unwrap_or(id.to_string());
    static SEEN: std::sync::Mutex<Option<(Instant, std::collections::HashMap<(u32, u32), String>)>> = std::sync::Mutex::new(None);
    let mut g = SEEN.lock().unwrap();
    if g.as_ref().is_none_or(|x| x.0.elapsed().as_secs() > 30) { *g = Some((Instant::now(), Default::default())); }
    g.as_mut().unwrap().1.entry((uid, gid)).or_insert_with(|| format!("{}:{}", look("/etc/passwd", uid), look("/etc/group", gid))).clone()
}
fn entry(p: &Path) -> io::Result<J> {
    let m = fs::symlink_metadata(p)?;
    let link = m.file_type().is_symlink();
    let dir = if link { p.is_dir() } else { m.is_dir() };
    let changed = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    #[cfg(unix)] let (mode, who) = { use std::os::unix::fs::MetadataExt; (format!("{:03o}", m.mode() & 0o7777), owner(m.uid(), m.gid())) };
    #[cfg(not(unix))] let (mode, who) = (if m.permissions().readonly() { "444" } else { "666" }.to_string(), String::new());
    Ok(json!({"name": p.file_name().unwrap_or_default().to_string_lossy(), "path": show(p), "kind": if dir { "dir" } else if link || m.is_file() { "file" } else { "other" }, "link": if link { fs::read_link(p).map(show).unwrap_or_default() } else { String::new() },
        "size": if dir { 0 } else { m.len() }, "changed": changed, "mode": mode, "owner": who}))
}
pub fn places() -> Vec<J> {
    let mut out = vec![json!({"name": "Projects", "path": show(real(config::projects_dir()))}), json!({"name": "DockLiner", "path": show(config::root())})];
    if cfg!(windows) { out.extend(sysinfo::Disks::new_with_refreshed_list().iter().map(|d| json!({"name": show(d.mount_point()), "path": show(d.mount_point())}))); return out; }
    out.push(json!({"name": "Server", "path": "/"}));
    out.extend([("Home", std::env::var("HOME").unwrap_or("/root".into())), ("Sites", "/www/wwwroot".into()), ("Logs", "/var/log".into()), ("Settings", "/etc".into())].into_iter().filter(|p| Path::new(&p.1).is_dir()).map(|(n, p)| json!({"name": n, "path": p})));
    out
}
pub fn listing(path: &str) -> Res<J> {
    let p = real(resolve(&if path.is_empty() { show(real(config::projects_dir())) } else { path.into() })?);
    if !p.is_dir() { return bad("This folder does not exist"); }
    let (mut items, mut more) = (vec![], 0);
    for e in fs::read_dir(&p).map_err(plain)?.flatten() { if items.len() >= MAX_LIST { more += 1; } else if let Ok(i) = entry(&e.path()) { items.push(i); } }
    items.sort_by_key(|i| (i["kind"] != "dir", i.s("name").to_lowercase()));
    let (total, free) = disk_space(&p);
    Ok(json!({"path": show(&p), "parent": p.parent().map(show).unwrap_or_default(), "items": items, "more": more, "sep": std::path::MAIN_SEPARATOR_STR, "free": free, "total": total}))
}
/// DockLiner's own .env holds its passwords: the Config page asks for the password before it shows them.
fn own_secret(p: &Path) -> Res<()> { if *p == real(".env") { return bad("This is DockLiner's own .env. Open it under Settings, Config, with your password."); } Ok(()) }
pub fn regular(path: &str) -> Res<PathBuf> {
    let p = real(resolve(path)?);
    if cfg!(unix) && ["/proc", "/sys", "/dev"].iter().any(|k| p.starts_with(k)) { return bad("Files of the running kernel can't be opened here"); }  // some never end
    if !p.exists() { return bad("This file does not exist"); }
    if !p.is_file() { return bad("This is not a file"); }
    own_secret(&p)?;
    Ok(p)
}
fn version(m: &fs::Metadata) -> String { m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos().to_string()).unwrap_or_default() }
pub fn read(path: &str) -> Res<J> {
    let p = regular(path)?;
    let m = fs::metadata(&p).map_err(plain)?;
    let mut b = vec![];
    fs::File::open(&p).and_then(|f| f.take(MAX_EDIT as u64 + 1).read_to_end(&mut b)).map_err(plain)?;
    if b[..b.len().min(8000)].contains(&0) { return Ok(json!({"path": show(p), "size": m.len(), "binary": true, "text": "", "version": "", "cut": false})); }
    let cut = b.len() > MAX_EDIT;
    b.truncate(MAX_EDIT);
    let why = if cut { "This file is too big to edit here." } else if std::str::from_utf8(&b).is_err() { "This file is not UTF-8 text, so saving it here would damage it." } else { "" };
    Ok(json!({"path": show(p), "size": m.len(), "binary": false, "text": String::from_utf8_lossy(&b), "cut": cut, "version": version(&m), "readonly": why}))
}
/// `seen` is the version read() gave: a file that changed since then is not overwritten.
pub fn write(path: &str, text: &str, seen: &str, new: bool) -> Res<J> {
    let mut p = resolve(path)?;
    if p.is_symlink() { p = real(&p); }
    if text.len() > MAX_EDIT { return bad("This is too big to save here"); }
    if new {
        name_ok(&p.file_name().unwrap_or_default().to_string_lossy())?;
        fs::OpenOptions::new().write(true).create_new(true).open(&p).and_then(|mut f| f.write_all(text.as_bytes())).map_err(plain)?;
    } else {
        p = regular(&show(&p))?;
        let old = fs::metadata(&p).map_err(plain)?;
        if seen != version(&old) { return conflict("This file changed on the server after you opened it. Open it again first."); }
        let tmp = p.with_file_name(format!(".dl-{}", random_hex(6)));
        let r = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            fs::set_permissions(&tmp, old.permissions())?;
            #[cfg(unix)] { use std::os::unix::fs::MetadataExt; std::os::unix::fs::chown(&tmp, Some(old.uid()), Some(old.gid()))?; fs::set_permissions(&tmp, old.permissions())?; }
            // One file mounted into a container can't be replaced, only written.
            match fs::rename(&tmp, &p) { Err(e) if [ErrorKind::ResourceBusy, ErrorKind::CrossesDevices].contains(&e.kind()) => fs::write(&p, text), r => r }
        })();
        let _ = fs::remove_file(&tmp);
        r.map_err(plain)?;
    }
    Ok(json!({"path": show(&p), "version": version(&fs::metadata(&p).map_err(plain)?), "size": text.len()}))
}
pub fn make_folder(folder: &str, name: &str) -> Res<String> { let p = real(resolve(folder)?).join(name_ok(name)?); fs::create_dir(&p).map_err(plain)?; Ok(show(p)) }
/// `to`: a new name, or a full path to move it there. Nothing is overwritten.
pub fn rename(path: &str, to: &str) -> Res<String> {
    let p = resolve(path)?;
    if !there(&p) { return bad("This does not exist any more"); }
    own_secret(&real(&p))?;
    guard(&p)?;
    let full = Path::new(to).is_absolute();
    let mut t = if full { resolve(to)? } else { p.with_file_name(name_ok(to)?) };
    if full && t.is_dir() && t != p { t = t.join(p.file_name().unwrap()); }
    if there(&t) && !(cfg!(windows) && show(&t).eq_ignore_ascii_case(&show(&p))) { return conflict(format!("{} exists already", show(&t))); }
    if real_dir(&p) && t != p && real(&t).starts_with(real(&p)) { return bad("A folder can't be moved into itself"); }
    match fs::rename(&p, &t) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => { copy_any(&p, &t).inspect_err(|_| erase_path(&t).unwrap_or(())).map_err(plain)?; erase_path(&p).map_err(plain)?; }
        r => r.map_err(plain)?,
    }
    Ok(show(t))
}
fn copy_any(p: &Path, t: &Path) -> io::Result<()> { if real_dir(p) { copy_tree(p, t) } else { copy_file(p, t) } }
pub fn copy(path: &str, to: &str) -> Res<String> {
    let (p, folder) = (resolve(path)?, real(resolve(to)?));
    if !folder.is_dir() { return bad("The folder to copy to does not exist"); }
    own_secret(&real(&p))?;
    if !there(&p) { return bad("This does not exist any more"); }
    if real_dir(&p) && folder.starts_with(real(&p)) { return bad("A folder can't be copied into itself"); }
    let (stem, ext) = (p.file_stem().unwrap_or_default().to_string_lossy().into_owned(), p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default());
    let mut t = folder.join(p.file_name().unwrap_or_default());
    for n in 2.. { if !there(&t) { break; } t = folder.join(format!("{stem} ({n}){ext}")); }
    copy_any(&p, &t).map_err(plain)?;
    Ok(show(t))
}
pub fn chmod(path: &str, mode: &str) -> Res<()> {
    if cfg!(windows) { return bad("Windows has no such permissions"); }
    let m = u32::from_str_radix(mode, 8).ok().filter(|_| [3, 4].contains(&mode.len()) && !mode.starts_with('+'));
    let Some(m) = m else { return bad("Write the permissions as numbers, such as 644 or 755") };
    let p = resolve(path)?;
    guard(&p)?;
    if p.is_symlink() { return bad("A link has no permissions of its own"); }
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(&p, fs::Permissions::from_mode(m)).map_err(plain)?; }
    let _ = (m, p);
    Ok(())
}
pub fn size_of(path: &str) -> Res<J> {
    let (end, mut total, mut n) = (Instant::now() + Duration::from_secs(20), 0, 0);
    for e in walkdir::WalkDir::new(resolve(path)?).into_iter().flatten() {
        if !e.file_type().is_dir() { total += e.path().symlink_metadata().map(|m| m.len()).unwrap_or(0); n += 1; }
        if Instant::now() > end { return Ok(json!({"size": total, "files": n, "complete": false})); }
    }
    Ok(json!({"size": total, "files": n, "complete": true}))
}

// ---------- trash ----------

fn meta(d: &Path) -> Option<J> { serde_json::from_slice(&fs::read(d.join("meta.json")).ok()?).ok() }
fn erase_path(p: &Path) -> io::Result<()> { if real_dir(p) { fs::remove_dir_all(p) } else { fs::remove_file(p) } }
pub fn remove(path: &str, forever: bool) -> Res<()> {
    let (p, trash) = (resolve(path)?, trash_dir());
    if !there(&p) { return bad("This does not exist any more"); }
    guard(&p)?;
    if p.starts_with(&trash) { return bad("Use the trash list for this"); }
    if forever { return erase_path(&p).map_err(plain); }
    let slot = trash.join(format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), random_hex(3)));
    fs::create_dir_all(&slot).map_err(plain)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&trash, fs::Permissions::from_mode(0o700)); }
    fs::write(slot.join("meta.json"), json!({"from": show(&p), "at": now(), "dir": real_dir(&p)}).to_string()).map_err(plain)?;
    fs::rename(&p, slot.join("item")).map_err(|e| { remove_tree(&slot); if e.kind() == ErrorKind::CrossesDevices { Fail::new(409, "This is on another disk, so it can't go to the trash. It can only be deleted for good.") } else { plain(e) } })
}
pub fn trash() -> Vec<J> {
    let mut d: Vec<PathBuf> = fs::read_dir(trash_dir()).into_iter().flatten().flatten().map(|d| d.path()).collect();
    d.sort();
    d.iter().rev().filter_map(|d| { let m = meta(d)?; Some(json!({"id": d.file_name()?.to_string_lossy(), "from": m["from"], "at": m["at"], "dir": m["dir"]})) }).collect()
}
fn slot(id: &str) -> Res<(PathBuf, J)> { let d = trash_dir().join(name_ok(id)?); let m = meta(&d).ok_or(Fail::new(400, "This is not in the trash"))?; Ok((d, m)) }
pub fn restore(id: &str) -> Res<String> {
    let (d, m) = slot(id)?;
    let to = PathBuf::from(m.s("from"));
    if there(&to) { return conflict(format!("{} exists already", show(&to))); }
    fs::create_dir_all(to.parent().unwrap_or(Path::new("/"))).and_then(|_| fs::rename(d.join("item"), &to)).map_err(plain)?;
    remove_tree(&d);
    Ok(show(to))
}
pub fn erase(id: &str) -> Res<()> { let d = slot(id)?.0; fs::remove_dir_all(d).map_err(plain) }

// ---------- up and down ----------

pub fn take_upload(folder: &str, name: &str, replace: bool, from: &Path) -> Res<String> {
    let p = real(resolve(folder)?).join(name_ok(name.rsplit(['/', '\\']).next().unwrap_or(""))?);
    if there(&p) && !(replace && p.is_file()) { return conflict(format!("{} exists already", p.file_name().unwrap().to_string_lossy())); }
    let tmp = p.with_file_name(format!(".dl-{}", random_hex(6)));
    let r = (|| {
        fs::copy(from, &tmp)?;
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(&tmp, fs::metadata(&p).map(|m| m.permissions()).unwrap_or(fs::Permissions::from_mode(0o644)))?; }
        fs::rename(&tmp, &p)
    })();
    let _ = fs::remove_file(&tmp);
    r.map_err(plain)?;
    Ok(show(p))
}
/// A folder as a temporary zip file; the caller deletes it.
pub fn zipped(p: &Path) -> Res<PathBuf> {
    let s = size_of(&show(p))?;
    let size = s.i("size") as u64;
    if !s.b("complete") || size > MAX_ZIP { return bad("This folder is too big to download in one piece"); }
    if size as f64 * 1.1 > disk_space(&std::env::temp_dir()).1 as f64 { return bad("There is not enough free space to pack this folder"); }
    let out = std::env::temp_dir().join(format!("dockliner-{}.zip", random_hex(8)));
    let r = (|| -> Res<()> {
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
        let mut z = zip::ZipWriter::new(io::BufWriter::new(o.open(&out)?));
        let how = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).compression_level(Some(1)).large_file(true);
        for e in walkdir::WalkDir::new(p).into_iter().flatten().filter(|e| e.file_type().is_file()) {
            let mut f = match fs::File::open(e.path()) { Err(e) if e.kind() == ErrorKind::PermissionDenied => continue, f => f? };
            z.start_file(posix(e.path().strip_prefix(p.parent().unwrap_or(p)).unwrap_or(e.path())), how).map_err(|e| Fail::new(500, e.to_string()))?;
            io::copy(&mut f, &mut z)?;
        }
        z.finish().map_err(|e| Fail::new(500, e.to_string()))?.flush().map_err(Fail::from)
    })();
    if r.is_err() { let _ = fs::remove_file(&out); }
    r.map(|_| out)
}
