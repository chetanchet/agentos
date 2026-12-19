use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_common::sys;

pub struct ShellState {
    pub last_status: i32,
    pub exit_requested: bool,
    pub history: Vec<String>,
}

impl Default for ShellState {
    fn default() -> Self {
        Self {
            last_status: 0,
            exit_requested: false,
            history: Vec::new(),
        }
    }
}

/// Read one line directly from fd 0 without holding `io::stdin().lock()` or
/// buffering ahead in Rust's global `Stdin` BufReader across `fork()`.
fn read_line_fd0(out: &mut String) -> io::Result<usize> {
    out.clear();
    let mut buf = Vec::new();
    let mut byte = 0u8;
    loop {
        let n = unsafe { libc::read(libc::STDIN_FILENO, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        if n > 0 {
            buf.push(byte);
            if byte == b'\n' {
                break;
            }
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    let len = buf.len();
    out.push_str(&String::from_utf8_lossy(&buf));
    Ok(len)
}

pub fn run_shell(args: &[String]) -> i32 {
    let mut state = ShellState::default();

    // Non-interactive: sh -c "command"
    if args.len() >= 2 && args[0] == "-c" {
        let cmd = args[1..].join(" ");
        return exec_line(&cmd, &mut state);
    }

    // Script file execution
    if let Some(first) = args.first() {
        if !first.starts_with('-') {
            match fs::read_to_string(first) {
                Ok(content) => {
                    for line in content.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed.starts_with('#') {
                            continue;
                        }
                        state.last_status = exec_line(trimmed, &mut state);
                        if state.exit_requested {
                            break;
                        }
                    }
                    return state.last_status;
                }
                Err(e) => {
                    eprintln!("sh: {}: {}", first, e);
                    return 127;
                }
            }
        }
    }

    // Interactive REPL loop (unbuffered fd 0 read so forked children never inherit
    // a locked stdin mutex or pre-buffered bytes from the parent shell).
    let mut line = String::new();
    let host = sys::get_hostname();

    loop {
        let cwd = env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "/".to_string());
        let short_cwd = if cwd == "/" {
            "/".to_string()
        } else {
            cwd.clone()
        };
        print!("\x1b[1;32magentos\x1b[0m@{}\x1b[1;34m {}\x1b[0m # ", host, short_cwd);
        let _ = io::stdout().flush();

        match read_line_fd0(&mut line) {
            Ok(0) => {
                println!();
                break;
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                state.history.push(trimmed.to_string());
                state.last_status = exec_line(trimmed, &mut state);
                if state.exit_requested {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                println!();
                continue;
            }
            Err(e) => {
                eprintln!("sh: read error: {}", e);
                break;
            }
        }
    }
    state.last_status
}

/// Run a single command string in-process (used by both shell and agent runtime).
pub fn exec_line(line: &str, state: &mut ShellState) -> i32 {
    let segments = split_connectors(line);
    let mut status = state.last_status;
    let mut prev_op: Option<Connector> = None;

    for (op, seg) in segments {
        let should_run = match prev_op {
            None | Some(Connector::Seq) => true,
            Some(Connector::And) => status == 0,
            Some(Connector::Or) => status != 0,
        };
        prev_op = Some(op);
        if !should_run {
            continue;
        }
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        status = exec_pipeline(seg, state);
        state.last_status = status;
        if state.exit_requested {
            break;
        }
    }
    status
}

/// Run a command and capture its combined stdout/stderr (used by AI agent tools).
pub fn capture_command(cmd: &str, workdir: Option<&Path>, timeout: Duration) -> (i32, String, String) {
    let self_exe = env::current_exe().unwrap_or_else(|_| Path::new("/bin/sh").to_path_buf());
    let mut command = Command::new(self_exe);
    command.arg("-c").arg(cmd);
    // Invoke as "sh" via arg0 if possible.
    {
        use std::os::unix::process::CommandExt;
        command.arg0("sh");
    }
    if let Some(dir) = workdir {
        command.current_dir(dir);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return (127, String::new(), format!("spawn failed: {}", e)),
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let out_handle = std::thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut s);
        }
        String::from_utf8_lossy(&s).into_owned()
    });
    let err_handle = std::thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut s);
        }
        String::from_utf8_lossy(&s).into_owned()
    });

    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let out = out_handle.join().unwrap_or_default();
                    let mut err = err_handle.join().unwrap_or_default();
                    if !err.is_empty() {
                        err.push('\n');
                    }
                    err.push_str("command timed out");
                    return (124, out, err);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return (1, String::new(), format!("wait failed: {}", e));
            }
        }
    };

    let out = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    (status, out, err)
}

#[derive(Clone, Copy)]
enum Connector {
    Seq,
    And,
    Or,
}

fn split_connectors(input: &str) -> Vec<(Connector, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if escaped {
            cur.push(c);
            escaped = false;
            i += 1;
            continue;
        }
        if c == '\\' && !in_single {
            cur.push(c);
            escaped = true;
            i += 1;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            cur.push(c);
            i += 1;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            cur.push(c);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if c == ';' {
                out.push((Connector::Seq, std::mem::take(&mut cur)));
                i += 1;
                continue;
            }
            if c == '&' && i + 1 < chars.len() && chars[i + 1] == '&' {
                out.push((Connector::And, std::mem::take(&mut cur)));
                i += 2;
                continue;
            }
            if c == '|' && i + 1 < chars.len() && chars[i + 1] == '|' {
                out.push((Connector::Or, std::mem::take(&mut cur)));
                i += 2;
                continue;
            }
        }
        cur.push(c);
        i += 1;
    }
    if !cur.is_empty() {
        out.push((Connector::Seq, cur));
    }
    out
}

fn split_pipes(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for c in input.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' && !in_single {
            cur.push(c);
            escaped = true;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            cur.push(c);
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            cur.push(c);
            continue;
        }
        if c == '|' && !in_single && !in_double {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn tokenize(input: &str, last_status: i32) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            if i + 1 < chars.len() {
                cur.push(chars[i + 1]);
                in_token = true;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if c == '\'' && !in_double {
            in_single = true;
            in_token = true;
            i += 1;
            continue;
        }
        if c == '"' {
            in_double = !in_double;
            in_token = true;
            i += 1;
            continue;
        }
        if c == '$' {
            in_token = true;
            i += 1;
            if i < chars.len() && chars[i] == '?' {
                cur.push_str(&last_status.to_string());
                i += 1;
            } else if i < chars.len() && chars[i] == '$' {
                cur.push_str(&std::process::id().to_string());
                i += 1;
            } else if i < chars.len() && chars[i] == '{' {
                i += 1;
                let mut name = String::new();
                while i < chars.len() && chars[i] != '}' {
                    name.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == '}' {
                    i += 1;
                }
                if let Ok(v) = env::var(&name) {
                    cur.push_str(&v);
                }
            } else {
                let mut name = String::new();
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    name.push(chars[i]);
                    i += 1;
                }
                if name.is_empty() {
                    cur.push('$');
                } else if let Ok(v) = env::var(&name) {
                    cur.push_str(&v);
                }
            }
            continue;
        }
        if !in_double && c.is_ascii_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
            i += 1;
            continue;
        }
        // Separate standalone redirection operators when unquoted.
        if !in_double && (c == '>' || c == '<') {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
            if c == '>' && i + 1 < chars.len() && chars[i + 1] == '>' {
                tokens.push(">>".to_string());
                i += 2;
            } else {
                tokens.push(c.to_string());
                i += 1;
            }
            continue;
        }
        cur.push(c);
        in_token = true;
        i += 1;
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

struct ParsedCmd {
    args: Vec<String>,
    stdin_file: Option<String>,
    stdout_file: Option<(String, bool)>, // (path, append)
    stderr_to_stdout: bool,
    background: bool,
}

fn parse_cmd(raw: &str, last_status: i32) -> ParsedCmd {
    let toks = tokenize(raw, last_status);
    let mut args = Vec::new();
    let mut stdin_file = None;
    let mut stdout_file = None;
    let mut stderr_to_stdout = false;
    let mut background = false;

    let mut i = 0;
    while i < toks.len() {
        match toks[i].as_str() {
            ">" if i + 1 < toks.len() => {
                stdout_file = Some((toks[i + 1].clone(), false));
                i += 2;
            }
            ">>" if i + 1 < toks.len() => {
                stdout_file = Some((toks[i + 1].clone(), true));
                i += 2;
            }
            "<" if i + 1 < toks.len() => {
                stdin_file = Some(toks[i + 1].clone());
                i += 2;
            }
            "2>&1" => {
                stderr_to_stdout = true;
                i += 1;
            }
            "&" if i + 1 == toks.len() => {
                background = true;
                i += 1;
            }
            _ => {
                args.push(toks[i].clone());
                i += 1;
            }
        }
    }
    ParsedCmd {
        args,
        stdin_file,
        stdout_file,
        stderr_to_stdout,
        background,
    }
}

fn exec_pipeline(line: &str, state: &mut ShellState) -> i32 {
    let stages = split_pipes(line);
    if stages.len() == 1 {
        let cmd = parse_cmd(&stages[0], state.last_status);
        return exec_single(cmd, state);
    }

    // Pipeline execution via OS pipes.
    let mut prev_read_fd: Option<libc::c_int> = None;
    let mut pids = Vec::new();
    let last_idx = stages.len() - 1;

    for (idx, stage_str) in stages.iter().enumerate() {
        let cmd = parse_cmd(stage_str, state.last_status);
        if cmd.args.is_empty() {
            continue;
        }
        let is_last = idx == last_idx;
        let mut pipe_fds = [0i32; 2];
        if !is_last {
            if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
                eprintln!("sh: pipe failed");
                return 1;
            }
        }

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            eprintln!("sh: fork failed");
            return 1;
        }
        if pid == 0 {
            if let Some(rfd) = prev_read_fd {
                unsafe {
                    libc::dup2(rfd, libc::STDIN_FILENO);
                    libc::close(rfd);
                }
            }
            if !is_last {
                unsafe {
                    libc::close(pipe_fds[0]);
                    libc::dup2(pipe_fds[1], libc::STDOUT_FILENO);
                    libc::close(pipe_fds[1]);
                }
            }
            let code = exec_single(cmd, &mut ShellState::default());
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            unsafe { libc::_exit(code) };
        }

        if let Some(rfd) = prev_read_fd {
            unsafe { libc::close(rfd) };
        }
        if !is_last {
            unsafe { libc::close(pipe_fds[1]) };
            prev_read_fd = Some(pipe_fds[0]);
        } else {
            prev_read_fd = None;
        }
        pids.push(pid);
    }

    let mut last_code = 0;
    for pid in pids {
        let mut status = 0i32;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        if libc::WIFEXITED(status) {
            last_code = libc::WEXITSTATUS(status);
        } else if libc::WIFSIGNALED(status) {
            last_code = 128 + libc::WTERMSIG(status);
        }
    }
    last_code
}

fn open_redir_out(path: &str, append: bool) -> io::Result<File> {
    if append {
        OpenOptions::new().create(true).append(true).open(path)
    } else {
        OpenOptions::new().create(true).write(true).truncate(true).open(path)
    }
}

fn exec_single(cmd: ParsedCmd, state: &mut ShellState) -> i32 {
    if cmd.args.is_empty() {
        return 0;
    }

    // Inline variable assignment: FOO=bar (without command)
    if cmd.args.len() == 1 && is_assignment(&cmd.args[0]) {
        if let Some((k, v)) = cmd.args[0].split_once('=') {
            env::set_var(k, v);
            return 0;
        }
    }

    let name = cmd.args[0].as_str();
    let argv = &cmd.args[1..];

    // Shell state-mutating builtins run directly in current process.
    match name {
        "cd" => {
            let target = argv
                .first()
                .map(|s| s.as_str())
                .or_else(|| option_env!("HOME"))
                .unwrap_or("/root");
            let target = if target == "~" {
                env::var("HOME").unwrap_or_else(|_| "/root".to_string())
            } else {
                target.to_string()
            };
            return match env::set_current_dir(&target) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("cd: {}: {}", target, e);
                    1
                }
            };
        }
        "export" => {
            if argv.is_empty() {
                for (k, v) in env::vars() {
                    println!("{}={}", k, v);
                }
                return 0;
            }
            for item in argv {
                if let Some((k, v)) = item.split_once('=') {
                    env::set_var(k, v);
                }
            }
            return 0;
        }
        "unset" => {
            for k in argv {
                env::remove_var(k);
            }
            return 0;
        }
        "exit" => {
            state.exit_requested = true;
            return argv.first().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
        "history" => {
            for (i, h) in state.history.iter().enumerate() {
                println!("{:4}  {}", i + 1, h);
            }
            return 0;
        }
        "poweroff" => {
            println!("AgentOS shutting down...");
            sys::poweroff();
        }
        "reboot" => {
            println!("AgentOS rebooting...");
            sys::reboot();
        }
        "halt" => {
            println!("AgentOS halting...");
            sys::halt();
        }
        _ => {}
    }

    // Handle redirections cleanly via saved fds when running a builtin in-process.
    if is_builtin(name) && !cmd.background {
        let saved_in = cmd.stdin_file.as_ref().map(|_| unsafe { libc::dup(libc::STDIN_FILENO) });
        let saved_out = cmd.stdout_file.as_ref().map(|_| unsafe { libc::dup(libc::STDOUT_FILENO) });
        let saved_err = if cmd.stderr_to_stdout {
            Some(unsafe { libc::dup(libc::STDERR_FILENO) })
        } else {
            None
        };

        let mut redir_ok = true;
        if let Some(ref path) = cmd.stdin_file {
            match File::open(path) {
                Ok(f) => unsafe {
                    libc::dup2(f.as_raw_fd(), libc::STDIN_FILENO);
                },
                Err(e) => {
                    eprintln!("sh: {}: {}", path, e);
                    redir_ok = false;
                }
            }
        }
        if redir_ok {
            if let Some((ref path, append)) = cmd.stdout_file {
                match open_redir_out(path, append) {
                    Ok(f) => unsafe {
                        libc::dup2(f.as_raw_fd(), libc::STDOUT_FILENO);
                    },
                    Err(e) => {
                        eprintln!("sh: {}: {}", path, e);
                        redir_ok = false;
                    }
                }
            }
        }
        if redir_ok && cmd.stderr_to_stdout {
            unsafe {
                libc::dup2(libc::STDOUT_FILENO, libc::STDERR_FILENO);
            }
        }

        let code = if redir_ok {
            run_builtin(name, argv)
        } else {
            1
        };

        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        if let Some(fd) = saved_in {
            if fd >= 0 {
                unsafe {
                    libc::dup2(fd, libc::STDIN_FILENO);
                    libc::close(fd);
                }
            }
        }
        if let Some(fd) = saved_out {
            if fd >= 0 {
                unsafe {
                    libc::dup2(fd, libc::STDOUT_FILENO);
                    libc::close(fd);
                }
            }
        }
        if let Some(fd) = saved_err {
            if fd >= 0 {
                unsafe {
                    libc::dup2(fd, libc::STDERR_FILENO);
                    libc::close(fd);
                }
            }
        }
        return code;
    }

    // Spawn external program (or background builtin via fork).
    if is_builtin(name) && cmd.background {
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let code = run_builtin(name, argv);
            unsafe { libc::_exit(code) };
        }
        if pid > 0 {
            println!("[bg {}]", pid);
            return 0;
        }
        return 1;
    }

    let Some(path) = resolve_executable(name) else {
        eprintln!("sh: {}: command not found", name);
        return 127;
    };

    let mut command = Command::new(&path);
    command.args(argv);
    if let Some(ref p) = cmd.stdin_file {
        match File::open(p) {
            Ok(f) => {
                command.stdin(Stdio::from(f));
            }
            Err(e) => {
                eprintln!("sh: {}: {}", p, e);
                return 1;
            }
        }
    }
    if let Some((ref p, append)) = cmd.stdout_file {
        match open_redir_out(p, append) {
            Ok(f) => {
                if cmd.stderr_to_stdout {
                    if let Ok(f2) = f.try_clone() {
                        command.stderr(Stdio::from(f2));
                    }
                }
                command.stdout(Stdio::from(f));
            }
            Err(e) => {
                eprintln!("sh: {}: {}", p, e);
                return 1;
            }
        }
    } else if cmd.stderr_to_stdout {
        let dup_out = unsafe { libc::dup(libc::STDOUT_FILENO) };
        if dup_out >= 0 {
            command.stderr(unsafe { Stdio::from_raw_fd(dup_out) });
        }
    }

    match command.spawn() {
        Ok(mut child) => {
            if cmd.background {
                println!("[bg {}]", child.id());
                0
            } else {
                match child.wait() {
                    Ok(st) => st.code().unwrap_or(1),
                    Err(e) => {
                        eprintln!("sh: wait failed: {}", e);
                        1
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("sh: {}: {}", name, e);
            126
        }
    }
}

fn is_assignment(tok: &str) -> bool {
    if let Some((k, _)) = tok.split_once('=') {
        !k.is_empty()
            && k.chars().enumerate().all(|(i, c)| {
                if i == 0 {
                    c.is_ascii_alphabetic() || c == '_'
                } else {
                    c.is_ascii_alphanumeric() || c == '_'
                }
            })
    } else {
        false
    }
}

fn resolve_executable(name: &str) -> Option<String> {
    if name.contains('/') {
        let p = Path::new(name);
        if p.exists() {
            return Some(name.to_string());
        }
        return None;
    }
    let path_var = env::var("PATH").unwrap_or_else(|_| "/bin:/sbin:/usr/bin:/usr/sbin".to_string());
    for dir in path_var.split(':') {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate.display().to_string());
        }
    }
    None
}

pub fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "echo"
            | "pwd"
            | "env"
            | "cat"
            | "ls"
            | "mkdir"
            | "rm"
            | "cp"
            | "mv"
            | "touch"
            | "stat"
            | "head"
            | "tail"
            | "wc"
            | "grep"
            | "find"
            | "tee"
            | "chmod"
            | "ps"
            | "free"
            | "df"
            | "uname"
            | "uptime"
            | "id"
            | "hostname"
            | "date"
            | "ip"
            | "dmesg"
            | "clear"
            | "sleep"
            | "kill"
            | "which"
            | "true"
            | "false"
            | "fetch"
            | "sync"
            | "help"
    )
}

pub fn run_builtin(name: &str, args: &[String]) -> i32 {
    match name {
        "true" => 0,
        "false" => 1,
        "sync" => {
            sys::sync_fs();
            0
        }
        "pwd" => {
            match env::current_dir() {
                Ok(p) => {
                    println!("{}", p.display());
                    0
                }
                Err(e) => {
                    eprintln!("pwd: {}", e);
                    1
                }
            }
        }
        "echo" => {
            let mut newline = true;
            let mut start = 0;
            if args.first().map(|s| s.as_str()) == Some("-n") {
                newline = false;
                start = 1;
            }
            let text = args[start..].join(" ");
            if newline {
                println!("{}", text);
            } else {
                print!("{}", text);
                let _ = io::stdout().flush();
            }
            0
        }
        "env" => {
            let mut vars: Vec<(String, String)> = env::vars().collect();
            vars.sort_by(|a, b| a.0.cmp(&b.0));
            for (k, v) in vars {
                println!("{}={}", k, v);
            }
            0
        }
        "cat" => builtin_cat(args),
        "ls" => builtin_ls(args),
        "mkdir" => {
            let mut rc = 0;
            for a in args {
                if a == "-p" {
                    continue;
                }
                if let Err(e) = fs::create_dir_all(a) {
                    eprintln!("mkdir: {}: {}", a, e);
                    rc = 1;
                }
            }
            rc
        }
        "rm" => {
            let recursive = args.iter().any(|a| a == "-r" || a == "-rf" || a == "-fr");
            let force = args.iter().any(|a| a == "-f" || a == "-rf" || a == "-fr");
            let mut rc = 0;
            for a in args.iter().filter(|a| !a.starts_with('-')) {
                let p = Path::new(a);
                let res = if p.is_dir() && recursive {
                    fs::remove_dir_all(p)
                } else if p.is_dir() {
                    fs::remove_dir(p)
                } else {
                    fs::remove_file(p)
                };
                if let Err(e) = res {
                    if !force {
                        eprintln!("rm: {}: {}", a, e);
                        rc = 1;
                    }
                }
            }
            rc
        }
        "cp" => {
            let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
            if targets.len() < 2 {
                eprintln!("usage: cp <src> <dst>");
                return 1;
            }
            match fs::copy(targets[0], targets[1]) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("cp: {}", e);
                    1
                }
            }
        }
        "mv" => {
            if args.len() < 2 {
                eprintln!("usage: mv <src> <dst>");
                return 1;
            }
            match fs::rename(&args[0], &args[1]) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("mv: {}", e);
                    1
                }
            }
        }
        "touch" => {
            let mut rc = 0;
            for a in args {
                if let Err(e) = OpenOptions::new().create(true).write(true).open(a) {
                    eprintln!("touch: {}: {}", a, e);
                    rc = 1;
                }
            }
            rc
        }
        "stat" => {
            let mut rc = 0;
            for a in args {
                match fs::symlink_metadata(a) {
                    Ok(m) => {
                        let kind = if m.is_dir() {
                            "dir"
                        } else if m.is_symlink() {
                            "symlink"
                        } else {
                            "file"
                        };
                        println!(
                            "{}: {} {} bytes mode {:o}",
                            a,
                            kind,
                            m.len(),
                            m.permissions().mode() & 0o7777
                        );
                    }
                    Err(e) => {
                        eprintln!("stat: {}: {}", a, e);
                        rc = 1;
                    }
                }
            }
            rc
        }
        "head" => builtin_head_tail(args, true),
        "tail" => builtin_head_tail(args, false),
        "wc" => builtin_wc(args),
        "grep" => builtin_grep(args),
        "find" => builtin_find(args),
        "tee" => builtin_tee(args),
        "chmod" => {
            if args.len() < 2 {
                eprintln!("usage: chmod <octal> <path>");
                return 1;
            }
            let Ok(mode) = u32::from_str_radix(&args[0], 8) else {
                eprintln!("chmod: invalid mode '{}'", args[0]);
                return 1;
            };
            match sys::set_mode(Path::new(&args[1]), mode) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("chmod: {}", e);
                    1
                }
            }
        }
        "ps" => {
            println!("{:>5} {:>1} {:>10} {}", "PID", "S", "RSS", "CMD");
            for p in sys::list_processes() {
                println!(
                    "{:>5} {:>1} {:>10} {}",
                    p.pid,
                    p.state,
                    sys::format_kib(p.rss_kib),
                    p.cmdline
                );
            }
            0
        }
        "free" => {
            let m = sys::read_meminfo();
            println!(
                "{:<10} {:>10} {:>10} {:>10} {:>10}",
                "", "total", "used", "free", "available"
            );
            println!(
                "{:<10} {:>10} {:>10} {:>10} {:>10}",
                "Mem:",
                sys::format_kib(m.total_kib),
                sys::format_kib(m.used_kib()),
                sys::format_kib(m.free_kib),
                sys::format_kib(m.available_kib),
            );
            println!(
                "{:<10} {:>10} {:>10} {:>10}",
                "Cache/Slab",
                sys::format_kib(m.buffers_kib + m.cached_kib),
                sys::format_kib(m.slab_kib),
                "",
            );
            0
        }
        "df" => builtin_df(),
        "uname" => {
            let u = sys::uname_info();
            if args.iter().any(|a| a == "-a") {
                println!(
                    "{} {} {} {} {}",
                    u.sysname, u.nodename, u.release, u.version, u.machine
                );
            } else if args.iter().any(|a| a == "-r") {
                println!("{}", u.release);
            } else if args.iter().any(|a| a == "-m") {
                println!("{}", u.machine);
            } else {
                println!("{}", u.sysname);
            }
            0
        }
        "uptime" => {
            let (up, idle) = sys::read_uptime();
            println!("up {:.2}s (idle {:.2}s, {} cpus)", up, idle, sys::num_cpus());
            0
        }
        "id" => {
            let uid = unsafe { libc::getuid() };
            let gid = unsafe { libc::getgid() };
            println!("uid={}({}) gid={}({})", uid, if uid == 0 { "root" } else { "agent" }, gid, if gid == 0 { "root" } else { "agent" });
            0
        }
        "hostname" => {
            if let Some(name) = args.first() {
                if let Err(e) = sys::set_hostname(name) {
                    eprintln!("hostname: {}", e);
                    return 1;
                }
            } else {
                println!("{}", sys::get_hostname());
            }
            0
        }
        "date" => {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            println!("{}", format_unix_utc(secs));
            0
        }
        "ip" => {
            for (name, ip, oper) in sys::list_net_ifaces() {
                let ip_s = ip.map_or_else(|| "none".to_string(), |i| i.to_string());
                println!("{:<8} state={:<8} ip={}", name, oper, ip_s);
            }
            0
        }
        "dmesg" => match sys::read_kmsg() {
            Ok(s) => {
                print!("{}", s);
                0
            }
            Err(e) => {
                eprintln!("dmesg: {}", e);
                1
            }
        },
        "clear" => {
            print!("\x1b[2J\x1b[H");
            let _ = io::stdout().flush();
            0
        }
        "sleep" => {
            let secs: f64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1.0);
            std::thread::sleep(Duration::from_secs_f64(secs.max(0.0)));
            0
        }
        "kill" => {
            if args.is_empty() {
                eprintln!("usage: kill [-SIG] <pid>");
                return 1;
            }
            let (sig, pid_str) = if args[0].starts_with('-') && args.len() >= 2 {
                let s = args[0][1..].parse::<i32>().unwrap_or(libc::SIGTERM);
                (s, args[1].as_str())
            } else {
                (libc::SIGTERM, args[0].as_str())
            };
            let Ok(pid) = pid_str.parse::<i32>() else {
                eprintln!("kill: invalid pid");
                return 1;
            };
            if unsafe { libc::kill(pid, sig) } == 0 {
                0
            } else {
                eprintln!("kill: {}", io::Error::last_os_error());
                1
            }
        }
        "which" => {
            let mut rc = 0;
            for a in args {
                if is_builtin(a) {
                    println!("builtin:{}", a);
                } else if let Some(p) = resolve_executable(a) {
                    println!("{}", p);
                } else {
                    rc = 1;
                }
            }
            rc
        }
        "fetch" => {
            let Some(url) = args.first() else {
                eprintln!("usage: fetch <http(s)://url>");
                return 1;
            };
            match agent_common::net::http_request("GET", url, &[], None, Duration::from_secs(15)) {
                Ok(resp) => {
                    print!("{}", resp.body_string());
                    if (200..300).contains(&resp.status) {
                        0
                    } else {
                        eprintln!("\nHTTP {}", resp.status);
                        1
                    }
                }
                Err(e) => {
                    eprintln!("fetch: {}", e);
                    1
                }
            }
        }
        "help" => {
            println!("AgentOS Pure-Rust Shell (ash)");
            println!("OS:      agent [run|serve|status|bench|demo|help], poweroff, reboot, halt");
            println!("System:  ps, free, df, uname, uptime, id, hostname, date, ip, dmesg, kill, sync");
            println!("Files:   ls, cat, mkdir, rm, cp, mv, touch, stat, head, tail, wc, grep, find, tee, chmod");
            println!("Shell:   cd, pwd, echo, env, export, unset, which, sleep, clear, history, exit, fetch");
            println!("Syntax:  pipes (|), redir (<, >, >>, 2>&1), chains (&&, ||, ;), $VAR, bg (&)");
            0
        }
        _ => {
            eprintln!("sh: unknown builtin {}", name);
            127
        }
    }
}

fn builtin_cat(args: &[String]) -> i32 {
    if args.is_empty() {
        let mut stdin = io::stdin().lock();
        let mut stdout = io::stdout().lock();
        return if io::copy(&mut stdin, &mut stdout).is_ok() { 0 } else { 1 };
    }
    let mut rc = 0;
    for path in args {
        match File::open(path) {
            Ok(mut f) => {
                let mut stdout = io::stdout().lock();
                if let Err(e) = io::copy(&mut f, &mut stdout) {
                    eprintln!("cat: {}: {}", path, e);
                    rc = 1;
                }
            }
            Err(e) => {
                eprintln!("cat: {}: {}", path, e);
                rc = 1;
            }
        }
    }
    rc
}

fn builtin_ls(args: &[String]) -> i32 {
    let mut long = false;
    let mut all = false;
    let mut paths = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for ch in a[1..].chars() {
                match ch {
                    'l' => long = true,
                    'a' => all = true,
                    _ => {}
                }
            }
        } else {
            paths.push(a.as_str());
        }
    }
    if paths.is_empty() {
        paths.push(".");
    }
    let mut rc = 0;
    for p in paths {
        let path = Path::new(p);
        if path.is_file() {
            println!("{}", p);
            continue;
        }
        let Ok(rd) = fs::read_dir(path) else {
            eprintln!("ls: cannot access '{}'", p);
            rc = 1;
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !all && name.starts_with('.') {
                continue;
            }
            if long {
                let meta = fs::symlink_metadata(entry.path()).ok();
                let (kind, mode, size) = match meta {
                    Some(m) => {
                        let k = if m.is_dir() {
                            'd'
                        } else if m.is_symlink() {
                            'l'
                        } else {
                            '-'
                        };
                        (k, m.permissions().mode() & 0o777, m.len())
                    }
                    None => ('?', 0, 0),
                };
                println!("{}{:03o} {:>10} {}", kind, mode, size, name);
            } else {
                println!("{}", name);
            }
        }
    }
    rc
}

fn builtin_head_tail(args: &[String], is_head: bool) -> i32 {
    let mut n = 10usize;
    let mut file = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-n" && i + 1 < args.len() {
            n = args[i + 1].parse().unwrap_or(10);
            i += 2;
        } else {
            file = Some(args[i].as_str());
            i += 1;
        }
    }
    let content = match file {
        Some(p) => match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{}: {}", p, e);
                return 1;
            }
        },
        None => {
            let mut s = String::new();
            let _ = io::stdin().read_to_string(&mut s);
            s
        }
    };
    let lines: Vec<&str> = content.lines().collect();
    if is_head {
        for l in lines.iter().take(n) {
            println!("{}", l);
        }
    } else {
        let start = lines.len().saturating_sub(n);
        for l in &lines[start..] {
            println!("{}", l);
        }
    }
    0
}

fn builtin_wc(args: &[String]) -> i32 {
    let only_lines = args.iter().any(|a| a == "-l");
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let count = |text: &str| {
        let l = text.lines().count();
        let w = text.split_whitespace().count();
        let b = text.len();
        (l, w, b)
    };
    if files.is_empty() {
        let mut s = String::new();
        let _ = io::stdin().read_to_string(&mut s);
        let (l, w, b) = count(&s);
        if only_lines {
            println!("{}", l);
        } else {
            println!("{:6} {:6} {:6}", l, w, b);
        }
        return 0;
    }
    let mut rc = 0;
    for p in files {
        match fs::read_to_string(p) {
            Ok(s) => {
                let (l, w, b) = count(&s);
                if only_lines {
                    println!("{} {}", l, p);
                } else {
                    println!("{:6} {:6} {:6} {}", l, w, b, p);
                }
            }
            Err(e) => {
                eprintln!("wc: {}: {}", p, e);
                rc = 1;
            }
        }
    }
    rc
}

fn builtin_grep(args: &[String]) -> i32 {
    let ignore_case = args.iter().any(|a| a == "-i");
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if positional.is_empty() {
        eprintln!("usage: grep [-i] <pattern> [file]");
        return 2;
    }
    let pat = if ignore_case {
        positional[0].to_ascii_lowercase()
    } else {
        positional[0].clone()
    };
    let mut matched = false;
    let mut scan = |text: &str, prefix: Option<&str>| {
        for line in text.lines() {
            let hit = if ignore_case {
                line.to_ascii_lowercase().contains(&pat)
            } else {
                line.contains(&pat)
            };
            if hit {
                matched = true;
                if let Some(p) = prefix {
                    println!("{}:{}", p, line);
                } else {
                    println!("{}", line);
                }
            }
        }
    };
    if positional.len() == 1 {
        let mut s = String::new();
        let _ = io::stdin().read_to_string(&mut s);
        scan(&s, None);
    } else {
        let show_name = positional.len() > 2;
        for f in &positional[1..] {
            if let Ok(s) = fs::read_to_string(f) {
                scan(&s, if show_name { Some(f.as_str()) } else { None });
            }
        }
    }
    if matched { 0 } else { 1 }
}

fn builtin_find(args: &[String]) -> i32 {
    let root = args.first().map(|s| s.as_str()).unwrap_or(".");
    let mut name_filter: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-name" && i + 1 < args.len() {
            name_filter = Some(args[i + 1].as_str());
            i += 2;
        } else {
            i += 1;
        }
    }
    fn walk(dir: &Path, filter: Option<&str>) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                let fname = e.file_name().to_string_lossy().into_owned();
                let show = match filter {
                    None => true,
                    Some(pat) => simple_match(pat, &fname),
                };
                if show {
                    println!("{}", p.display());
                }
                if p.is_dir() && !p.is_symlink() {
                    walk(&p, filter);
                }
            }
        }
    }
    walk(Path::new(root), name_filter);
    0
}

fn simple_match(pat: &str, text: &str) -> bool {
    if let Some((pre, suf)) = pat.split_once('*') {
        text.starts_with(pre) && text.ends_with(suf) && text.len() >= pre.len() + suf.len()
    } else {
        pat == text
    }
}

fn builtin_tee(args: &[String]) -> i32 {
    let append = args.iter().any(|a| a == "-a");
    let files: Vec<File> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .filter_map(|p| open_redir_out(p, append).ok())
        .collect();
    let mut buf = [0u8; 4096];
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut files = files;
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = stdout.write_all(&buf[..n]);
                for f in &mut files {
                    let _ = f.write_all(&buf[..n]);
                }
            }
            Err(_) => return 1,
        }
    }
    0
}

fn builtin_df() -> i32 {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        eprintln!("df: cannot read /proc/mounts");
        return 1;
    };
    println!("{:<18} {:>10} {:>10} {:>10} {}", "Filesystem", "Size", "Used", "Avail", "Mounted");
    let mut seen = BTreeMap::new();
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let (Some(dev), Some(target), Some(_fstype)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if seen.contains_key(target) {
            continue;
        }
        seen.insert(target.to_string(), ());
        let Ok(c_tgt) = std::ffi::CString::new(Path::new(target).as_os_str().as_bytes()) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_tgt.as_ptr(), &mut st) } != 0 {
            continue;
        }
        let total = st.f_blocks.saturating_mul(st.f_frsize);
        if total == 0 {
            continue;
        }
        let avail = st.f_bavail.saturating_mul(st.f_frsize);
        let used = total.saturating_sub(st.f_bfree.saturating_mul(st.f_frsize));
        println!(
            "{:<18} {:>10} {:>10} {:>10} {}",
            dev,
            sys::format_bytes(total),
            sys::format_bytes(used),
            sys::format_bytes(avail),
            target
        );
    }
    0
}

fn format_unix_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let sod = secs % 86_400;
    let h = sod / 3_600;
    let m = (sod % 3_600) / 60;
    let s = sod % 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm)
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", yr, mo, d, h, m, s)
}
