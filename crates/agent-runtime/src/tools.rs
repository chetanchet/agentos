use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_common::sys;
use agent_shell;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub id: String,
    pub name: String,
    pub output: String,
    pub ok: bool,
}

pub fn openai_tool_defs() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "shell",
                "description": "Execute a shell command in AgentOS and return exit code, stdout, and stderr.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to run" },
                        "timeout_secs": { "type": "integer", "description": "Optional timeout (default 30)" }
                    },
                    "required": ["command"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read text contents of a file on disk.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to read" },
                        "max_bytes": { "type": "integer", "description": "Maximum bytes to return (default 16384)" }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Write or overwrite a text file on disk (creates parent directories).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to write" },
                        "content": { "type": "string", "description": "File contents" }
                    },
                    "required": ["path", "content"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "List entries in a directory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Directory path (default .)" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "sys_info",
                "description": "Return AgentOS kernel, uptime, memory, CPU, process count, and network status.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        }
    ])
}

pub fn anthropic_tool_defs() -> Value {
    json!([
        {
            "name": "shell",
            "description": "Execute a shell command in AgentOS and return exit code, stdout, and stderr.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_secs": { "type": "integer" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "read_file",
            "description": "Read text contents of a file.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "max_bytes": { "type": "integer" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "write_file",
            "description": "Write or overwrite a text file.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }
        },
        {
            "name": "list_dir",
            "description": "List entries in a directory.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                }
            }
        },
        {
            "name": "sys_info",
            "description": "Return AgentOS kernel, uptime, memory, CPU, process count, and network status.",
            "input_schema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

fn resolve_path(workdir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workdir.join(p)
    }
}

pub fn execute_tool(call: &ToolCall, workdir: &Path) -> ToolResult {
    match call.name.as_str() {
        "shell" => {
            let cmd = call
                .arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let timeout = call
                .arguments
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(30)
                .clamp(1, 300);
            if cmd.is_empty() {
                return ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: "missing required 'command'".to_string(),
                    ok: false,
                };
            }
            let (code, stdout, stderr) =
                agent_shell::capture_command(cmd, Some(workdir), Duration::from_secs(timeout));
            let mut out = format!("exit_code: {}\n", code);
            if !stdout.is_empty() {
                out.push_str("stdout:\n");
                out.push_str(&truncate_str(&stdout, 12_000));
                if !stdout.ends_with('\n') {
                    out.push('\n');
                }
            }
            if !stderr.is_empty() {
                out.push_str("stderr:\n");
                out.push_str(&truncate_str(&stderr, 4_000));
            }
            ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                output: out,
                ok: code == 0,
            }
        }
        "read_file" => {
            let Some(raw) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                return ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: "missing required 'path'".to_string(),
                    ok: false,
                };
            };
            let max_bytes = call
                .arguments
                .get("max_bytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(16_384)
                .min(262_144) as usize;
            let path = resolve_path(workdir, raw);
            match fs::read(&path) {
                Ok(bytes) => {
                    let truncated = bytes.len() > max_bytes;
                    let slice = &bytes[..bytes.len().min(max_bytes)];
                    let mut text = String::from_utf8_lossy(slice).into_owned();
                    if truncated {
                        text.push_str(&format!("\n...[truncated, {} total bytes]", bytes.len()));
                    }
                    ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: text,
                        ok: true,
                    }
                }
                Err(e) => ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("read error: {}", e),
                    ok: false,
                },
            }
        }
        "write_file" => {
            let Some(raw) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                return ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: "missing required 'path'".to_string(),
                    ok: false,
                };
            };
            let content = call
                .arguments
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let path = resolve_path(workdir, raw);
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match fs::write(&path, content) {
                Ok(()) => ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("wrote {} bytes to {}", content.len(), path.display()),
                    ok: true,
                },
                Err(e) => ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("write error: {}", e),
                    ok: false,
                },
            }
        }
        "list_dir" => {
            let raw = call
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let path = resolve_path(workdir, raw);
            match fs::read_dir(&path) {
                Ok(rd) => {
                    let mut lines = Vec::new();
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let kind = entry
                            .file_type()
                            .map(|t| if t.is_dir() { "/" } else { "" })
                            .unwrap_or("");
                        lines.push(format!("{}{}", name, kind));
                    }
                    lines.sort();
                    ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: lines.join("\n"),
                        ok: true,
                    }
                }
                Err(e) => ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("list_dir error: {}", e),
                    ok: false,
                },
            }
        }
        "sys_info" => {
            let u = sys::uname_info();
            let mem = sys::read_meminfo();
            let (up, _) = sys::read_uptime();
            let procs = sys::list_processes();
            let ifaces: Vec<Value> = sys::list_net_ifaces()
                .into_iter()
                .map(|(n, ip, st)| {
                    json!({
                        "name": n,
                        "ip": ip.map(|i| i.to_string()),
                        "state": st,
                    })
                })
                .collect();
            let payload = json!({
                "os": "AgentOS 0.1.0",
                "kernel": format!("{} {} {}", u.sysname, u.release, u.machine),
                "hostname": u.nodename,
                "cpus": sys::num_cpus(),
                "uptime_secs": up,
                "mem_total_kib": mem.total_kib,
                "mem_used_kib": mem.used_kib(),
                "mem_available_kib": mem.available_kib,
                "self_rss_kib": sys::read_self_rss_kib(),
                "process_count": procs.len(),
                "network": ifaces,
            });
            ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                output: payload.to_string(),
                ok: true,
            }
        }
        other => ToolResult {
            id: call.id.clone(),
            name: call.name.clone(),
            output: format!("unknown tool: {}", other),
            ok: false,
        },
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...[truncated {} bytes]", &s[..end], s.len() - end)
    }
}
