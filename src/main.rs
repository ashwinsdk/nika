use nika::config::Config;
use nika::proxy::router;
use nika::state::AppState;
use nika::tui::render_status;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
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

async fn run_status(args: &[String]) {
    let config = load_config_or_exit();
    let url = format!("http://{}/status", config.listen_addr);
    let watch = args.iter().any(|a| a == "-w" || a == "--watch");
    let as_json = args.iter().any(|a| a == "--json");

    loop {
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

        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
            );
        } else {
            if watch {
                print!("\x1b[2J\x1b[H");
            }
            print!("{}", render_status(&val, &config.listen_addr));
            if watch {
                println!("Refreshing every 2s (Ctrl+C to exit)");
            }
            let _ = io::stdout().flush();
        }

        if !watch {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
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

async fn run_add_key() {
    let config = load_config_or_exit();
    if config.providers.is_empty() {
        eprintln!("no providers configured");
        std::process::exit(1);
    }

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();

    let provider_idx = if config.providers.len() == 1 {
        0
    } else {
        for (i, p) in config.providers.iter().enumerate() {
            println!("{}. {} ({})", i + 1, p.name, p.key_file);
        }
        print!("Select provider [1]: ");
        let _ = io::stdout().flush();
        let choice = lines
            .next()
            .and_then(Result::ok)
            .unwrap_or_default()
            .trim()
            .to_string();
        if choice.is_empty() {
            0
        } else {
            match choice.parse::<usize>() {
                Ok(n) if n >= 1 && n <= config.providers.len() => n - 1,
                _ => {
                    eprintln!("invalid provider selection");
                    std::process::exit(1);
                }
            }
        }
    };

    let provider = &config.providers[provider_idx];
    print!("Enter API key for {}: ", provider.name);
    let _ = io::stdout().flush();
    let key = lines
        .next()
        .and_then(Result::ok)
        .unwrap_or_default()
        .trim()
        .to_string();
    if key.is_empty() {
        eprintln!("empty key, nothing added");
        std::process::exit(1);
    }

    let key_path = Path::new(&provider.key_file);
    if let Some(parent) = key_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("failed to create dir: {}", e);
                std::process::exit(1);
            }
        }
    }

    let needs_newline = fs::read_to_string(key_path)
        .map(|s| !s.is_empty() && !s.ends_with('\n'))
        .unwrap_or(false);

    let mut file = match OpenOptions::new().create(true).append(true).open(key_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("failed to open {}: {}", key_path.display(), e);
            std::process::exit(1);
        }
    };
    if needs_newline {
        let _ = writeln!(file);
    }
    if let Err(e) = writeln!(file, "{}", key) {
        eprintln!("failed to write key: {}", e);
        std::process::exit(1);
    }

    println!("Added key to {} ({}).", provider.name, provider.key_file);

    if TcpStream::connect(&config.listen_addr).is_ok() {
        let url = format!("http://{}/reload", config.listen_addr);
        if let Ok(resp) = reqwest::Client::new().post(&url).send().await {
            if resp.status().is_success() {
                println!("Reloaded running nika server.");
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => run_serve().await,
        Some("status") => run_status(&args[1..]).await,
        Some("add-key") => run_add_key().await,
        _ => run_opencode(&args),
    }
}
