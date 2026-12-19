use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub fn mount_fs(
    source: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let _ = fs::create_dir_all(target);
    let c_src = CString::new(source).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let c_tgt = CString::new(target).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let c_fst = CString::new(fstype).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let c_data = match data {
        Some(d) => Some(CString::new(d).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?),
        None => None,
    };
    let data_ptr = c_data
        .as_ref()
        .map_or(std::ptr::null(), |s| s.as_ptr() as *const libc::c_void);
    let ret = unsafe { libc::mount(c_src.as_ptr(), c_tgt.as_ptr(), c_fst.as_ptr(), flags, data_ptr) };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn set_hostname(name: &str) -> io::Result<()> {
    let ret = unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn get_hostname() -> String {
    let mut buf = [0u8; 256];
    let ret = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if ret != 0 {
        return "agentos".to_string();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

pub fn sync_fs() {
    unsafe { libc::sync() };
}

pub fn poweroff() -> ! {
    sync_fs();
    unsafe { libc::reboot(libc::RB_POWER_OFF) };
    std::process::exit(0);
}

pub fn reboot() -> ! {
    sync_fs();
    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    std::process::exit(0);
}

pub fn halt() -> ! {
    sync_fs();
    unsafe { libc::reboot(libc::RB_HALT_SYSTEM) };
    std::process::exit(0);
}

pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let ret = unsafe { libc::chmod(c_path.as_ptr(), mode as libc::mode_t) };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// ---------- Linux network ioctl helpers ----------

const IFNAMSIZ: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
struct IfReqAddr {
    ifr_name: [u8; IFNAMSIZ],
    ifr_addr: libc::sockaddr_in,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IfReqFlags {
    ifr_name: [u8; IFNAMSIZ],
    ifr_flags: libc::c_short,
    _pad: [u8; 22],
}

#[repr(C)]
struct RtEntry {
    rt_pad1: libc::c_ulong,
    rt_dst: libc::sockaddr_in,
    rt_gateway: libc::sockaddr_in,
    rt_genmask: libc::sockaddr_in,
    rt_flags: libc::c_ushort,
    rt_pad2: libc::c_short,
    rt_pad3: libc::c_ulong,
    rt_pad4: *mut libc::c_void,
    rt_metric: libc::c_short,
    rt_dev: *mut libc::c_char,
    rt_mtu: libc::c_ulong,
    rt_window: libc::c_ulong,
    rt_irtt: libc::c_ushort,
}

const RTF_UP: libc::c_ushort = 0x0001;
const RTF_GATEWAY: libc::c_ushort = 0x0002;

fn iface_name_bytes(iface: &str) -> io::Result<[u8; IFNAMSIZ]> {
    let mut name = [0u8; IFNAMSIZ];
    let bytes = iface.as_bytes();
    if bytes.is_empty() || bytes.len() >= IFNAMSIZ {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    name[..bytes.len()].copy_from_slice(bytes);
    Ok(name)
}

fn sockaddr_ipv4(ip: Ipv4Addr) -> libc::sockaddr_in {
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    };
    sa
}

fn dgram_socket() -> io::Result<libc::c_int> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

pub fn iface_set_up(iface: &str) -> io::Result<()> {
    let fd = dgram_socket()?;
    let res = (|| {
        let mut req = IfReqFlags {
            ifr_name: iface_name_bytes(iface)?,
            ifr_flags: 0,
            _pad: [0; 22],
        };
        if unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        req.ifr_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        if unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    res
}

pub fn configure_ipv4(
    iface: &str,
    ip: Ipv4Addr,
    netmask: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
) -> io::Result<()> {
    let fd = dgram_socket()?;
    let res = (|| {
        let name = iface_name_bytes(iface)?;

        let addr_req = IfReqAddr {
            ifr_name: name,
            ifr_addr: sockaddr_ipv4(ip),
        };
        if unsafe { libc::ioctl(fd, libc::SIOCSIFADDR as _, &addr_req) } < 0 {
            return Err(io::Error::last_os_error());
        }

        let mask_req = IfReqAddr {
            ifr_name: name,
            ifr_addr: sockaddr_ipv4(netmask),
        };
        if unsafe { libc::ioctl(fd, libc::SIOCSIFNETMASK as _, &mask_req) } < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut flags_req = IfReqFlags {
            ifr_name: name,
            ifr_flags: 0,
            _pad: [0; 22],
        };
        if unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut flags_req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        flags_req.ifr_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        if unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &flags_req) } < 0 {
            return Err(io::Error::last_os_error());
        }

        if let Some(gw) = gateway {
            let mut dev = CString::new(iface).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            let route = RtEntry {
                rt_pad1: 0,
                rt_dst: sockaddr_ipv4(Ipv4Addr::UNSPECIFIED),
                rt_gateway: sockaddr_ipv4(gw),
                rt_genmask: sockaddr_ipv4(Ipv4Addr::UNSPECIFIED),
                rt_flags: RTF_UP | RTF_GATEWAY,
                rt_pad2: 0,
                rt_pad3: 0,
                rt_pad4: std::ptr::null_mut(),
                rt_metric: 0,
                rt_dev: dev.as_ptr() as *mut libc::c_char,
                rt_mtu: 0,
                rt_window: 0,
                rt_irtt: 0,
            };
            let _ = &mut dev;
            if unsafe { libc::ioctl(fd, libc::SIOCADDRT as _, &route) } < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    res
}

pub fn iface_ipv4(iface: &str) -> Option<Ipv4Addr> {
    let fd = dgram_socket().ok()?;
    let mut req = IfReqAddr {
        ifr_name: iface_name_bytes(iface).ok()?,
        ifr_addr: unsafe { std::mem::zeroed() },
    };
    let ret = unsafe { libc::ioctl(fd, libc::SIOCGIFADDR as _, &mut req) };
    unsafe { libc::close(fd) };
    if ret < 0 {
        return None;
    }
    Some(Ipv4Addr::from(req.ifr_addr.sin_addr.s_addr.to_ne_bytes()))
}

pub fn iface_exists(iface: &str) -> bool {
    Path::new(&format!("/sys/class/net/{}", iface)).exists()
}

pub fn list_net_ifaces() -> Vec<(String, Option<Ipv4Addr>, String)> {
    let mut out = Vec::new();
    let Ok(text) = fs::read_to_string("/proc/net/dev") else {
        return out;
    };
    for line in text.lines().skip(2) {
        if let Some((name_part, _)) = line.split_once(':') {
            let name = name_part.trim().to_string();
            let ip = iface_ipv4(&name);
            let oper = fs::read_to_string(format!("/sys/class/net/{}/operstate", name))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            out.push((name, ip, oper));
        }
    }
    out
}

pub fn prefix_to_netmask(prefix: u8) -> Ipv4Addr {
    if prefix == 0 {
        Ipv4Addr::from(0u32)
    } else if prefix >= 32 {
        Ipv4Addr::from(u32::MAX)
    } else {
        Ipv4Addr::from(u32::MAX << (32 - prefix))
    }
}

// ---------- System telemetry ----------

#[derive(Debug, Clone, Default)]
pub struct MemInfo {
    pub total_kib: u64,
    pub free_kib: u64,
    pub available_kib: u64,
    pub buffers_kib: u64,
    pub cached_kib: u64,
    pub slab_kib: u64,
}

impl MemInfo {
    pub fn used_kib(&self) -> u64 {
        self.total_kib.saturating_sub(self.available_kib.max(self.free_kib))
    }
}

pub fn read_meminfo() -> MemInfo {
    let mut info = MemInfo::default();
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return info;
    };
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal:" => info.total_kib = val,
            "MemFree:" => info.free_kib = val,
            "MemAvailable:" => info.available_kib = val,
            "Buffers:" => info.buffers_kib = val,
            "Cached:" => info.cached_kib = val,
            "Slab:" => info.slab_kib = val,
            _ => {}
        }
    }
    if info.available_kib == 0 {
        info.available_kib = info.free_kib + info.buffers_kib + info.cached_kib;
    }
    info
}

pub fn read_uptime() -> (f64, f64) {
    let Ok(text) = fs::read_to_string("/proc/uptime") else {
        return (0.0, 0.0);
    };
    let mut parts = text.split_whitespace();
    let up = parts.next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    let idle = parts.next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    (up, idle)
}

pub fn read_self_rss_kib() -> u64 {
    let Ok(text) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: i32,
    pub state: char,
    pub rss_kib: u64,
    pub name: String,
    pub cmdline: String,
}

pub fn list_processes() -> Vec<ProcEntry> {
    let mut procs = Vec::new();
    let page_kib = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64 / 1024;
    let Ok(entries) = fs::read_dir("/proc") else {
        return procs;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        let stat_path = format!("/proc/{}/stat", pid);
        let Ok(stat) = fs::read_to_string(&stat_path) else {
            continue;
        };
        let Some(open) = stat.find('(') else { continue };
        let Some(close) = stat.rfind(')') else { continue };
        let comm = stat[open + 1..close].to_string();
        let after = stat[close + 2..].split_whitespace().collect::<Vec<_>>();
        let state = after
            .first()
            .and_then(|s| s.chars().next())
            .unwrap_or('?');
        let rss_pages = after
            .get(21)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let cmdline = fs::read(format!("/proc/{}/cmdline", pid))
            .map(|bytes| {
                if bytes.is_empty() {
                    format!("[{}]", comm)
                } else {
                    bytes
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .map(|s| String::from_utf8_lossy(s).into_owned())
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            })
            .unwrap_or_else(|_| format!("[{}]", comm));
        procs.push(ProcEntry {
            pid,
            state,
            rss_kib: rss_pages * page_kib,
            name: comm,
            cmdline,
        });
    }
    procs.sort_by_key(|p| p.pid);
    procs
}

pub fn read_cmdline_params() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(raw) = fs::read_to_string("/proc/cmdline") else {
        return map;
    };
    for token in raw.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else {
            map.insert(token.to_string(), String::new());
        }
    }
    map
}

pub fn read_kmsg() -> io::Result<String> {
    let mut buf = vec![0u8; 64 * 1024];
    let n = unsafe { libc::klogctl(3, buf.as_mut_ptr() as *mut libc::c_char, buf.len() as libc::c_int) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Debug, Clone)]
pub struct UnameInfo {
    pub sysname: String,
    pub nodename: String,
    pub release: String,
    pub version: String,
    pub machine: String,
}

fn cstr_array_to_string(arr: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = arr
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn uname_info() -> UnameInfo {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    unsafe { libc::uname(&mut u) };
    UnameInfo {
        sysname: cstr_array_to_string(&u.sysname),
        nodename: cstr_array_to_string(&u.nodename),
        release: cstr_array_to_string(&u.release),
        version: cstr_array_to_string(&u.version),
        machine: cstr_array_to_string(&u.machine),
    }
}

pub fn num_cpus() -> usize {
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if n > 0 { n as usize } else { 1 }
}

pub fn apply_rlimits(mem_bytes: Option<u64>, cpu_secs: Option<u64>, max_files: Option<u64>) -> io::Result<()> {
    #[cfg(target_env = "gnu")]
    type RlimitResource = libc::__rlimit_resource_t;
    #[cfg(not(target_env = "gnu"))]
    type RlimitResource = libc::c_int;

    let set = |res: RlimitResource, val: u64| -> io::Result<()> {
        let lim = libc::rlimit {
            rlim_cur: val as libc::rlim_t,
            rlim_max: val as libc::rlim_t,
        };
        if unsafe { libc::setrlimit(res, &lim) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    if let Some(m) = mem_bytes {
        set(libc::RLIMIT_AS, m)?;
    }
    if let Some(c) = cpu_secs {
        set(libc::RLIMIT_CPU, c)?;
    }
    if let Some(f) = max_files {
        set(libc::RLIMIT_NOFILE, f)?;
    }
    Ok(())
}

pub fn format_kib(kib: u64) -> String {
    if kib >= 1024 * 1024 {
        format!("{:.2} GiB", kib as f64 / (1024.0 * 1024.0))
    } else if kib >= 1024 {
        format!("{:.1} MiB", kib as f64 / 1024.0)
    } else {
        format!("{} KiB", kib)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}
