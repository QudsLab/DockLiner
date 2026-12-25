//! Work that runs in the background (builds, deploys, backups, downloads, upgrades) and how to stop it.
//!
//! A job belongs to the thread that does the work. Stopping it sets a flag and ends the command it is
//! running; the work then gets a `stopped` error at its next step and tidies up. Steps that would do
//! damage when cut short run inside `shield()`: the stop waits until they are over.
use crate::util::*;
use serde_json::{json, Value as J};
use std::{cell::RefCell, collections::HashMap, io::{BufRead, BufReader, Read}, path::Path, process::{Command, Stdio}, sync::{atomic::{AtomicBool, Ordering::SeqCst}, Arc, Condvar, Mutex}, time::{Duration, Instant}};

/// An operation with one of these has ended.
pub const FINAL: &str = "('success','error','stopped')";
const STOPPED: u16 = 499;
const TIDY: u16 = 498;

/// The user stopped this job. A step that handles its own errors has to pass this one on: see `is_stop`.
pub fn stopped(note: &str) -> Fail { Fail::new(STOPPED, note) }
/// The same, when what was changed has been dealt with already.
pub fn stopped_tidy(note: &str) -> Fail { Fail::new(TIDY, note) }
impl Fail {
    pub fn is_stop(&self) -> bool { self.code == STOPPED || self.code == TIDY }
    pub fn is_tidy(&self) -> bool { self.code == TIDY }
}

fn effect(op: &str) -> &'static str {
    match op {
        "build" | "pull" => "The app keeps running the version it has now.",
        "deploy" | "update" => "The version that ran before stays, or is put back if it was already being replaced.",
        "create" => "The project stays in the list, but its app is not started.",
        "backup" => "The unfinished backup is removed and the app goes on.",
        "restore" => "Nothing changes if the app is not being replaced yet. Once it is, the restore first finishes, because half a restore would damage the data.",
        "start" => "Containers that already started keep running.",
        "restart" => "The app may stay down until you start it again.",
        "stop" => "Some containers may still be running.",
        "delete" => "The project is not deleted.",
        "command" => "What the command already did stays, and it may go on inside the container.",
        "image" => "The part that is already downloaded is not used.",
        "move" => "DockLiner goes on with the local file. Nothing in it was changed.",
        "download" => "The unfinished download is removed.",
        "upgrade" => "DockLiner stays on the version it has now. Once the new version is being put in place, the upgrade first finishes.",
        _ => "",
    }
}

pub struct Job {
    pub id: String, pub key: String, pub what: String, pub op_type: String, pub op_key: String, pub project: Option<i64>, pub started: String,
    pub stoppable: AtomicBool, stop: Mutex<Option<String>>, wake: Condvar, shields: Mutex<Vec<String>>, procs: Mutex<Vec<u32>>,
    /// Writes the line that says how it ended, when it was stopped.
    pub log: Mutex<Option<Log>>,
}
static JOBS: Mutex<Option<HashMap<String, Arc<Job>>>> = Mutex::new(None);
thread_local! { static HERE: RefCell<Option<Arc<Job>>> = const { RefCell::new(None) }; }

impl Job {
    pub fn stopping(&self) -> bool { self.stop.lock().unwrap().is_some() }
    pub fn by(&self) -> String { self.stop.lock().unwrap().clone().unwrap_or("the user".into()) }
    fn shielded(&self) -> bool { !self.shields.lock().unwrap().is_empty() }
    pub fn stop(&self, by: &str) {
        self.stop.lock().unwrap().get_or_insert(by.into());
        self.wake.notify_all();
        for p in self.procs.lock().unwrap().clone() { thread("stop", move || end_tree(p, 8.0)); }
    }
    pub fn public(&self) -> J {
        let (stopping, shields) = (self.stopping(), self.shields.lock().unwrap());
        json!({"id": self.id, "what": self.what, "op_type": self.op_type, "op_key": self.op_key, "project_id": self.project, "started_at": self.started, "stopping": stopping,
               "stoppable": self.stoppable.load(SeqCst), "effect": effect(&self.op_type), "waiting_for": if stopping { shields.last().cloned().unwrap_or_default() } else { String::new() }})
    }
}

/// Register a job. When something runs under this key already, that is the error.
pub fn claim(key: &str, what: &str, op_type: &str, op_key: &str, project: Option<i64>) -> Result<(), String> {
    let mut g = JOBS.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(j) = m.get(key) { return Err(j.what.clone()); }
    let op = if op_type.is_empty() { what.split(' ').last().unwrap_or("").to_lowercase() } else { op_type.into() };
    m.insert(key.into(), Arc::new(Job { id: random_hex(6), key: key.into(), what: what.into(), op_type: op, op_key: op_key.into(), project, started: iso(&json!(stamp())).as_str().unwrap().to_string() + "Z",
        stoppable: AtomicBool::new(false), stop: Mutex::new(None), wake: Condvar::new(), shields: Mutex::new(vec![]), procs: Mutex::new(vec![]), log: Mutex::new(None) }));
    Ok(())
}
pub fn release(key: &str) { if let Some(m) = JOBS.lock().unwrap().as_mut() { m.remove(key); } }
pub fn get(key: &str) -> Option<Arc<Job>> { JOBS.lock().unwrap().as_ref()?.get(key).cloned() }
pub fn active() -> Vec<Arc<Job>> { JOBS.lock().unwrap().as_ref().map(|m| m.values().cloned().collect()).unwrap_or_default() }
pub fn find(id: &str) -> Option<Arc<Job>> { active().into_iter().find(|j| j.id == id || (!j.op_key.is_empty() && j.op_key == id)) }

// ---------- inside the working thread ----------

pub fn current() -> Option<Arc<Job>> { HERE.with(|h| h.borrow().clone()) }
/// This thread does the work of `job` while `f` runs.
pub fn running<T>(job: Option<Arc<Job>>, f: impl FnOnce() -> T) -> T {
    struct Back(Option<Arc<Job>>);
    impl Drop for Back { fn drop(&mut self) { HERE.with(|h| *h.borrow_mut() = self.0.take()); } }
    if let Some(j) = &job { j.stoppable.store(true, SeqCst); }
    let _back = Back(HERE.with(|h| h.replace(job)));
    f()
}
/// An error when the user stopped the job of this thread.
pub fn check() -> Res<()> { match current() { Some(j) if j.stopping() && !j.shielded() => Err(stopped("")), _ => Ok(()) } }
/// This step must not be cut short.
pub fn shield<T>(step: &str, f: impl FnOnce() -> T) -> T {
    struct Off(Option<Arc<Job>>);
    impl Drop for Off { fn drop(&mut self) { if let Some(j) = &self.0 { j.shields.lock().unwrap().pop(); } } }
    let j = current();
    if let Some(j) = &j { j.shields.lock().unwrap().push(step.into()); }
    let _off = Off(j);
    f()
}
pub fn pause(seconds: f64) -> Res<()> {
    match current() {
        Some(j) if !j.shielded() => {
            let end = Instant::now() + Duration::from_secs_f64(seconds);
            let mut g = j.stop.lock().unwrap();
            while g.is_none() { let left = end.saturating_duration_since(Instant::now()); if left.is_zero() { break; } g = j.wake.wait_timeout(g, left).unwrap().0; }
            drop(g);
            check()
        }
        _ => { sleep(seconds); Ok(()) }
    }
}

/// End a command and everything it started: `docker compose build` runs plugins of its own.
pub fn end_tree(pid: u32, patience: f64) {
    if cfg!(windows) { let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status(); return; }
    #[cfg(unix)] {
        let mut all = vec![pid as i32];
        let table: Vec<(i32, i32)> = std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| {
            let p: i32 = e.file_name().to_str()?.parse().ok()?;
            Some((p, state(p)?.1))
        }).collect();
        let mut i = 0;
        while i < all.len() { let up = all[i]; all.extend(table.iter().filter(|x| x.1 == up).map(|x| x.0)); i += 1; }
        for p in all.iter().rev() { unsafe { libc::kill(*p, libc::SIGTERM); } }
        let alive = |p: &i32| state(*p).is_some_and(|s| s.0 != 'Z');
        let end = Instant::now() + Duration::from_secs_f64(patience);
        while all.iter().any(alive) && Instant::now() < end { sleep(0.1); }
        for p in all.iter().filter(|p| alive(p)) { unsafe { libc::kill(*p, libc::SIGKILL); } }
    }
    let _ = patience;
}
/// State letter and parent of a process.
#[cfg(unix)]
fn state(pid: i32) -> Option<(char, i32)> {
    let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut p = t[t.rfind(')')? + 1..].split_whitespace();
    Some((p.next()?.chars().next()?, p.next()?.parse().ok()?))
}

/// How a command ended.
#[derive(Debug, Clone, Default)]
pub struct Done { pub rc: i32, pub out: String, pub err: String }
impl Done {
    pub fn ok(&self) -> bool { self.rc == 0 }
    pub fn failed(text: impl Into<String>) -> Done { Done { rc: 1, out: String::new(), err: text.into() } }
    pub fn all(&self) -> String { format!("{}{}", self.out, self.err) }
}

struct Tracked(Option<Arc<Job>>, u32);
impl Drop for Tracked { fn drop(&mut self) { if let Some(j) = &self.0 { j.procs.lock().unwrap().retain(|p| *p != self.1); } } }
/// A stop of this thread's job also ends the process, until the result is dropped.
pub fn track(pid: u32) -> impl Drop {
    let j = current().filter(|j| !j.shielded());
    if let Some(j) = &j { j.procs.lock().unwrap().push(pid); if j.stopping() { thread("stop", move || end_tree(pid, 8.0)); } }
    Tracked(j, pid)
}

pub fn command(cmd: &[String], cwd: Option<&Path>) -> Command {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).stdin(Stdio::null());
    if let Some(d) = cwd { c.current_dir(d); }
    #[cfg(windows)] { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
    c
}
/// Run a command to its end, at most `timeout` seconds. Ends early when the job of this thread is stopped.
pub fn run(cmd: &[String], cwd: Option<&Path>, timeout: f64) -> Res<Done> { run_in(cmd, cwd, timeout, None, &[]) }
/// The same with something to read for it, and more environment variables.
pub fn run_in(cmd: &[String], cwd: Option<&Path>, timeout: f64, input: Option<&[u8]>, env: &[(String, String)]) -> Res<Done> {
    check()?;
    let mut c = command(cmd, cwd);
    c.envs(env.iter().map(|(k, v)| (k, v)));
    if input.is_some() { c.stdin(Stdio::piped()); }
    let mut p = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| Fail::new(500, format!("{}: {e}", cmd[0])))?;
    let t = track(p.id());
    let feed = input.map(|i| { let (mut w, i) = (p.stdin.take().unwrap(), i.to_vec()); std::thread::spawn(move || { let _ = std::io::Write::write_all(&mut w, &i); }) });
    let read = |r: Option<Box<dyn Read + Send>>| std::thread::spawn(move || { let mut b = vec![]; if let Some(mut r) = r { let _ = r.read_to_end(&mut b); } String::from_utf8_lossy(&b).into_owned() });
    let (o, e) = (read(p.stdout.take().map(|x| Box::new(x) as _)), read(p.stderr.take().map(|x| Box::new(x) as _)));
    let end = Instant::now() + Duration::from_secs_f64(timeout);
    let mut nap = 2;
    let rc = loop {
        if let Some(s) = p.try_wait()? { break s.code().unwrap_or(-1); }
        if Instant::now() > end { end_tree(p.id(), 2.0); let _ = p.wait(); return Err(Fail::new(500, format!("Command '{}' timed out after {timeout} seconds", cmd.join(" ")))); }
        std::thread::sleep(Duration::from_millis(nap));
        nap = (nap * 2).min(40);
    };
    drop(t);
    if let Some(f) = feed { let _ = f.join(); }
    let d = Done { rc, out: o.join().unwrap_or_default(), err: e.join().unwrap_or_default() };
    check()?;
    Ok(d)
}

/// Run a command and pass on its output line by line; returns the exit code.
pub fn stream(cmd: &[String], cwd: &Path, on_line: &dyn Fn(&str)) -> Res<i32> {
    check()?;
    let (r, w) = pipe()?;
    let mut c = command(cmd, Some(cwd));
    c.stdout(w.try_clone()?).stderr(w);
    let mut p = c.spawn().map_err(|e| Fail::new(500, format!("{}: {e}", cmd[0])))?;
    drop(c);  // it holds the writing end
    let t = track(p.id());
    let mut r = BufReader::new(r);
    let mut b = vec![];
    while r.read_until(b'\n', &mut b)? > 0 {
        for l in String::from_utf8_lossy(&b).trim_end_matches('\n').split('\r').filter(|l| !l.is_empty()) { on_line(l); }
        b.clear();
    }
    let rc = p.wait()?.code().unwrap_or(-1);
    drop(t);
    check()?;
    Ok(rc)
}
fn pipe() -> std::io::Result<(std::io::PipeReader, std::io::PipeWriter)> { std::io::pipe() }

/// Do `f` as the claimed job in a thread of its own, note a stop, and free the key, whatever happens.
pub fn start(key: String, f: impl FnOnce() -> Res<()> + Send + 'static) {
    thread("job", move || {
        struct Free(String);
        impl Drop for Free { fn drop(&mut self) { release(&self.0); } }
        let _free = Free(key.clone());
        let job = get(&key);
        let r = running(job.clone(), || std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
        let log = job.as_ref().and_then(|j| j.log.lock().unwrap().clone());
        let e = match r { Ok(Ok(())) => return, Ok(Err(e)) => e, Err(_) => Fail::new(500, "this step crashed; see the server's output") };
        let Some(log) = log else { return eprintln!("[DockLiner] {key}: {e}") };
        if e.is_stop() { log.end("stopped", format!("[STOPPED] stopped by {}. {}", job.unwrap().by(), e.text()).trim()); } else { log.end("error", &e.text()); }
    });
}
/// The request itself does the work of the claimed job, so that Stop can end it.
pub fn as_job<T>(key: &str, f: impl FnOnce() -> Res<T>) -> Res<T> {
    struct Free<'a>(&'a str);
    impl Drop for Free<'_> { fn drop(&mut self) { release(self.0); } }
    let _free = Free(key);
    running(get(key), f).map_err(|e| if e.is_stop() { Fail::new(409, "Stopped") } else { e })
}

/// The lines of one operation, in the order they are written.
#[derive(Clone)]
pub struct Log { pub project: Option<i64>, pub op_type: String, pub op_key: String }
impl Log {
    pub fn new(project: Option<i64>, op_type: &str, op_key: &str) -> Log {
        let l = Log { project, op_type: op_type.into(), op_key: op_key.into() };
        if let Some(j) = current() { *j.log.lock().unwrap() = Some(l.clone()); }
        l
    }
    pub fn line(&self, text: &str) { self.end("running", text); }
    pub fn end(&self, status: &str, text: &str) {
        let r = crate::db::main().insert("operation_logs", json!({"project_id": self.project, "op_type": self.op_type, "op_key": self.op_key, "line": text, "status": status, "created_at": stamp()}));
        if let Err(e) = r { eprintln!("[DockLiner] {}: {text} ({e})", self.op_type); }
    }
}
