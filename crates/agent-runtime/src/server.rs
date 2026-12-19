use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use agent_common::sys;
use agent_shell;
use serde_json::{json, Value};

use crate::llm::LlmConfig;

/// Minimal single-threaded HTTP/1.1 JSON daemon so external orchestrators / host AI agents
/// can control this microVM with near-zero memory overhead.
pub fn serve(bind_addr: &str, workdir: &Path) -> io::Result<()> {
    let listener = TcpListener::bind(bind_addr)?;
    println!("AgentOS RPC daemon listening on http://{}", bind_addr);
    println!("Endpoints: GET /health, GET /info, POST /exec, POST /fs/read, POST /fs/write, POST /agent/run");

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let _ = handle_client(stream, workdir);
            }
            Err(e) => {
                eprintln!("accept error: {}", e);
            }
        }
    }
    Ok(())
}

fn handle_client(mut stream: TcpStream, workdir: &Path) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(|c| c == '\r' || c == '\n');
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(1_048_576);
            }
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }

    let (status, resp_json) = route(method, path, &body, workdir);
    let resp_bytes = serde_json::to_vec(&resp_json).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        reason,
        resp_bytes.len()
    )?;
    stream.write_all(&resp_bytes)?;
    stream.flush()
}

fn route(method: &str, path: &str, body: &[u8], workdir: &Path) -> (u16, Value) {
    match (method, path) {
        ("GET", "/health") => (200, json!({ "status": "ok" })),
        ("GET", "/info") => {
            let mem = sys::read_meminfo();
            let (up, _) = sys::read_uptime();
            let u = sys::uname_info();
            (
                200,
                json!({
                    "os": "AgentOS 0.1.0",
                    "kernel": format!("{} {} {}", u.sysname, u.release, u.machine),
                    "uptime_secs": up,
                    "cpus": sys::num_cpus(),
                    "mem_total_kib": mem.total_kib,
                    "mem_used_kib": mem.used_kib(),
                    "mem_available_kib": mem.available_kib,
                    "self_rss_kib": sys::read_self_rss_kib(),
                    "process_count": sys::list_processes().len(),
                }),
            )
        }
        ("POST", "/exec") => {
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return (400, json!({ "error": "invalid JSON" }));
            };
            let Some(cmd) = v.get("command").and_then(|c| c.as_str()) else {
                return (400, json!({ "error": "missing 'command'" }));
            };
            let timeout = v
                .get("timeout_secs")
                .and_then(|t| t.as_u64())
                .unwrap_or(30)
                .clamp(1, 300);
            let dir = v
                .get("workdir")
                .and_then(|w| w.as_str())
                .map(Path::new)
                .unwrap_or(workdir);
            let (code, stdout, stderr) =
                agent_shell::capture_command(cmd, Some(dir), Duration::from_secs(timeout));
            (
                200,
                json!({
                    "exit_code": code,
                    "stdout": stdout,
                    "stderr": stderr,
                }),
            )
        }
        ("POST", "/fs/read") => {
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return (400, json!({ "error": "invalid JSON" }));
            };
            let Some(p) = v.get("path").and_then(|s| s.as_str()) else {
                return (400, json!({ "error": "missing 'path'" }));
            };
            match fs::read_to_string(p) {
                Ok(content) => (200, json!({ "path": p, "content": content })),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/fs/write") => {
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return (400, json!({ "error": "invalid JSON" }));
            };
            let Some(p) = v.get("path").and_then(|s| s.as_str()) else {
                return (400, json!({ "error": "missing 'path'" }));
            };
            let content = v.get("content").and_then(|s| s.as_str()).unwrap_or("");
            match fs::write(p, content) {
                Ok(()) => (200, json!({ "path": p, "bytes": content.len() })),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/agent/run") => {
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return (400, json!({ "error": "invalid JSON" }));
            };
            let Some(prompt) = v.get("prompt").and_then(|s| s.as_str()) else {
                return (400, json!({ "error": "missing 'prompt'" }));
            };
            let max_steps = v
                .get("max_steps")
                .and_then(|n| n.as_u64())
                .unwrap_or(8)
                .clamp(1, 32) as usize;
            let cfg = LlmConfig::from_env();
            match crate::run_loop(cfg, prompt, workdir, max_steps, false) {
                Ok(answer) => (200, json!({ "answer": answer })),
                Err(e) => (500, json!({ "error": e.to_string() })),
            }
        }
        _ => (404, json!({ "error": "not found" })),
    }
}
