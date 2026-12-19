pub mod llm;
pub mod server;
pub mod tools;

use std::io;
use std::path::PathBuf;
use std::time::Instant;

use agent_common::sys;

use crate::llm::{AgentSession, LlmConfig, Provider, TurnResponse};

pub fn run_loop(
    cfg: LlmConfig,
    prompt: &str,
    workdir: &std::path::Path,
    max_steps: usize,
    verbose: bool,
) -> io::Result<String> {
    let mut session = AgentSession::new(cfg, prompt);
    for step in 1..=max_steps {
        match session.next_turn()? {
            TurnResponse::FinalText(text) => {
                if verbose {
                    println!("\x1b[1;32m[agent]\x1b[0m {}", text);
                }
                return Ok(text);
            }
            TurnResponse::ToolCalls {
                assistant_text,
                calls,
            } => {
                if verbose {
                    if let Some(ref t) = assistant_text {
                        if !t.is_empty() {
                            println!("\x1b[1;36m[step {}]\x1b[0m {}", step, t);
                        }
                    }
                }
                let mut results = Vec::with_capacity(calls.len());
                for call in &calls {
                    if verbose {
                        println!("  -> tool: {}({})", call.name, call.arguments);
                    }
                    let res = tools::execute_tool(call, workdir);
                    if verbose {
                        let first_line = res.output.lines().next().unwrap_or("");
                        println!(
                            "  <- {} ({}): {}",
                            call.name,
                            if res.ok { "ok" } else { "err" },
                            first_line
                        );
                    }
                    results.push(res);
                }
                session.record_tool_results(&calls, &results);
            }
        }
    }
    Ok(format!("stopped after reaching max_steps={}", max_steps))
}

pub fn run_agent(args: &[String]) -> i32 {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("help");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let workdir = std::env::var("AGENT_WORKDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));

    match sub {
        "status" => {
            let cfg = LlmConfig::from_env();
            let mem = sys::read_meminfo();
            let (up, _) = sys::read_uptime();
            let u = sys::uname_info();
            println!("AgentOS v0.1.0");
            println!("Kernel:    {} {} {}", u.sysname, u.release, u.machine);
            println!("Uptime:    {:.3}s ({} CPUs)", up, sys::num_cpus());
            println!(
                "Memory:    {} total / {} used / {} free",
                sys::format_kib(mem.total_kib),
                sys::format_kib(mem.used_kib()),
                sys::format_kib(mem.available_kib)
            );
            println!("Agent RSS: {}", sys::format_kib(sys::read_self_rss_kib()));
            println!("Processes: {}", sys::list_processes().len());
            println!("Provider:  {:?}", cfg.provider);
            println!("Endpoint:  {}", cfg.api_url);
            println!("Model:     {}", cfg.model);
            println!(
                "API Key:   {}",
                if cfg.api_key.is_empty() {
                    "(not set)"
                } else {
                    "(configured)"
                }
            );
            for (name, ip, st) in sys::list_net_ifaces() {
                println!(
                    "Net:       {} state={} ip={}",
                    name,
                    st,
                    ip.map_or_else(|| "none".to_string(), |i| i.to_string())
                );
            }
            0
        }
        "bench" => {
            let mem = sys::read_meminfo();
            let (up, _) = sys::read_uptime();
            let rss_before = sys::read_self_rss_kib();

            // Measure syscall latency (getpid x 10_000)
            let t0 = Instant::now();
            for _ in 0..10_000 {
                unsafe { libc::getpid() };
            }
            let pid_ns = t0.elapsed().as_nanos() / 10_000;

            // Measure shell command fork/exec round-trip latency
            let t1 = Instant::now();
            let (code, _, _) = agent_shell::capture_command("true", Some(&workdir), std::time::Duration::from_secs(5));
            let spawn_ms = t1.elapsed().as_secs_f64() * 1000.0;

            // Measure JSON serialize/parse latency for agent tool payload
            let t2 = Instant::now();
            let defs = tools::openai_tool_defs();
            for _ in 0..1_000 {
                let s = serde_json::to_string(&defs).unwrap();
                let _: serde_json::Value = serde_json::from_str(&s).unwrap();
            }
            let json_us = t2.elapsed().as_micros() / 1_000;

            println!("AgentOS Benchmark");
            println!("  uptime_at_bench:   {:.3}s", up);
            println!("  mem_total:         {}", sys::format_kib(mem.total_kib));
            println!("  mem_used:          {}", sys::format_kib(mem.used_kib()));
            println!("  mem_available:     {}", sys::format_kib(mem.available_kib));
            println!("  self_rss:          {}", sys::format_kib(rss_before));
            println!("  getpid_latency:    {} ns/op", pid_ns);
            println!("  sh_exec_roundtrip: {:.2} ms (exit {})", spawn_ms, code);
            println!("  tool_json_rt:      {} us/op", json_us);
            0
        }
        "demo" => {
            let cfg = LlmConfig {
                provider: Provider::Mock,
                api_url: "mock://local".to_string(),
                api_key: String::new(),
                model: "agentos-mock-v1".to_string(),
                timeout_secs: 10,
            };
            match run_loop(cfg, "Verify AgentOS tools and write a health note.", &workdir, 8, true) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("agent demo failed: {}", e);
                    1
                }
            }
        }
        "run" => {
            let mut max_steps = std::env::var("AGENT_MAX_STEPS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(10usize);
            let mut max_mem_mb: Option<u64> = None;
            let mut max_cpu_s: Option<u64> = None;
            let mut prompt_parts = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--max-steps" if i + 1 < rest.len() => {
                        max_steps = rest[i + 1].parse().unwrap_or(max_steps);
                        i += 2;
                    }
                    "--max-mem-mb" if i + 1 < rest.len() => {
                        max_mem_mb = rest[i + 1].parse().ok();
                        i += 2;
                    }
                    "--max-cpu-s" if i + 1 < rest.len() => {
                        max_cpu_s = rest[i + 1].parse().ok();
                        i += 2;
                    }
                    other => {
                        prompt_parts.push(other.to_string());
                        i += 1;
                    }
                }
            }
            if prompt_parts.is_empty() {
                eprintln!("usage: agent run [--max-steps N] [--max-mem-mb M] [--max-cpu-s S] <prompt>");
                return 1;
            }
            if max_mem_mb.is_some() || max_cpu_s.is_some() {
                if let Err(e) = sys::apply_rlimits(
                    max_mem_mb.map(|m| m * 1024 * 1024),
                    max_cpu_s,
                    Some(256),
                ) {
                    eprintln!("warning: rlimit failed: {}", e);
                }
            }
            let cfg = LlmConfig::from_env();
            let prompt = prompt_parts.join(" ");
            match run_loop(cfg, &prompt, &workdir, max_steps, true) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("agent error: {}", e);
                    1
                }
            }
        }
        "serve" => {
            let bind = rest.first().map(|s| s.as_str()).unwrap_or("0.0.0.0:8080");
            match server::serve(bind, &workdir) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("agent serve error: {}", e);
                    1
                }
            }
        }
        _ => {
            println!("AgentOS AI Agent Runtime");
            println!("Usage:");
            println!("  agent status                      Show OS footprint, network, and LLM config");
            println!("  agent bench                       Measure boot, memory, syscall, and exec latency");
            println!("  agent demo                        Run offline self-test of the ReAct tool loop");
            println!("  agent run [opts] <prompt>         Run autonomous agent loop against LLM API");
            println!("    --max-steps N                   Max reasoning/tool steps (default 10)");
            println!("    --max-mem-mb M                  Optional RLIMIT_AS memory cap");
            println!("    --max-cpu-s S                   Optional RLIMIT_CPU cap");
            println!("  agent serve [addr:port]           Start HTTP/JSON microVM control daemon");
            println!("Env vars: AGENT_PROVIDER (openai|anthropic|mock), AGENT_API_URL, AGENT_API_KEY, AGENT_MODEL");
            0
        }
    }
}
