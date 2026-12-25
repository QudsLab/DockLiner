//! Commands for the terminal: `python3 main.py COMMAND` or the program itself.
use crate::{config, db, dbmove, env_file, util::*};
use serde_json::json;
use std::path::{Path, PathBuf};

pub const HELP: &str = "DockLiner: deploys and watches Docker projects on one server.

  (nothing)                  start the server
  setup [--port N]           write a new .env (the old one is kept as .env.bak)
  migrate [--dry-run]        change the tables to what this version needs
  backup-db FILE             copy the database, whatever it runs on, to an SQLite file
  use-local-db [--old]       leave the database server: copy its data to the local file and use that
                             (--old: don't copy, use the local file as it is)
  delete-local-db            delete the local file after a move to a database server
  db-url                     say which database is used
  --version";

fn say(t: impl std::fmt::Display) { println!("[dockliner] {t}"); }
/// Does the command, when it is one.
pub fn run(a: &[String]) -> Res<bool> {
    let Some(what) = a.first() else { return Ok(false) };
    let has = |f: &str| a.iter().any(|x| x == f);
    match what.as_str() {
        "setup" => {
            let port = match a.iter().position(|x| x == "--port") {
                Some(i) => { let p: u16 = a.get(i + 1).and_then(|p| p.parse().ok()).ok_or(Fail::new(400, "--port needs a number"))?; if !config::port_free("0.0.0.0", p) { return bad(format!("Port {p} is in use")); } p }
                None => config::allowed_ports().into_iter().chain(50000..60000).find(|p| config::port_free("0.0.0.0", *p)).ok_or(Fail::new(500, "No free port"))?,
            };
            let env = Path::new(".env");
            if env.exists() { copy_file(env, Path::new(".env.bak"))?; say("the old .env is now .env.bak"); }
            write_private(env, env_file::refine("").as_bytes())?;
            config::load()?;
            config::write(&[("PORT", port.to_string())])?;
            say(format!("wrote .env, port {port}"));
        }
        "db-url" => match db::wanted()? { Ok(p) => println!("sqlite:///{}", show(real(p))), Err(s) => println!("mysql://{}:{}/{}", s.host, s.port, s.name) },
        "backup-db" => { let f = a.get(1).ok_or(Fail::new(400, "backup-db needs a file name"))?; db::open()?; dbmove::to_file(Path::new(f))?; say(format!("database copied to {f}")); }
        "migrate" => {
            db::open()?;
            let ops = db::main().differences()?;
            if ops.is_empty() { say("no pending migrations"); }
            else if has("--dry-run") { for o in ops { say(format!("[{}] {}\n    {}", o.s("risk"), o.s("message"), o.s("sql"))); } }
            else { say(format!("applied {} changes", db::main().run_changes(&ops.iter().map(|o| o.s("sql")).collect::<Vec<_>>())?)); }
        }
        "use-local-db" => {
            if db::wanted()?.is_ok() { say("DockLiner uses a local file already"); return Ok(true); }
            if !has("--old") { db::open()?; }
            let p = dbmove::back_to_local(!has("--old")).map_err(|e| Fail::new(500, format!("The server's data could not be copied: {}\nTo go on with the local file as it was before the move: use-local-db --old", dbmove::explain(&e))))?;
            say(format!("DockLiner uses {} after a restart", show(p)));
        }
        "delete-local-db" => {
            if db::wanted()?.is_ok() { return bad("The local file is the database in use; it stays"); }
            let f = PathBuf::from(config::or("SQLITE_DB_PATH", "./dockliner.db"));
            if f.exists() { std::fs::remove_file(&f)?; say(json!({"deleted": show(&f)})); } else { say("there is no local file"); }
        }
        "--help" | "-h" | "help" => println!("{HELP}"),
        w => return bad(format!("Unknown command: {w}\n\n{HELP}")),
    }
    Ok(true)
}
