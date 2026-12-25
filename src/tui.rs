use crate::state::now_unix;
use serde_json::Value;
use std::io::IsTerminal;

struct Row {
    key: String,
    state: String,
    quota: String,
    rate: String,
    reqs: String,
    tokens: String,
    note: String,
}

pub fn render_status(val: &Value, listen_addr: &str) -> String {
    let color = std::io::stdout().is_terminal();
    let now = now_unix();
    let mut out = String::new();

    let providers = val
        .get("providers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut total_active = 0usize;
    let mut total_paused = 0usize;
    let mut total_disabled = 0usize;
    let mut total_reqs = 0u64;
    let mut total_tokens = 0u64;

    for p in &providers {
        if let Some(keys) = p.get("keys").and_then(Value::as_array) {
            for k in keys {
                match k.get("status").and_then(Value::as_str).unwrap_or("") {
                    "current-active" | "active" => total_active += 1,
                    "paused" => total_paused += 1,
                    "disabled" => total_disabled += 1,
                    _ => {}
                }
                total_reqs += k.get("requests").and_then(Value::as_u64).unwrap_or(0);
                total_tokens += k.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
            }
        }
    }

    let header = format!(
        "nika {}  |  active: {}  paused: {}  disabled: {}  |  reqs: {}  tokens: {}",
        listen_addr,
        total_active,
        total_paused,
        total_disabled,
        total_reqs,
        fmt_count(total_tokens)
    );
    out.push_str(&paint(&header, "1;37", color));
    out.push('\n');

    for p in &providers {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("unknown");
        let multi = p
            .get("allow_multi_key")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let keys = p
            .get("keys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        out.push('\n');
        let title = format!("{} (multi_key={})", name, multi);
        out.push_str(&paint(&title, "1;36", color));
        out.push('\n');

        let mut rows = Vec::with_capacity(keys.len());
        for k in &keys {
            rows.push(build_row(k, now));
        }

        let headers = [
            "Key",
            "State",
            "Quota",
            "Rate",
            "Reqs (OK/Err)",
            "Tokens",
            "Note",
        ];
        let mut widths = headers.map(str::len);
        for r in &rows {
            widths[0] = widths[0].max(r.key.len());
            widths[1] = widths[1].max(r.state.len());
            widths[2] = widths[2].max(r.quota.len());
            widths[3] = widths[3].max(r.rate.len());
            widths[4] = widths[4].max(r.reqs.len());
            widths[5] = widths[5].max(r.tokens.len());
            widths[6] = widths[6].max(r.note.len());
        }

        out.push_str(&border('┌', '┬', '┐', &widths));
        out.push_str(&format_line(&headers, &widths, None, color));
        out.push_str(&border('├', '┼', '┤', &widths));
        for r in &rows {
            let cells = [
                r.key.as_str(),
                r.state.as_str(),
                r.quota.as_str(),
                r.rate.as_str(),
                r.reqs.as_str(),
                r.tokens.as_str(),
                r.note.as_str(),
            ];
            let state_code = match r.state.as_str() {
                "current-active" => Some("1;32"),
                "active" => Some("36"),
                "paused" => Some("33"),
                "disabled" => Some("31"),
                _ => None,
            };
            out.push_str(&format_line(&cells, &widths, state_code, color));
        }
        out.push_str(&border('└', '┴', '┘', &widths));
    }

    out
}

fn build_row(k: &Value, now: u64) -> Row {
    let id = k
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let state = k
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();

    let quota = match (
        k.get("used_percent").and_then(Value::as_f64),
        k.get("daily_quota_used").and_then(Value::as_u64),
        k.get("daily_quota_limit").and_then(Value::as_u64),
    ) {
        (Some(pct), Some(used), Some(limit)) => {
            format!("{:.1}% ({}/{})", pct, fmt_count(used), fmt_count(limit))
        }
        (Some(pct), _, _) => format!("{:.1}%", pct),
        _ => "unknown".to_string(),
    };

    let rate = if state == "paused" {
        "-".to_string()
    } else {
        match (
            k.get("rate_limit").and_then(Value::as_u64),
            k.get("rate_remaining").and_then(Value::as_u64),
        ) {
            (Some(lim), Some(rem)) if lim > 0 => {
                let used = lim.saturating_sub(rem);
                format!("{}/{}", used, lim)
            }
            _ => "-".to_string(),
        }
    };

    let reqs_n = k.get("requests").and_then(Value::as_u64).unwrap_or(0);
    let ok_n = k.get("successes").and_then(Value::as_u64).unwrap_or(0);
    let err_n = k.get("errors").and_then(Value::as_u64).unwrap_or(0);
    let reqs = format!("{} ({}/{})", reqs_n, ok_n, err_n);

    let toks = k.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
    let tokens = fmt_count(toks);

    let mut notes = Vec::new();
    if let Some(reason) = k.get("reason").and_then(Value::as_str) {
        notes.push(reason.to_string());
    }
    if let Some(ts) = k.get("reset_at_unix").and_then(Value::as_u64) {
        notes.push(format!("resets {}", fmt_countdown(ts, now)));
    }
    let inflight = k.get("in_flight").and_then(Value::as_u64).unwrap_or(0);
    if inflight > 0 {
        notes.push(format!("inflight={}", inflight));
    }
    if let Some(err) = k.get("quota_check_error").and_then(Value::as_str) {
        notes.push(format!("stale: {}", err));
    }
    let note = if notes.is_empty() {
        "-".to_string()
    } else {
        notes.join(", ")
    };

    Row {
        key: id,
        state,
        quota,
        rate,
        reqs,
        tokens,
        note,
    }
}

fn fmt_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_countdown(reset_ts: u64, now: u64) -> String {
    if reset_ts <= now {
        return "now".to_string();
    }
    let diff = reset_ts - now;
    let hours = diff / 3600;
    let mins = (diff % 3600) / 60;
    let secs = diff % 60;
    if hours > 0 {
        format!("in {}h {}m", hours, mins)
    } else if mins > 0 {
        format!("in {}m {}s", mins, secs)
    } else {
        format!("in {}s", secs)
    }
}

fn border(left: char, mid: char, right: char, widths: &[usize; 7]) -> String {
    let mut s = String::new();
    s.push(left);
    for (i, &w) in widths.iter().enumerate() {
        for _ in 0..(w + 2) {
            s.push('─');
        }
        s.push(if i + 1 == widths.len() { right } else { mid });
    }
    s.push('\n');
    s
}

fn format_line(
    cells: &[&str; 7],
    widths: &[usize; 7],
    state_code: Option<&str>,
    color: bool,
) -> String {
    let mut s = String::from("│");
    for (i, (&cell, &w)) in cells.iter().zip(widths.iter()).enumerate() {
        s.push(' ');
        let padded = format!("{:<width$}", cell, width = w);
        if i == 1 {
            if let Some(code) = state_code {
                s.push_str(&paint(&padded, code, color));
            } else {
                s.push_str(&padded);
            }
        } else {
            s.push_str(&padded);
        }
        s.push(' ');
        s.push('│');
    }
    s.push('\n');
    s
}

fn paint(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{}m{}\x1b[0m", code, text)
    } else {
        text.to_string()
    }
}
