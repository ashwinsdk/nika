use nika::config::Config;
use nika::proxy::router;
use nika::state::AppState;
use std::env;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

fn resolve_config_path() -> PathBuf {
    if let Ok(p) = env::var("NIKA_CONFIG") {
        return PathBuf::from(p);
    }
    let local = PathBuf::from("config.toml");
    if local.exists() {
        return local;
    }
    if let Ok(home) = env::var("HOME") {
        let global = PathBuf::from(home).join(".config/nika/config.toml");
        if global.exists() {
            return global;
        }
    }
    local
}

fn load_config_or_exit() -> Config {
    let config_path = resolve_config_path();
    match Config::from_file(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {}", e);
            std::process::exit(1);
        }
    }
}

async fn run_serve() {
    let config = load_config_or_exit();
    let listen_addr = config.listen_addr.clone();
    let state = match AppState::new(config) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("startup error: {}", e);
            std::process::exit(1);
        }
    };

    let listener = match TcpListener::bind(&listen_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind error on {}: {}", listen_addr, e);
            std::process::exit(1);
        }
    };

    eprintln!("nika listening on http://{}", listen_addr);
    if let Err(e) = axum::serve(listener, router(state)).await {
        eprintln!("server error: {}", e);
        std::process::exit(1);
    }
}

async fn run_status() {
    let config = load_config_or_exit();
    let url = format!("http://{}/status", config.listen_addr);
    let resp = match reqwest::get(&url).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("nika is not running at {} ({})", url, e);
            std::process::exit(1);
        }
    };
    let val: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("invalid status response: {}", e);
            std::process::exit(1);
        }
    };
    if let Some(providers) = val.get("providers").and_then(|v| v.as_array()) {
        for p in providers {
            let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
            let multi = p
                .get("allow_multi_key")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!("{} (multi_key={}):", name, multi);
            if let Some(keys) = p.get("keys").and_then(|v| v.as_array()) {
                for k in keys {
                    let id = k.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                    let st = k.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                    let reason = k.get("reason").and_then(|v| v.as_str());
                    let reset = k.get("reset_at_unix").and_then(|v| v.as_u64());
                    match (reason, reset) {
                        (Some(r), Some(ts)) => println!("  {} {} ({}, reset={})", id, st, r, ts),
                        (Some(r), None) => println!("  {} {} ({})", id, st, r),
                        _ => println!("  {} {}", id, st),
                    }
                }
            }
        }
    }
}

fn ensure_server_running(listen_addr: &str) {
    if TcpStream::connect(listen_addr).is_ok() {
        return;
    }
    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cannot locate nika binary: {}", e);
            std::process::exit(1);
        }
    };
    if let Err(e) = Command::new(exe)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        eprintln!("failed to start nika serve: {}", e);
        std::process::exit(1);
    }
    for _ in 0..30 {
        if TcpStream::connect(listen_addr).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("nika serve did not start on {}", listen_addr);
    std::process::exit(1);
}

fn run_opencode(args: &[String]) {
    let config = load_config_or_exit();
    ensure_server_running(&config.listen_addr);

    let mut cmd = Command::new("opencode");
    cmd.arg("--standalone");
    cmd.args(args);
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("failed to run opencode: {}", e);
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => run_serve().await,
        Some("status") => run_status().await,
        _ => run_opencode(&args),
    }
}
