//! Small things every part uses: errors for the browser, times, sizes, paths and files.
use serde_json::{json, Value as J};
use std::{fmt, fs, io, path::{Component, Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};

/// An answer that is not 200. `detail` is what the pages show.
#[derive(Debug, Clone)]
pub struct Fail { pub code: u16, pub detail: J }
pub type Res<T> = Result<T, Fail>;

impl Fail {
    pub fn new(code: u16, text: impl Into<String>) -> Fail { Fail { code, detail: J::String(text.into()) } }
    pub fn text(&self) -> String { self.detail.as_str().map(str::to_string).unwrap_or_else(|| self.detail.to_string()) }
}
impl fmt::Display for Fail { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str(&self.text()) } }
impl From<io::Error> for Fail { fn from(e: io::Error) -> Fail { Fail::new(500, e.to_string()) } }
impl From<serde_json::Error> for Fail { fn from(e: serde_json::Error) -> Fail { Fail::new(500, e.to_string()) } }

pub fn bad<T>(text: impl Into<String>) -> Res<T> { Err(Fail::new(400, text)) }
pub fn missing<T>(text: impl Into<String>) -> Res<T> { Err(Fail::new(404, text)) }
pub fn conflict<T>(text: impl Into<String>) -> Res<T> { Err(Fail::new(409, text)) }

pub fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }
pub fn now_f() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) }

/// The time as the database keeps it (UTC).
pub fn stamp() -> String { chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string() }
pub fn stamp_ago(seconds: i64) -> String { (chrono::Utc::now() - chrono::Duration::seconds(seconds)).format("%Y-%m-%d %H:%M:%S%.6f").to_string() }
/// A time from the database as JSON: with a T, without empty fractions.
pub fn iso(v: &J) -> J {
    match v.as_str() {
        Some(s) => J::String(s.replacen(' ', "T", 1).trim_end_matches(".000000").to_string()),
        None => J::Null,
    }
}
pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b);
    hex(&b)
}
pub fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
pub fn same(a: &str, b: &str) -> bool { a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |x, (p, q)| x | (p ^ q)) == 0 }
/// The first `n` letters.
pub fn cut(s: &str, n: usize) -> String { s.chars().take(n).collect() }
/// The last `n` letters.
pub fn tail(s: &str, n: usize) -> String { let c = s.chars().count(); s.chars().skip(c.saturating_sub(n)).collect() }
pub fn round(v: f64, digits: i32) -> f64 { let p = 10f64.powi(digits); (v * p).round() / p }

/// The full path without links and `..`, also when the end of it does not exist yet.
pub fn real(p: impl AsRef<Path>) -> PathBuf {
    let p = p.as_ref();
    if let Ok(r) = fs::canonicalize(p) { return plain(r); }
    let full = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut flat = PathBuf::new();
    for c in full.components() {
        match c { Component::ParentDir => { flat.pop(); } Component::CurDir => {} c => flat.push(c) }
    }
    if let Ok(r) = fs::canonicalize(&flat) { return plain(r); }
    match (flat.parent(), flat.file_name()) { (Some(up), Some(name)) => real(up).join(name), _ => flat }
}
/// Windows gives \\?\C:\...; nobody wants to see that.
fn plain(p: PathBuf) -> PathBuf {
    if cfg!(windows) { if let Some(s) = p.to_str() { if let Some(r) = s.strip_prefix(r"\\?\") { if !r.starts_with("UNC") { return PathBuf::from(r); } } } }
    p
}
pub fn show(p: impl AsRef<Path>) -> String { p.as_ref().to_string_lossy().into_owned() }
/// Is `p` this folder or something in it? Both are resolved first.
pub fn inside(p: impl AsRef<Path>, folder: impl AsRef<Path>) -> bool { real(p).starts_with(real(folder)) }

/// Write a private file in one step: nobody ever sees half of it.
pub fn write_private(path: &Path, text: &[u8]) -> io::Result<()> {
    let tmp = path.with_file_name(format!("{}.new", path.file_name().unwrap_or_default().to_string_lossy()));
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
    let mut f = o.open(&tmp)?;
    io::Write::write_all(&mut f, text)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}
pub fn folder_size(p: &Path) -> u64 {
    walkdir::WalkDir::new(p).into_iter().flatten().filter(|e| e.file_type().is_file()).filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
}
pub fn human(mut v: f64) -> String {
    for u in ["B", "KB", "MB", "GB"] { if v < 1024.0 { return if u == "B" { format!("{v:.0} B") } else { format!("{v:.1} {u}") }; } v /= 1024.0; }
    format!("{v:.1} TB")
}

/// Reading a JSON object without a wall of matches.
pub trait Get {
    fn s(&self, k: &str) -> String;
    fn i(&self, k: &str) -> i64;
    fn f(&self, k: &str) -> f64;
    fn b(&self, k: &str) -> bool;
    fn opt(&self, k: &str) -> Option<String>;
    fn has(&self, k: &str) -> bool;
}
impl Get for J {
    fn s(&self, k: &str) -> String { match &self[k] { J::String(s) => s.clone(), J::Null => String::new(), v => v.to_string() } }
    fn i(&self, k: &str) -> i64 { let v = &self[k]; v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0) }
    fn f(&self, k: &str) -> f64 { let v = &self[k]; v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0.0) }
    fn b(&self, k: &str) -> bool { match &self[k] { J::Bool(b) => *b, J::Number(n) => n.as_f64() != Some(0.0), J::String(s) => matches!(s.as_str(), "1" | "true" | "True"), _ => false } }
    fn opt(&self, k: &str) -> Option<String> { let s = self.s(k); (!s.is_empty()).then_some(s) }
    fn has(&self, k: &str) -> bool { !self[k].is_null() }
}
/// A JSON text column, or what it holds when it is empty.
pub fn parsed(v: &J, empty: J) -> J {
    match v { J::String(s) => serde_json::from_str(s).ok().filter(|x: &J| !x.is_null()).unwrap_or(empty), J::Null => empty, v => v.clone() }
}
pub fn ok() -> J { json!({"ok": true}) }
/// Do something in a thread of its own; a panic there ends only that thread.
pub fn thread(name: &str, f: impl FnOnce() + Send + 'static) { let _ = std::thread::Builder::new().name(name.into()).spawn(f); }
pub fn sleep(seconds: f64) { std::thread::sleep(std::time::Duration::from_secs_f64(seconds)) }

/// Total and free bytes of the disk a path is on (or will be on).
pub fn disk_space(path: &Path) -> (u64, u64) {
    let mut p = real(path);
    while !p.exists() { if !p.pop() { return (0, 0); } }
    #[cfg(unix)] {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap_or_default();
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 { return (0, 0); }
        (s.f_blocks as u64 * s.f_frsize as u64, s.f_bavail as u64 * s.f_frsize as u64)
    }
    #[cfg(windows)] {
        use std::os::windows::ffi::OsStrExt;
        extern "system" { fn GetDiskFreeSpaceExW(dir: *const u16, free: *mut u64, total: *mut u64, all_free: *mut u64) -> i32; }
        let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
        let (mut free, mut total) = (0, 0);
        unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, std::ptr::null_mut()); }
        (total, free)
    }
}
pub fn remove_tree(p: &Path) {
    if fs::symlink_metadata(p).is_err() { return; }
    if p.is_symlink() || !p.is_dir() { let _ = fs::remove_file(p); return; }
    if fs::remove_dir_all(p).is_ok() { return; }
    for e in walkdir::WalkDir::new(p).into_iter().flatten().filter(|e| !e.path_is_symlink()) { if let Ok(m) = e.metadata() { open_up(e.path(), &m); } }
    if fs::remove_dir_all(p).is_err() && p.exists() {
        let stale = p.with_file_name(format!("{}.stale", p.file_name().unwrap_or_default().to_string_lossy()));
        if fs::rename(p, &stale).is_ok() { let _ = fs::remove_dir_all(stale); }
    }
}
/// Make a file writable for its owner.
#[allow(clippy::permissions_set_readonly_false)]
pub fn open_up(p: &Path, m: &fs::Metadata) {
    let mut a = m.permissions();
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; a.set_mode(a.mode() | if m.is_dir() { 0o700 } else { 0o200 }); }
    #[cfg(not(unix))] a.set_readonly(false);
    let _ = fs::set_permissions(p, a);
}
/// Copy a file with its permissions and time. Links are followed.
pub fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to)?;
    if let (Ok(t), Ok(f)) = (fs::metadata(from).and_then(|m| m.modified()), fs::File::options().write(true).open(to)) { let _ = f.set_modified(t); }
    Ok(())
}
pub fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for e in walkdir::WalkDir::new(from).follow_links(true).min_depth(1).into_iter().flatten() {  // a dangling link or a loop is left out
        let dst = to.join(e.path().strip_prefix(from).unwrap());
        if e.file_type().is_dir() { fs::create_dir_all(dst)?; } else if e.file_type().is_file() { copy_file(e.path(), &dst)?; }
    }
    Ok(())
}
/// A path with forward slashes.
pub fn posix(p: &Path) -> String { p.to_string_lossy().replace('\\', "/") }
/// JSON as Python writes it, for fingerprints that have to stay the same.
pub fn py_json(v: &J) -> String {
    match v {
        J::String(s) => {
            let mut o = String::from("\"");
            for c in s.chars() { match c {
                '"' => o += "\\\"", '\\' => o += "\\\\", '\n' => o += "\\n", '\r' => o += "\\r", '\t' => o += "\\t", '\u{8}' => o += "\\b", '\u{c}' => o += "\\f",
                ' '..='~' => o.push(c),
                c => for u in c.encode_utf16(&mut [0; 2]) { o += &format!("\\u{u:04x}"); },
            } }
            o + "\""
        }
        J::Array(a) => format!("[{}]", a.iter().map(py_json).collect::<Vec<_>>().join(", ")),
        J::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", py_json(&json!(k)), py_json(v))).collect::<Vec<_>>().join(", ")),
        v => v.to_string(),
    }
}
#[test]
fn json_like_python() { assert_eq!(py_json(&json!(["a\"\n", {"k": [null, true, "ক😀"]}])), r#"["a\"\n", {"k": [null, true, "\u0995\ud83d\ude00"]}]"#); }
