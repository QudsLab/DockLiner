//! Moves everything from the local file to a MySQL or MariaDB server, and makes copies of the database.
//!
//! The local file is only read, so it stays as it was. .env is changed after every row has arrived.
use crate::{config, db::{self, schema, Db, Server}, jobs, store, util::*};
use serde_json::{json, Value as J};
use std::{fs, path::{Path, PathBuf}, sync::Mutex};

const KEY: &str = "db-move";
const LOGS: [&str; 6] = ["operation_logs", "operation_texts", "system_logs", "audit_logs", "error_logs", "metrics"];  // rows are only added
static STATE: Mutex<Option<J>> = Mutex::new(None);
pub fn status() -> J { STATE.lock().unwrap().clone().unwrap_or(json!({"state": "idle", "step": "", "done": 0, "total": 0, "error": ""})) }
fn set(more: J) { let mut s = status(); for (k, v) in more.as_object().unwrap() { s[k] = v.clone(); } *STATE.lock().unwrap() = Some(s); }

/// What went wrong in plain words. Never holds the password.
pub fn explain(e: &Fail) -> String {
    let t = e.text();
    let code = regex::Regex::new(r"ERROR (\d{4})").unwrap().captures(&t).and_then(|c| c[1].parse::<u32>().ok()).unwrap_or(0);
    match code {
        1044 => "This user has no rights on that database.", 1045 => "The user name or password is wrong, or this user may not log in from this server.",
        1049 => "This database does not exist yet. Create it first, or let DockLiner create it below.", 1130 => "The database server does not accept logins from this server.",
        1142 => "This user may not create tables in that database.", 1227 => "This login may not create databases or users.",
        1698 => "This login works only on the server itself, without a password. Use another administrator.",
        0 if e.code != 400 && ["IoError", "timed out", "refused", "connect", "resolve"].iter().any(|w| t.contains(w)) => "Nothing answers at this address and port. Is the database server running there?",
        _ => return cut(&t, 400),
    }.into()
}
fn names(kind: &str, part: &str) -> Vec<String> { schema(kind, part).iter().map(|t| t.s("name")).collect() }
fn count(d: &Db, t: &str) -> Res<i64> { Ok(d.val(&format!("SELECT COUNT(*) FROM {t}"), &[])?.as_i64().unwrap_or(0)) }

/// Log in and try what DockLiner needs. Gives {version, rows, tables}: `rows` of DockLiner already there.
pub fn check(s: &Server) -> Res<J> {
    let d = Db::server(s)?;
    let version = d.val("SELECT VERSION()", &[])?;
    d.with(|c| {
        c.ddl("CREATE TABLE dockliner_try (id INT PRIMARY KEY, t VARCHAR(20)) CHARACTER SET utf8mb4")?;
        let r = (|| { c.ddl("ALTER TABLE dockliner_try ADD COLUMN n BIGINT")?; c.x("INSERT INTO dockliner_try (id, t) VALUES (1, ?)", &[json!("বাংলা")])?; c.x("DELETE FROM dockliner_try", &[]) })();
        c.ddl("DROP TABLE dockliner_try")?;
        r
    })?;
    let there = d.tables()?;
    let mut rows = 0;
    for t in names("mysql", "app") { if there.contains(&t) { rows += count(&d, &t)?; } }
    Ok(json!({"version": version, "rows": rows, "tables": there.len()}))
}
/// Create the database and its user with an administrator login that is used once and kept nowhere.
pub fn create(s: &Server, admin: &str, admin_password: &str) -> Res<()> {
    let fits = |t: &str, more: &str, n: usize| !t.is_empty() && t.len() <= n && t.chars().all(|c| c.is_ascii_alphanumeric() || more.contains(c));
    if !fits(&s.name, "_-", 64) || !fits(&s.user, "_-.", 32) { return bad("Use only letters, numbers, - and _ in the database and user name"); }
    let boss = Server { host: s.host.clone(), port: s.port, name: "mysql".into(), user: admin.into(), password: admin_password.into() };
    let mut d = Db::server(&boss).and_then(|d| { d.q("SELECT 1", &[])?; Ok(d) });
    if let Err(e) = &d {
        // root often has no password and only works on the server itself, through a socket.
        let here = ["localhost", "127.0.0.1", "::1"].contains(&s.host.as_str()) && ["1045", "1698"].iter().any(|c| e.text().contains(c));
        let sock = ["/run/mysqld/mysqld.sock", "/var/lib/mysql/mysql.sock", "/tmp/mysql.sock"].into_iter().find(|p| Path::new(p).exists());
        if let (true, Some(p)) = (here, sock) { if let Ok(x) = Db::login(&boss, Some(p)).and_then(|d| { d.q("SELECT 1", &[])?; Ok(d) }) { d = Ok(x); } }
    }
    let plain = s.password.replace('\\', "\\\\").replace('\'', "''");
    let help = format!("\n\nOr make them by hand on the server: run  sudo mysql  and paste this:\nCREATE DATABASE IF NOT EXISTS `{0}` CHARACTER SET utf8mb4;\nCREATE USER '{1}'@'localhost' IDENTIFIED BY '{2}';\nCREATE USER '{1}'@'127.0.0.1' IDENTIFIED BY '{2}';\nGRANT ALL PRIVILEGES ON `{0}`.* TO '{1}'@'localhost';\nGRANT ALL PRIVILEGES ON `{0}`.* TO '{1}'@'127.0.0.1';\nThen leave the administrator empty here and press Test again.", s.name, s.user, plain);
    let d = d.map_err(|e| Fail::new(400, format!("The administrator {admin} can't log in. {}{}", explain(&e), if ["1045", "1698"].iter().any(|c| e.text().contains(c)) { &help } else { "" })))?;
    d.with(|c| {
        if c.q("SELECT COUNT(*) AS n FROM mysql.user WHERE user = ?", &[json!(s.user)])?[0].i("n") > 0 { return bad(format!("The user {} exists already, so its password is not changed. Fill in that password, or choose another user name.", s.user)); }
        let plain = c.q("SELECT @@SESSION.sql_mode AS m", &[])?[0].s("m").contains("NO_BACKSLASH_ESCAPES");
        let quote = |t: &str| format!("'{}'", if plain { t.to_string() } else { t.replace('\\', "\\\\") }.replace('\'', "''"));
        c.ddl(&format!("CREATE DATABASE IF NOT EXISTS `{}` CHARACTER SET utf8mb4", s.name))?;
        // user@the address the database sees this server at
        let me = c.q("SELECT USER() AS u", &[])?[0].s("u");
        let mut hosts = vec![me.rsplit('@').next().unwrap_or("localhost").to_string()];
        if ["localhost", "127.0.0.1", "::1"].contains(&s.host.as_str()) { hosts.extend(["localhost".into(), "127.0.0.1".into()]); }
        hosts.sort();
        hosts.dedup();
        for h in hosts {
            let who = format!("{}@{}", quote(&s.user), quote(&h));
            c.ddl(&format!("CREATE USER {who} IDENTIFIED BY {}", quote(&s.password)))?;
            c.ddl(&format!("GRANT ALL PRIVILEGES ON `{}`.* TO {who}", s.name))?;
        }
        Ok(())
    }).map_err(|e| Fail::new(400, explain(&e)))
}
/// Put the login into .env. What DockLiner uses now does not change by that.
pub fn save_login(s: &Server) -> Res<()> {
    let mut v = vec![];
    // With "auto" a login in .env would already mean the live database.
    if !db::main().is_mysql() && config::or("DB_MODE", "auto").trim().eq_ignore_ascii_case("auto") { v.push(("DB_MODE", if ["HOST", "USER", "PASSWORD", "NAME"].iter().any(|k| !config::get(&format!("DB_LIVE_{k}")).is_empty()) { "live" } else { "test" }.to_string())); }
    let live = !(db::main().is_mysql() && config::or("DB_MODE", "auto").trim().eq_ignore_ascii_case("test"));
    let names = if live { ["DB_LIVE_HOST", "DB_LIVE_PORT", "DB_LIVE_USER", "DB_LIVE_PASSWORD", "DB_LIVE_NAME"] } else { ["DB_TEST_HOST", "DB_TEST_PORT", "DB_TEST_USER", "DB_TEST_PASSWORD", "DB_TEST_NAME"] };
    v.extend(names.into_iter().zip([s.host.clone(), s.port.to_string(), s.user.clone(), s.password.clone(), s.name.clone()]));
    config::write(&v)
}

// ---------- copying ----------

fn keys(t: &str) -> &'static [&'static str] { if t == "mon_setting" { &["k"] } else { store::part_of(t).map(|(k, w)| if w < 0 && k == "process" { &["name_id", "ts"] as &[&str] } else { store::keys(&k) }).unwrap_or(&["id"]) } }
/// Rows in parts, so a big table never has to fit into memory.
fn copy(from: &Db, to: &Db, t: &str, after: Option<i64>, on_rows: &dyn Fn(usize)) -> Res<()> {
    let key = keys(t);
    let list = key.join(", ");
    let mut last: Vec<J> = after.map(|a| vec![json!(a)]).unwrap_or_default();
    loop {
        jobs::check()?;
        let when = if last.is_empty() { String::new() } else { format!("WHERE ({list}) > ({})", vec!["?"; key.len()].join(", ")) };
        let part = from.q(&format!("SELECT * FROM {t} {when} ORDER BY {list} LIMIT 500"), &last)?;
        let Some(end) = part.last() else { return Ok(()) };
        last = key.iter().map(|k| end[*k].clone()).collect();
        let cols: Vec<&String> = part[0].as_object().unwrap().keys().collect();
        let head = format!("INSERT INTO {t} ({}) VALUES ", cols.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", "));
        let marks = format!("({})", vec!["?"; cols.len()].join(", "));
        to.tx(|c| {
            // Many rows in one command, but never one bigger than a server takes.
            let (mut p, mut n, mut size) = (vec![], 0, 0);
            for (i, r) in part.iter().enumerate() {
                for v in r.as_object().unwrap().values() { size += v.as_str().map(str::len).unwrap_or(8); p.push(v.clone()); }
                n += 1;
                if size > 512 << 10 || i + 1 == part.len() { c.x(&(head.clone() + &vec![marks.as_str(); n].join(", ")), &p)?; (n, size) = (0, 0); p.clear(); }
            }
            Ok(())
        })?;
        on_rows(part.len());
    }
}
/// A copy of the main database as an SQLite file, whatever it runs on.
pub fn to_file(path: &Path) -> Res<()> {
    let d = db::main();
    let _ = fs::remove_file(path);
    if !d.is_mysql() { d.x("VACUUM INTO ?", &[json!(show(path))])?; } else {
        let to = Db::file(path)?;
        to.create("app")?;
        let have = d.tables()?;
        for t in names("sqlite", "app") { if have.contains(&t) { copy(&d, &to, &t, None, &|_| {})?; } }
    }
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600)); }
    Ok(())
}
fn local() -> PathBuf { real(config::or("SQLITE_DB_PATH", &config::or("DB_PATH", "./dockliner.db"))) }

pub fn move_to(s: &Server, replace: bool) -> Res<()> {
    let (from, to) = (db::main(), Db::server(s)?);
    let ours = names("mysql", "app");
    let weeks: Vec<String> = db::monitor().tables()?.into_iter().filter(|t| store::part_of(t).is_some()).collect();
    let numbers: Vec<String> = names("mysql", "monitor").into_iter().chain(weeks.iter().cloned()).collect();
    let step = |t: String| -> Res<()> { jobs::check()?; set(json!({"step": t})); Ok(()) };
    let arrived = |n: usize| { let d = status().i("done"); set(json!({"done": d + n as i64})); };
    step("Preparing the tables".into())?;
    let there = to.tables()?;
    if !replace { for t in &ours { if there.contains(t) && count(&to, t)? > 0 { return bad("That database already holds DockLiner data"); } } }
    to.with(|c| { c.ddl("SET FOREIGN_KEY_CHECKS = 0")?; for t in there.iter().filter(|t| ours.contains(t) || numbers.contains(t) || store::part_of(t).is_some()) { { c.ddl(&format!("DROP TABLE {t}"))?; } } c.ddl("SET FOREIGN_KEY_CHECKS = 1") })?;
    to.create("app")?;
    to.create("monitor")?;
    to.with(|c| { for t in &weeks { for q in store::ddl("mysql", t).unwrap() { c.ddl(&q)?; } } Ok(()) })?;
    let snap = local().with_extension("moving");
    let r = (|| {
        to_file(&snap)?;
        let (still, mon) = (Db::file(&snap)?, db::monitor());
        let mut total = 0;
        for t in &ours { total += count(&still, t)?; }
        for t in &numbers { total += count(&mon, t)?; }
        set(json!({"total": total}));
        for t in &ours {
            step(format!("Copying {t}"))?;
            copy(&still, &to, t, None, &arrived)?;
            if count(&still, t)? != count(&to, t)? { return Err(Fail::new(400, format!("Not every row of {t} arrived"))); }
        }
        for t in &numbers { step(format!("Copying {t}"))?; copy(&mon, &to, t, None, &arrived)?; }
        jobs::shield("switching to the new database", || {
            step("Copying what changed meanwhile".into())?;
            let logs = |t: &String| LOGS.contains(&t.as_str());
            for t in ours.iter().rev().filter(|t| !logs(t)) { to.x(&format!("DELETE FROM {t}"), &[])?; }
            for t in &ours {
                let last = if logs(t) { Some(to.val(&format!("SELECT MAX(id) FROM {t}"), &[])?.as_i64().unwrap_or(0)) } else { None };
                copy(&from, &to, t, last, &|_| {})?;
            }
            config::write(&[("DB_MODE", "live".into()), ("DB_TYPE", "mysql".into()), ("DB_LIVE_HOST", s.host.clone()), ("DB_LIVE_PORT", s.port.to_string()), ("DB_LIVE_USER", s.user.clone()), ("DB_LIVE_PASSWORD", s.password.clone()), ("DB_LIVE_NAME", s.name.clone())])
        })
    })();
    for x in ["", "-wal", "-shm", "-journal"] { let _ = fs::remove_file(format!("{}{x}", show(&snap))); }
    r
}
pub fn start(s: Server, replace: bool, restart: impl FnOnce() + Send + 'static) -> Res<()> {
    if let Some(j) = jobs::active().iter().find(|j| j.key != KEY) { return bad(format!("{} is running. Wait until it ends, then try again.", j.what)); }
    if !config::get("DATABASE_URL").is_empty() { return bad("DOCKLINER_DATABASE_URL is set in .env and wins over this form. Remove it first."); }
    jobs::claim(KEY, "The database move", "move", "", None).map_err(|_| Fail::new(400, "The database is being moved already"))?;
    *STATE.lock().unwrap() = None;
    set(json!({"state": "running", "step": "Starting"}));
    jobs::start(KEY.into(), move || {
        match move_to(&s, replace) {
            Ok(()) => { set(json!({"state": "done", "step": "Everything is copied. DockLiner restarts now."})); restart(); }
            Err(e) if e.is_stop() => set(json!({"state": "stopped", "step": "Stopped. DockLiner still uses the local file."})),
            Err(e) => set(json!({"state": "error", "error": explain(&e)})),
        }
        Ok(())
    });
    Ok(())
}
/// Use the local SQLite file again; with `copy` it first gets the server's data. Gives its path.
pub fn back_to_local(copy: bool) -> Res<PathBuf> {
    let p = local();
    if copy {
        let fresh = p.with_extension("fresh");
        to_file(&fresh)?;
        if p.exists() { fs::rename(&p, format!("{}.{}", show(&p), chrono::Local::now().format("%Y%m%d-%H%M%S")))?; }
        for x in ["-wal", "-shm", "-journal"] { let _ = fs::remove_file(format!("{}{x}", show(&p))); }
        fs::rename(fresh, &p)?;
    }
    config::write(&[("DB_MODE", "live".into()), ("DB_TYPE", "sqlite".into())])?;
    Ok(p)
}
