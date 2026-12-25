//! DockLiner: deploys and watches Docker projects on one server.
mod alerts;
mod auth;
mod backup;
mod cli;
mod config;
mod db;
mod dbmove;
mod deploy;
mod docker;
mod downloads;
mod env_file;
mod files;
mod images;
mod jobs;
mod logs;
mod mcp;
mod misc;
mod monitor;
mod net;
mod oplog;
mod owners;
mod pages;
mod projects;
mod push;
mod server;
mod store;
#[cfg(debug_assertions)]
mod proxy;
mod upgrade;
mod util;
mod timeline;
mod visits;
mod web;

use serde_json::json;
use std::{net::{SocketAddr, ToSocketAddrs}, path::Path, sync::Arc};
use tower_http::compression::{predicate::{Predicate, SizeAbove}, CompressionLayer, CompressionLevel};
use util::*;

fn main() {
    if let Err(e) = start() { eprintln!("[DockLiner] {e}"); std::process::exit(1); }
}
fn start() -> Res<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a.ends_with("main.py")) { args.remove(0); }  // that name is only for `ps`: the scripts look for it
    if args.first().is_some_and(|a| a == "--version") { println!("{}", config::VERSION); return Ok(()); }
    home()?;
    config::load()?;
    for d in [config::projects_dir(), config::downloads_dir(), config::logs_dir()] { std::fs::create_dir_all(&d).map_err(|e| Fail::new(500, format!("{}: {e}", show(&d))))?; }
    if cli::run(&args)? { return Ok(()); }
    db::open()?;
    serve()
}
/// Templates, settings and data are looked for below the working folder.
fn home() -> Res<()> {
    let exe = std::env::current_exe().map(real).unwrap_or_default();
    let places = std::iter::once(Path::new(".")).chain(exe.ancestors().skip(1).take(3));
    let Some(p) = places.into_iter().find(|p| p.join("app/templates").is_dir()) else { return bad("Start DockLiner in its own folder (the one with app/templates)") };
    Ok(std::env::set_current_dir(p)?)
}

fn serve() -> Res<()> {
    let mut r = web::Routes::default();
    pages::routes(&mut r);
    projects::routes(&mut r);
    downloads::routes(&mut r);
    upgrade::routes(&mut r);
    misc::routes(&mut r);
    server::routes(&mut r);
    mcp::routes(&mut r);
    let small = |_: axum::http::StatusCode, _: axum::http::Version, h: &axum::http::HeaderMap, _: &axum::http::Extensions| {
        let t = h.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
        !h.contains_key("x-accel-buffering") && (t.starts_with("text/") || t.contains("json") || t.contains("svg"))
    };
    let app = axum::Router::new().fallback(web::serve).with_state(Arc::new(r)).layer(CompressionLayer::new().quality(CompressionLevel::Precise(5)).compress_when(SizeAbove::new(1000).and(small)));
    let (host, port) = (config::hosts().remove(0), config::port()?);
    config::IN_USE.store(port, std::sync::atomic::Ordering::Relaxed);
    let at: SocketAddr = (host.as_str(), port).to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or(Fail::new(500, format!("DOCKLINER_HOST={host} is not an address of this server")))?;
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(256).enable_all().build()?.block_on(async move {
        let l = tokio::net::TcpListener::bind(at).await.map_err(|e| Fail::new(500, format!("Can't listen on {at}: {e}")))?;
        println!("[DockLiner] {} on http://{at}", config::VERSION);
        begin();
        let stop = async { quit().await; println!("[DockLiner] stopping"); };
        let served = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>());
        // An open live view must not hold up the end.
        tokio::select! { r = served => r.map_err(Fail::from), _ = stop => Ok(()) }
    })?;
    std::process::exit(0)
}
#[cfg(unix)]
async fn quit() { let mut t = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap(); tokio::select! { _ = t.recv() => {}, _ = tokio::signal::ctrl_c() => {} } }
#[cfg(not(unix))]
async fn quit() { let _ = tokio::signal::ctrl_c().await; }

/// What runs beside the pages.
fn begin() {
    thread("tidy", || {
        if let Err(e) = close_interrupted() { eprintln!("[DockLiner] {e}"); }
        if docker::installed() { backup::recover(); backup::prune_all(); }
    });
    downloads::keep_clean();
    monitor::start();
    alerts::start();
    oplog::start();
    visits::start();
    images::sweep();
}
/// Nothing can still run after a restart: say so where somebody waits for the end.
fn close_interrupted() -> Res<()> {
    let d = db::main();
    let open = d.q(&format!("SELECT op_key, MIN(project_id) AS project_id, MIN(op_type) AS op_type FROM operation_logs WHERE op_key IS NOT NULL AND op_key NOT IN (SELECT op_key FROM operation_logs WHERE op_key IS NOT NULL AND status IN {}) GROUP BY op_key", jobs::FINAL), &[])?;
    for mut o in open {
        for (k, v) in [("status", json!("error")), ("line", json!("[interrupted] DockLiner restarted while this was running; run it again")), ("created_at", json!(stamp()))] { o[k] = v; }
        d.insert("operation_logs", o)?;
    }
    Ok(())
}
