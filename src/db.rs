//! The database: a local SQLite file or a MySQL server, with the same tables and the same SQL for both.
//! Rows come as JSON objects. Names stand in backticks, which both understand.
use crate::{config, util::*};
use mysql::prelude::Queryable;
use rusqlite::types::ValueRef;
use serde_json::{json, Map, Value as J};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{Arc, Mutex, OnceLock, RwLock}, time::Duration};

pub enum Kind { File(PathBuf, Mutex<Vec<rusqlite::Connection>>), Mysql(mysql::Pool) }
#[derive(Clone)]
pub struct Db(pub Arc<Kind>);

static MAIN: RwLock<Option<Db>> = RwLock::new(None);
static MONITOR: RwLock<Option<Db>> = RwLock::new(None);
/// What the tables still need before this version can work with them.
pub static PENDING: RwLock<Vec<J>> = RwLock::new(Vec::new());

pub fn main() -> Db { MAIN.read().unwrap().clone().expect("the database is open") }
/// The monitoring numbers: in a file of their own with SQLite, in the main database with MySQL.
pub fn monitor() -> Db { MONITOR.read().unwrap().clone().expect("the database is open") }

#[derive(Clone, Debug)]
pub struct Server { pub host: String, pub port: u16, pub name: String, pub user: String, pub password: String }

impl From<rusqlite::Error> for Fail { fn from(e: rusqlite::Error) -> Fail { Fail::new(500, format!("Database: {e}")) } }
impl From<mysql::Error> for Fail { fn from(e: mysql::Error) -> Fail { Fail::new(500, format!("Database: {e}")) } }

fn to_sqlite(v: &J) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match v {
        J::Null => V::Null, J::Bool(b) => V::Integer(*b as i64),
        J::Number(n) => n.as_i64().map(V::Integer).unwrap_or_else(|| V::Real(n.as_f64().unwrap_or(0.0))),
        J::String(s) => V::Text(s.clone()), v => V::Text(v.to_string()),
    }
}
fn to_mysql(v: &J) -> mysql::Value {
    use mysql::Value as V;
    match v {
        J::Null => V::NULL, J::Bool(b) => V::Int(*b as i64),
        J::Number(n) => n.as_i64().map(V::Int).unwrap_or_else(|| V::Double(n.as_f64().unwrap_or(0.0))),
        J::String(s) => V::Bytes(s.clone().into_bytes()), v => V::Bytes(v.to_string().into_bytes()),
    }
}
fn from_mysql(v: mysql::Value, decimal: bool) -> J {
    use mysql::Value as V;
    match v {
        V::NULL => J::Null, V::Int(i) => json!(i), V::UInt(u) => json!(u), V::Float(f) => json!(f), V::Double(f) => json!(f),
        V::Date(y, m, d, h, i, s, u) => json!(format!("{y:04}-{m:02}-{d:02} {h:02}:{i:02}:{s:02}.{u:06}")),
        V::Time(..) => J::Null,
        V::Bytes(b) => { let s = String::from_utf8_lossy(&b).into_owned(); if decimal { s.parse::<f64>().map(|f| json!(f)).unwrap_or(J::Null) } else { J::String(s) } }
    }
}

/// One connection, inside or outside of a transaction.
pub enum Con<'a> { File(&'a rusqlite::Connection), Mysql(&'a mut mysql::PooledConn) }
impl Con<'_> {
    pub fn q(&mut self, sql: &str, p: &[J]) -> Res<Vec<J>> {
        let mut out = vec![];
        match self {
            Con::File(c) => {
                let mut st = c.prepare_cached(sql)?;
                let names: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
                let mut rows = st.query(rusqlite::params_from_iter(p.iter().map(to_sqlite)))?;
                while let Some(r) = rows.next()? {
                    let mut m = Map::new();
                    for (i, n) in names.iter().enumerate() {
                        m.insert(n.clone(), match r.get_ref(i)? {
                            ValueRef::Null => J::Null, ValueRef::Integer(i) => json!(i), ValueRef::Real(f) => json!(f),
                            ValueRef::Text(t) => J::String(String::from_utf8_lossy(t).into_owned()), ValueRef::Blob(b) => J::String(String::from_utf8_lossy(b).into_owned()),
                        });
                    }
                    out.push(J::Object(m));
                }
            }
            Con::Mysql(c) => {
                let params = if p.is_empty() { mysql::Params::Empty } else { mysql::Params::Positional(p.iter().map(to_mysql).collect()) };
                for r in c.exec_iter(sql, params)? {
                    let r = r?;
                    let cols: Vec<(String, bool)> = r.columns_ref().iter().map(|c| (c.name_str().into_owned(), matches!(c.column_type(), mysql::consts::ColumnType::MYSQL_TYPE_NEWDECIMAL | mysql::consts::ColumnType::MYSQL_TYPE_DECIMAL))).collect();
                    out.push(J::Object(cols.into_iter().zip(r.unwrap()).map(|((n, d), v)| (n, from_mysql(v, d))).collect()));
                }
            }
        }
        Ok(out)
    }
    pub fn x(&mut self, sql: &str, p: &[J]) -> Res<u64> {
        Ok(match self {
            Con::File(c) => c.prepare_cached(sql)?.execute(rusqlite::params_from_iter(p.iter().map(to_sqlite)))? as u64,
            Con::Mysql(c) => { c.exec_drop(sql, if p.is_empty() { mysql::Params::Empty } else { mysql::Params::Positional(p.iter().map(to_mysql).collect()) })?; c.affected_rows() }
        })
    }
    /// Statements without values, such as CREATE TABLE.
    pub fn ddl(&mut self, sql: &str) -> Res<()> {
        match self { Con::File(c) => c.execute_batch(sql)?, Con::Mysql(c) => c.query_drop(sql.trim().trim_end_matches(';'))? }
        Ok(())
    }
    pub fn insert(&mut self, table: &str, row: &J) -> Res<i64> {
        let row = row.as_object().unwrap();
        let mysql = matches!(self, Con::Mysql(_));
        let names: Vec<String> = row.keys().map(|k| format!("`{k}`")).collect();
        let sql = format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), vec!["?"; names.len()].join(", "));
        let vals: Vec<J> = row.iter().map(|(k, v)| if mysql { fit(table, k, v) } else { v.clone() }).collect();
        self.x(&sql, &vals)?;
        Ok(match self { Con::File(c) => c.last_insert_rowid(), Con::Mysql(c) => c.last_insert_id() as i64 })
    }
    pub fn update(&mut self, table: &str, id: i64, row: &J) -> Res<u64> {
        let row = row.as_object().unwrap();
        if row.is_empty() { return Ok(0); }
        let mysql = matches!(self, Con::Mysql(_));
        let set: Vec<String> = row.keys().map(|k| format!("`{k}` = ?")).collect();
        let mut vals: Vec<J> = row.iter().map(|(k, v)| if mysql { fit(table, k, v) } else { v.clone() }).collect();
        vals.push(json!(id));
        self.x(&format!("UPDATE {table} SET {} WHERE id = ?", set.join(", ")), &vals)
    }
}

/// SQLite takes any length; a MySQL server refuses a text that is too long, so it is cut.
fn fit(table: &str, column: &str, v: &J) -> J {
    static WIDTH: OnceLock<HashMap<(String, String), usize>> = OnceLock::new();
    let w = WIDTH.get_or_init(|| {
        let mut m = HashMap::new();
        for part in ["app", "monitor", "weekly"] { for t in schema("mysql", part) { for c in t["columns"].as_array().unwrap() {
            let ddl = c[1].as_str().unwrap();
            if let Some(n) = ddl.split("VARCHAR(").nth(1).and_then(|x| x.split(')').next()).and_then(|x| x.parse().ok()) { m.insert((t.s("name"), c[0].as_str().unwrap().to_string()), n); }
        } } }
        m
    });
    match (v, w.get(&(table.to_string(), column.to_string()))) { (J::String(s), Some(n)) if s.len() > *n => J::String(cut(s, *n)), _ => v.clone() }
}

impl Db {
    pub fn file(path: &Path) -> Res<Db> {
        let d = Db(Arc::new(Kind::File(path.to_path_buf(), Mutex::new(vec![]))));
        d.q("SELECT 1", &[])?;
        Ok(d)
    }
    pub fn server(s: &Server) -> Res<Db> { Db::login(s, None) }
    /// `socket`: the way in for an administrator the database only knows on the server itself.
    pub fn login(s: &Server, socket: Option<&str>) -> Res<Db> {
        let o = mysql::OptsBuilder::new().ip_or_hostname(Some(&s.host)).tcp_port(s.port).socket(socket).user(Some(&s.user)).pass(Some(&s.password))
            .db_name((!s.name.is_empty()).then_some(&s.name)).tcp_connect_timeout(Some(Duration::from_secs(8))).prefer_socket(false)
            .init(vec!["SET NAMES utf8mb4"]).stmt_cache_size(200)
            .pool_opts(mysql::PoolOpts::new().with_constraints(mysql::PoolConstraints::new(0, 30).unwrap()));
        Ok(Db(Arc::new(Kind::Mysql(mysql::Pool::new(o)?))))
    }
    pub fn is_mysql(&self) -> bool { matches!(*self.0, Kind::Mysql(_)) }
    pub fn kind(&self) -> &'static str { if self.is_mysql() { "mysql" } else { "sqlite" } }

    pub fn with<T>(&self, f: impl FnOnce(&mut Con) -> Res<T>) -> Res<T> {
        match &*self.0 {
            Kind::File(path, idle) => {
                let free = idle.lock().unwrap().pop();
                let c = match free { Some(c) => c, None => {
                    let c = rusqlite::Connection::open(path)?;
                    c.busy_timeout(Duration::from_secs(15))?;
                    c.set_prepared_statement_cache_capacity(100);
                    c
                } };
                let r = f(&mut Con::File(&c));
                if !c.is_autocommit() { let _ = c.execute_batch("ROLLBACK"); }
                let mut idle = idle.lock().unwrap();
                if idle.len() < 4 { idle.push(c); }
                r
            }
            Kind::Mysql(pool) => f(&mut Con::Mysql(&mut pool.get_conn()?)),
        }
    }
    /// All or nothing.
    pub fn tx<T>(&self, f: impl FnOnce(&mut Con) -> Res<T>) -> Res<T> {
        self.with(|c| {
            c.ddl(if matches!(c, Con::File(_)) { "BEGIN IMMEDIATE" } else { "START TRANSACTION" })?;
            match f(c) { Ok(v) => { c.ddl("COMMIT")?; Ok(v) } Err(e) => { let _ = c.ddl("ROLLBACK"); Err(e) } }
        })
    }
    pub fn q(&self, sql: &str, p: &[J]) -> Res<Vec<J>> { self.with(|c| c.q(sql, p)) }
    pub fn one(&self, sql: &str, p: &[J]) -> Res<Option<J>> { Ok(self.q(sql, p)?.into_iter().next()) }
    /// The first value of the first row, or null.
    pub fn val(&self, sql: &str, p: &[J]) -> Res<J> { Ok(self.one(sql, p)?.and_then(|r| r.as_object().and_then(|m| m.values().next().cloned())).unwrap_or(J::Null)) }
    pub fn x(&self, sql: &str, p: &[J]) -> Res<u64> { self.with(|c| c.x(sql, p)) }
    pub fn insert(&self, table: &str, row: J) -> Res<i64> { self.with(|c| c.insert(table, &row)) }
    pub fn update(&self, table: &str, id: i64, row: J) -> Res<u64> { self.with(|c| c.update(table, id, &row)) }
    pub fn get(&self, table: &str, id: i64) -> Res<Option<J>> { self.one(&format!("SELECT * FROM {table} WHERE id = ?"), &[json!(id)]) }
    pub fn rows(&self, table: &str, rest: &str, p: &[J]) -> Res<Vec<J>> { Ok(self.q(&format!("SELECT * FROM {table} {rest}"), p)?.into_iter().map(|r| shape(table, r, true)).collect()) }
    pub fn delete(&self, table: &str, id: i64) -> Res<u64> { self.x(&format!("DELETE FROM {table} WHERE id = ?"), &[json!(id)]) }

    pub fn tables(&self) -> Res<Vec<String>> {
        let sql = if self.is_mysql() { "SELECT table_name AS n FROM information_schema.tables WHERE table_schema = DATABASE()" } else { "SELECT name AS n FROM sqlite_master WHERE type = 'table'" };
        Ok(self.q(sql, &[])?.iter().map(|r| r.s("n")).collect())
    }
    fn columns(&self, table: &str) -> Res<Vec<String>> {
        let rows = if self.is_mysql() { self.q("SELECT column_name AS name FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ?", &[json!(table)])? } else { self.q(&format!("PRAGMA table_info(`{table}`)"), &[])? };
        Ok(rows.iter().map(|r| r.s("name")).collect())
    }
    /// Make the tables of one part ("app" or "monitor") that are not there yet.
    pub fn create(&self, part: &str) -> Res<()> {
        let there = self.tables()?;
        self.with(|c| {
            for t in schema(self.kind(), part) {
                if there.iter().any(|x| *x == t.s("name")) { continue; }
                c.ddl(&t.s("create"))?;
                for i in t["indexes"].as_array().unwrap() { c.ddl(i.as_str().unwrap())?; }
            }
            Ok(())
        })
    }
    /// What has to change so that this database fits this version. Tables of others are left alone.
    pub fn differences(&self) -> Res<Vec<J>> {
        let there = self.tables()?;
        let mut out = vec![];
        for t in schema(self.kind(), "app") {
            let name = t.s("name");
            if !there.contains(&name) {
                out.push(json!({"type": "create_table", "table": name, "column": null, "sql": t.s("create") + ";", "risk": "low", "message": format!("Create new table `{name}`. No data loss.")}));
                continue;
            }
            let (have, want) = (self.columns(&name)?, t["columns"].as_array().unwrap());
            for c in want {
                let col = c[0].as_str().unwrap();
                if !have.iter().any(|h| h == col) { out.push(json!({"type": "add_column", "table": name, "column": col, "sql": format!("ALTER TABLE {name} ADD COLUMN {};", c[1].as_str().unwrap()), "risk": "low", "message": format!("Add column `{col}` to `{name}`. Existing rows get NULL/default.")})); }
            }
            for h in have { if !want.iter().any(|c| c[0] == h.as_str()) {
                out.push(json!({"type": "drop_column", "table": name, "column": h, "sql": format!("ALTER TABLE {name} DROP COLUMN {h};"), "risk": "high", "message": format!("Drop column `{h}` from `{name}`. DATA LOSS: all values in this column will be removed.")}));
            } }
        }
        Ok(out)
    }
    pub fn run_changes(&self, sql: &[String]) -> Res<usize> { self.with(|c| { for s in sql { c.ddl(s)?; } Ok(sql.len()) }) }
}

/// A row with real booleans and JSON values. With `api` its times are written for the browser.
pub fn shape(table: &str, mut row: J, api: bool) -> J {
    static KINDS: OnceLock<HashMap<String, Vec<(String, u8)>>> = OnceLock::new();
    let all = KINDS.get_or_init(|| schema("sqlite", "app").iter().map(|t| (t.s("name"), t["columns"].as_array().unwrap().iter().filter_map(|c| {
        let k = match c[1].as_str().unwrap().split(' ').nth(1).unwrap_or("") { "BOOLEAN" => 1, "JSON" => 2, "DATETIME" => 3, _ => return None };
        Some((c[0].as_str().unwrap().to_string(), k))
    }).collect())).collect());
    for (name, kind) in all.get(table).into_iter().flatten() {
        let Some(v) = row.get_mut(name) else { continue };
        if v.is_null() { continue; }
        match kind { 1 => *v = json!(v.as_i64() == Some(1) || *v == true), 2 => *v = parsed(v, J::Null), _ => if api { *v = iso(v) } }
    }
    row
}
pub fn schema(kind: &str, part: &str) -> Vec<J> {
    static S: OnceLock<J> = OnceLock::new();
    S.get_or_init(|| serde_json::from_str(include_str!("schema.json")).unwrap())[kind][part].as_array().unwrap().clone()
}

/// The login of a database server that .env holds, in use or not.
pub fn saved() -> Option<Server> {
    let mode = if config::or("DB_MODE", "auto").trim().eq_ignore_ascii_case("test") && config::get("DB_TYPE").trim().eq_ignore_ascii_case("mysql") { "TEST" } else { "LIVE" };
    let g = |k: &str, d: &str| config::or(&format!("DB_{mode}_{k}"), d);
    let s = Server { host: g("HOST", "127.0.0.1"), port: g("PORT", "3306").trim().parse().unwrap_or(3306), user: g("USER", ""), password: g("PASSWORD", ""), name: g("NAME", "dockliner") };
    (!s.user.is_empty() && !s.password.is_empty()).then_some(s)
}
/// Which database .env asks for: a file, or a server.
pub fn wanted() -> Res<Result<PathBuf, Server>> {
    let url = config::get("DATABASE_URL");
    if let Some(p) = url.strip_prefix("sqlite:///") { return Ok(Ok(p.into())); }
    if !url.is_empty() { return Err(Fail::new(500, "DOCKLINER_DATABASE_URL can only name a SQLite file. For MySQL use DOCKLINER_DB_LIVE_*.")); }
    let any = |p: &str| ["HOST", "USER", "PASSWORD", "NAME"].iter().any(|k| !config::get(&format!("DB_{p}_{k}")).is_empty());
    let mode = match config::or("DB_MODE", "auto").trim().to_lowercase().as_str() { "live" => "LIVE", "test" => "TEST", "auto" => if any("LIVE") { "LIVE" } else { "TEST" }, m => return Err(Fail::new(500, format!("DOCKLINER_DB_MODE must be auto, test, or live. Got: {m}"))) };
    match config::or("DB_TYPE", "sqlite").trim().to_lowercase().as_str() {
        "sqlite" => Ok(Ok(if mode == "TEST" { config::or("SQLITE_TEST_DB_PATH", "./dockliner_test.db") } else { config::or("SQLITE_DB_PATH", &config::or("DB_PATH", "./dockliner.db")) }.into())),
        "mysql" => {
            let g = |k: &str, d: &str| config::or(&format!("DB_{mode}_{k}"), d);
            let s = Server { host: g("HOST", "localhost"), port: g("PORT", "3306").trim().parse().unwrap_or(3306), user: g("USER", ""), password: g("PASSWORD", ""), name: g("NAME", if mode == "LIVE" { "dockliner" } else { "dockliner_test" }) };
            if s.user.is_empty() || s.password.is_empty() { return Err(Fail::new(500, format!("MySQL needs DOCKLINER_DB_{mode}_USER and DOCKLINER_DB_{mode}_PASSWORD in .env"))); }
            Ok(Err(s))
        }
        t => Err(Fail::new(500, format!("DOCKLINER_DB_TYPE must be sqlite or mysql. Got: {t}"))),
    }
}
pub fn monitor_file() -> PathBuf { config::logs_dir().join("metrics.db") }

pub fn open() -> Res<()> {
    let d = match wanted()? { Ok(path) => Db::file(&path)?, Err(s) => wait_for(&s)? };
    if !d.tables()?.iter().any(|t| schema(d.kind(), "app").iter().any(|m| m.s("name") == *t)) { d.create("app")?; }
    // A table that is only an addition needs no question.
    if !d.tables()?.iter().any(|t| t == "operation_texts") { let t = schema(d.kind(), "app").into_iter().find(|t| t.s("name") == "operation_texts").unwrap(); d.with(|c| { c.ddl(&t.s("create"))?; for i in t["indexes"].as_array().unwrap() { c.ddl(i.as_str().unwrap())?; } Ok(()) })?; }
    *PENDING.write().unwrap() = d.differences()?;
    let m = if d.is_mysql() { d.clone() } else { let m = Db::file(&monitor_file())?; m.with(|c| { c.q("PRAGMA journal_mode=WAL", &[])?; c.ddl("PRAGMA synchronous=NORMAL") })?; m };
    m.create("monitor")?;
    *MAIN.write().unwrap() = Some(d);
    *MONITOR.write().unwrap() = Some(m);
    Ok(())
}

/// After a reboot the database server may come up later than DockLiner, so it is waited for.
fn wait_for(s: &Server) -> Res<Db> {
    let mut told = 0;
    loop {
        match Db::server(s).and_then(|d| { d.q("SELECT 1", &[])?; Ok(d) }) {
            Ok(d) => return Ok(d),
            Err(e) => {
                let refused = ["1044", "1045", "1049"].iter().any(|c| e.text().contains(c));
                if refused || now() - told > 60 {
                    told = now();
                    eprintln!("[DockLiner] The database does not answer: {e}\n[DockLiner] Fix DOCKLINER_DB_LIVE_* in .env, or go back to the local file with: dockliner use-local-db");
                }
                if refused { return Err(e); }
                sleep(2.0);
            }
        }
    }
}
