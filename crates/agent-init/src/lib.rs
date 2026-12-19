use std::env;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use agent_common::{net, sys};
use agent_runtime;
use agent_shell;

static TRACKED_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static TRACKED_CHILD_STATUS: AtomicI32 = AtomicI32::new(0);
static TRACKED_CHILD_DONE: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigchld(_sig: libc::c_int) {
    let tracked = TRACKED_CHILD_PID.load(Ordering::Acquire);
    unsafe {
        let mut status = 0i32;
        loop {
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
            if pid <= 0 {
                break;
            }
            if tracked > 0 && pid == tracked {
                TRACKED_CHILD_STATUS.store(status, Ordering::Release);
                TRACKED_CHILD_DONE.store(true, Ordering::Release);
            }
        }
    }
}

fn decode_wait_status(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

/// Run a task in a forked child with default signal handlers (especially SIGCHLD = SIG_DFL)
/// so its own subprocess `waitpid` calls never race with PID 1's orphan reaper.
fn run_supervised<F: FnOnce() -> i32>(f: F) -> Result<i32, ()> {
    // Block SIGCHLD around fork + TRACKED_CHILD_PID setup to avoid reaping before tracking.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut old_set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, &set, &mut old_set);
    }

    TRACKED_CHILD_DONE.store(false, Ordering::Release);
    TRACKED_CHILD_STATUS.store(0, Ordering::Release);
    TRACKED_CHILD_PID.store(0, Ordering::Release);

    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            libc::setsid();
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            libc::sigprocmask(libc::SIG_SETMASK, &old_set, std::ptr::null_mut());
        }
        let code = f();
        unsafe { libc::_exit(code) };
    } else if pid > 0 {
        TRACKED_CHILD_PID.store(pid, Ordering::Release);
        unsafe {
            libc::sigprocmask(libc::SIG_SETMASK, &old_set, std::ptr::null_mut());
        }
        let status = loop {
            if TRACKED_CHILD_DONE.load(Ordering::Acquire) {
                break TRACKED_CHILD_STATUS.load(Ordering::Acquire);
            }
            let mut st = 0i32;
            let waited = unsafe { libc::waitpid(pid, &mut st, 0) };
            if waited == pid {
                break st;
            }
            if waited < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                // Reaped by handle_sigchld; loop checks TRACKED_CHILD_DONE.
                if err.raw_os_error() == Some(libc::ECHILD) {
                    if TRACKED_CHILD_DONE.load(Ordering::Acquire) {
                        break TRACKED_CHILD_STATUS.load(Ordering::Acquire);
                    }
                    break 0;
                }
                break 0;
            }
        };
        TRACKED_CHILD_PID.store(0, Ordering::Release);
        TRACKED_CHILD_DONE.store(false, Ordering::Release);
        Ok(decode_wait_status(status))
    } else {
        unsafe {
            libc::sigprocmask(libc::SIG_SETMASK, &old_set, std::ptr::null_mut());
        }
        Err(())
    }
}

extern "C" fn handle_shutdown(_sig: libc::c_int) {
    sys::poweroff();
}

fn setup_signals() {
    unsafe {
        libc::signal(libc::SIGCHLD, handle_sigchld as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_shutdown as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
}

fn mount_virtual_filesystems() {
    let flags_nodev_noexec_nosuid =
        (libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID) as libc::c_ulong;
    let _ = sys::mount_fs("proc", "/proc", "proc", flags_nodev_noexec_nosuid, None);
    let _ = sys::mount_fs("sysfs", "/sys", "sysfs", flags_nodev_noexec_nosuid, None);
    let _ = sys::mount_fs("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID as libc::c_ulong, None);
    let _ = sys::mount_fs(
        "devpts",
        "/dev/pts",
        "devpts",
        (libc::MS_NOSUID | libc::MS_NOEXEC) as libc::c_ulong,
        Some("gid=5,mode=620"),
    );
    let _ = sys::mount_fs("tmpfs", "/tmp", "tmpfs", libc::MS_NOSUID as libc::c_ulong, Some("mode=1777"));
    let _ = sys::mount_fs("tmpfs", "/run", "tmpfs", flags_nodev_noexec_nosuid, Some("mode=0755"));

    // Mount persistent workspace disk if attached via virtio-blk (/dev/vda).
    let _ = fs::create_dir_all("/workspace");
    if Path::new("/dev/vda").exists() {
        let _ = sys::mount_fs("/dev/vda", "/workspace", "ext4", 0, None);
    }
    let _ = fs::create_dir_all("/root");
    let _ = fs::create_dir_all("/var/log");
    let _ = fs::create_dir_all("/etc");
}

fn write_if_missing(path: &str, content: &str) {
    if !Path::new(path).exists() {
        let _ = fs::write(path, content);
    }
}

fn setup_base_etc(dns_servers: &[Ipv4Addr]) {
    write_if_missing("/etc/passwd", "root:x:0:0:root:/root:/bin/sh\n");
    write_if_missing("/etc/group", "root:x:0:\n");
    write_if_missing("/etc/hosts", "127.0.0.1 localhost agentos\n::1 localhost\n");
    let mut resolv = String::new();
    for d in dns_servers {
        resolv.push_str(&format!("nameserver {}\n", d));
    }
    if resolv.is_empty() {
        resolv.push_str("nameserver 10.0.2.3\nnameserver 1.1.1.1\n");
    }
    let _ = fs::write("/etc/resolv.conf", resolv);
}

fn parse_cidr(cidr: &str) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let (ip_s, pfx_s) = cidr.split_once('/')?;
    let ip: Ipv4Addr = ip_s.parse().ok()?;
    let pfx: u8 = pfx_s.parse().ok()?;
    Some((ip, sys::prefix_to_netmask(pfx)))
}

fn setup_network(cmdline: &std::collections::BTreeMap<String, String>) -> (String, Vec<Ipv4Addr>) {
    let _ = sys::configure_ipv4(
        "lo",
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(255, 0, 0, 0),
        None,
    );

    if !sys::iface_exists("eth0") {
        return ("lo only".to_string(), vec![]);
    }

    // Opt-in DHCP for DHCP-managed networks (adds ~50-200ms). Default is instant static QEMU SLIRP config.
    if cmdline.get("agentos.dhcp").map(|s| s.as_str()) == Some("1") {
        if let Ok(lease) = net::dhcp_acquire("eth0", Duration::from_secs(3)) {
            if sys::configure_ipv4("eth0", lease.ip, lease.netmask, lease.gateway).is_ok() {
                let dns = if lease.dns.is_empty() {
                    vec![Ipv4Addr::new(1, 1, 1, 1)]
                } else {
                    lease.dns
                };
                return (format!("eth0 {} (dhcp)", lease.ip), dns);
            }
        }
    }

    let (ip, mask) = cmdline
        .get("agentos.ip")
        .and_then(|s| parse_cidr(s))
        .unwrap_or((Ipv4Addr::new(10, 0, 2, 15), Ipv4Addr::new(255, 255, 255, 0)));
    let gw = cmdline
        .get("agentos.gw")
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .unwrap_or(Ipv4Addr::new(10, 0, 2, 2));
    let dns = cmdline
        .get("agentos.dns")
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .map(|d| vec![d])
        .unwrap_or_else(|| vec![Ipv4Addr::new(10, 0, 2, 3), Ipv4Addr::new(1, 1, 1, 1)]);

    match sys::configure_ipv4("eth0", ip, mask, Some(gw)) {
        Ok(()) => (format!("eth0 {} gw {}", ip, gw), dns),
        Err(e) => (format!("eth0 err ({})", e), dns),
    }
}

fn setup_env(cmdline: &std::collections::BTreeMap<String, String>) {
    env::set_var("PATH", "/bin:/sbin:/usr/bin:/usr/sbin:/workspace/bin");
    env::set_var("HOME", "/root");
    env::set_var("TERM", "xterm-256color");
    env::set_var("SHELL", "/bin/sh");
    env::set_var("AGENT_WORKDIR", "/workspace");

    // Forward agentos.* kernel cmdline params into runtime env vars.
    let mappings = [
        ("agentos.provider", "AGENT_PROVIDER"),
        ("agentos.api_url", "AGENT_API_URL"),
        ("agentos.api_key", "AGENT_API_KEY"),
        ("agentos.model", "AGENT_MODEL"),
        ("agentos.max_steps", "AGENT_MAX_STEPS"),
    ];
    for (k, v) in mappings {
        if let Some(val) = cmdline.get(k) {
            if !val.is_empty() {
                env::set_var(v, val);
            }
        }
    }
}

fn print_banner(boot_secs: f64, net_status: &str) {
    let mem = sys::read_meminfo();
    let rss = sys::read_self_rss_kib();
    let u = sys::uname_info();
    println!(
        "\x1b[1;36mAgentOS\x1b[0m v0.1.0 | Linux {} {} | {} CPU | boot \x1b[1;32m{:.0}ms\x1b[0m",
        u.release,
        u.machine,
        sys::num_cpus(),
        boot_secs * 1000.0
    );
    println!(
        "RAM: {} total, {} used, {} free | init RSS: {} | net: {}",
        sys::format_kib(mem.total_kib),
        sys::format_kib(mem.used_kib()),
        sys::format_kib(mem.available_kib),
        sys::format_kib(rss),
        net_status
    );
    println!("Type 'help' for shell commands, 'agent help' for AI runtime, 'poweroff' to exit.");
}

pub fn run_init() -> ! {
    mount_virtual_filesystems();
    let _ = sys::set_hostname("agentos");
    setup_signals();

    let cmdline = sys::read_cmdline_params();
    setup_env(&cmdline);

    let (net_status, dns) = setup_network(&cmdline);
    setup_base_etc(&dns);

    let _ = env::set_current_dir("/workspace");
    let (boot_secs, _) = sys::read_uptime();

    print_banner(boot_secs, &net_status);

    // Direct headless agent / command mode if kernel cmdline requests it.
    if let Some(cmd) = cmdline.get("agentos.cmd").cloned() {
        let code = run_supervised(|| {
            let mut st = agent_shell::ShellState::default();
            agent_shell::exec_line(&cmd, &mut st)
        })
        .unwrap_or_else(|()| {
            let mut st = agent_shell::ShellState::default();
            agent_shell::exec_line(&cmd, &mut st)
        });
        if cmdline.get("agentos.poweroff").map(|s| s.as_str()) == Some("1") {
            println!("agentos.cmd exited with code {}", code);
            sys::poweroff();
        }
    }

    if let Some(mode) = cmdline.get("agentos.mode") {
        if mode == "serve" {
            let bind = cmdline
                .get("agentos.bind")
                .cloned()
                .unwrap_or_else(|| "0.0.0.0:8080".to_string());
            let _ = run_supervised(|| agent_runtime::run_agent(&["serve".to_string(), bind]));
        }
    }

    // Supervise interactive shell so exiting drops back to a fresh shell instead of kernel panic.
    loop {
        if run_supervised(|| agent_shell::run_shell(&[])).is_ok() {
            println!("[init] shell exited, respawning (run 'poweroff' to shut down)...");
        } else {
            // Fallback: run directly in PID 1 if fork fails.
            let _ = agent_shell::run_shell(&[]);
        }
    }
}
