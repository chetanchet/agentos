use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> io::Result<Self> {
        let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported URL scheme: {}", raw),
            ));
        };

        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].to_string()),
            None => (rest, "/".to_string()),
        };

        let (host, port) = if authority.starts_with('[') {
            if let Some(end) = authority.find(']') {
                let h = authority[1..end].to_string();
                let p = if let Some(pstr) = authority[end + 1..].strip_prefix(':') {
                    pstr.parse::<u16>().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "invalid port in URL")
                    })?
                } else if https {
                    443
                } else {
                    80
                };
                (h, p)
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid IPv6 host in URL",
                ));
            }
        } else if let Some((h, pstr)) = authority.rsplit_once(':') {
            let p = pstr.parse::<u16>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid port in URL")
            })?;
            (h.to_string(), p)
        } else {
            (authority.to_string(), if https { 443 } else { 80 })
        };

        if host.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty host in URL",
            ));
        }

        Ok(Self {
            https,
            host,
            port,
            path,
        })
    }

    pub fn host_header(&self) -> String {
        let default_port = if self.https { 443 } else { 80 };
        if self.port == default_port {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn body_string(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn tls_config() -> Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let crypto = rustls::crypto::ring::default_provider();
        let cfg = ClientConfig::builder_with_provider(Arc::new(crypto))
        .with_safe_default_protocol_versions()
        .expect("ring TLS protocol versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

pub fn http_request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<HttpResponse> {
    let parsed = ParsedUrl::parse(url)?;
    let addr = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "DNS lookup returned no addresses"))?;

    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let _ = stream.set_nodelay(true);

    let mut req = Vec::with_capacity(256 + body.map_or(0, |b| b.len()));
    write!(
        req,
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: AgentOS/0.1\r\n",
        method,
        parsed.path,
        parsed.host_header()
    )?;
    let mut has_content_len = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_content_len = true;
        }
        write!(req, "{}: {}\r\n", k, v)?;
    }
    if let Some(b) = body {
        if !has_content_len {
            write!(req, "Content-Length: {}\r\n", b.len())?;
        }
    }
    req.extend_from_slice(b"\r\n");
    if let Some(b) = body {
        req.extend_from_slice(b);
    }

    if parsed.https {
        let server_name = ServerName::try_from(parsed.host.clone()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid TLS server name")
        })?;
        let conn = ClientConnection::new(tls_config(), server_name)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("TLS init: {}", e)))?;
        let mut tls = StreamOwned::new(conn, stream);
        tls.write_all(&req)?;
        tls.flush()?;
        read_http_response(tls)
    } else {
        let mut tcp = stream;
        tcp.write_all(&req)?;
        tcp.flush()?;
        read_http_response(tcp)
    }
}

fn read_http_response<R: Read>(reader: R) -> io::Result<HttpResponse> {
    let mut br = BufReader::new(reader);
    let mut status_line = String::new();
    let n = br.read_line(&mut status_line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty HTTP response",
        ));
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed HTTP status line: {}", status_line.trim()),
            )
        })?;

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = br.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(|c| c == '\r' || c == '\n');
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
            headers.push((key, val));
        }
    }

    let body = if chunked {
        read_chunked_body(&mut br)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        br.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        match br.read_to_end(&mut buf) {
            Ok(_) => buf,
            // Some TLS servers close without close_notify.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !buf.is_empty() => buf,
            Err(e) => return Err(e),
        }
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn read_chunked_body<R: BufRead>(br: &mut R) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if br.read_line(&mut size_line)? == 0 {
            break;
        }
        let hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(hex, 16).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid chunk size: {}", hex),
            )
        })?;
        if size == 0 {
            break;
        }
        let start = out.len();
        out.resize(start + size, 0);
        br.read_exact(&mut out[start..start + size])?;
        let mut crlf = [0u8; 2];
        let _ = br.read_exact(&mut crlf);
    }
    Ok(out)
}

// ---------- Minimal pure-Rust DHCPv4 client ----------

#[derive(Debug, Clone)]
pub struct DhcpLease {
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
}

fn read_iface_mac(iface: &str) -> io::Result<[u8; 6]> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{}/address", iface))?;
    let mut mac = [0u8; 6];
    for (i, part) in s.trim().split(':').take(6).enumerate() {
        mac[i] = u8::from_str_radix(part, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad MAC"))?;
    }
    Ok(mac)
}

fn build_dhcp_packet(
    msg_type: u8,
    xid: u32,
    mac: [u8; 6],
    requested_ip: Option<Ipv4Addr>,
    server_id: Option<Ipv4Addr>,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 240];
    pkt[0] = 1; // BOOTREQUEST
    pkt[1] = 1; // Ethernet
    pkt[2] = 6; // MAC len
    pkt[4..8].copy_from_slice(&xid.to_be_bytes());
    pkt[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // broadcast flag
    pkt[28..34].copy_from_slice(&mac);
    // DHCP magic cookie
    pkt[236..240].copy_from_slice(&[99, 130, 83, 99]);
    // Option 53: DHCP Message Type
    pkt.extend_from_slice(&[53, 1, msg_type]);
    if let Some(ip) = requested_ip {
        pkt.extend_from_slice(&[50, 4]);
        pkt.extend_from_slice(&ip.octets());
    }
    if let Some(sid) = server_id {
        pkt.extend_from_slice(&[54, 4]);
        pkt.extend_from_slice(&sid.octets());
    }
    // Option 55: Parameter Request List (subnet, router, dns)
    pkt.extend_from_slice(&[55, 3, 1, 3, 6]);
    // End
    pkt.push(255);
    pkt
}

struct ParsedDhcp {
    msg_type: u8,
    yiaddr: Ipv4Addr,
    netmask: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
    dns: Vec<Ipv4Addr>,
    server_id: Option<Ipv4Addr>,
}

fn parse_dhcp_packet(buf: &[u8], expected_xid: u32) -> Option<ParsedDhcp> {
    if buf.len() < 240 || buf[0] != 2 {
        return None;
    }
    let xid = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if xid != expected_xid {
        return None;
    }
    if buf[236..240] != [99, 130, 83, 99] {
        return None;
    }
    let yiaddr = Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]);
    let mut msg_type = 0u8;
    let mut netmask = Ipv4Addr::new(255, 255, 255, 0);
    let mut gateway = None;
    let mut dns = Vec::new();
    let mut server_id = None;

    let mut i = 240;
    while i < buf.len() {
        let opt = buf[i];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            i += 1;
            continue;
        }
        if i + 1 >= buf.len() {
            break;
        }
        let len = buf[i + 1] as usize;
        if i + 2 + len > buf.len() {
            break;
        }
        let val = &buf[i + 2..i + 2 + len];
        match opt {
            53 if len >= 1 => msg_type = val[0],
            1 if len == 4 => netmask = Ipv4Addr::new(val[0], val[1], val[2], val[3]),
            3 if len >= 4 => gateway = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            6 => {
                for chunk in val.chunks_exact(4) {
                    dns.push(Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]));
                }
            }
            54 if len == 4 => server_id = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            _ => {}
        }
        i += 2 + len;
    }

    Some(ParsedDhcp {
        msg_type,
        yiaddr,
        netmask,
        gateway,
        dns,
        server_id,
    })
}

pub fn dhcp_acquire(iface: &str, timeout: Duration) -> io::Result<DhcpLease> {
    crate::sys::iface_set_up(iface)?;
    let mac = read_iface_mac(iface)?;
    let xid = 0x4147_4E54u32 ^ (std::process::id());
    let sock = UdpSocket::bind("0.0.0.0:68")?;
    sock.set_broadcast(true)?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;

    // Bind socket directly to the interface so broadcasts go out properly before IP is assigned.
    unsafe {
        use std::os::unix::io::AsRawFd;
        let fd = sock.as_raw_fd();
        let ifbytes = iface.as_bytes();
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            ifbytes.as_ptr() as *const libc::c_void,
            ifbytes.len() as libc::socklen_t,
        );
    }

    let bcast = SocketAddr::from((Ipv4Addr::BROADCAST, 67));
    let discover = build_dhcp_packet(1, xid, mac, None, None);
    let start = Instant::now();
    let mut buf = [0u8; 1024];

    sock.send_to(&discover, bcast)?;
    let offer = loop {
        if start.elapsed() > timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "DHCP offer timeout"));
        }
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(p) = parse_dhcp_packet(&buf[..n], xid) {
                    if p.msg_type == 2 {
                        break p;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
                let _ = sock.send_to(&discover, bcast);
            }
            Err(e) => return Err(e),
        }
    };

    let req = build_dhcp_packet(3, xid, mac, Some(offer.yiaddr), offer.server_id);
    sock.send_to(&req, bcast)?;
    let ack = loop {
        if start.elapsed() > timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "DHCP ack timeout"));
        }
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(p) = parse_dhcp_packet(&buf[..n], xid) {
                    if p.msg_type == 5 {
                        break p;
                    } else if p.msg_type == 6 {
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "DHCP NAK"));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
                let _ = sock.send_to(&req, bcast);
            }
            Err(e) => return Err(e),
        }
    };

    Ok(DhcpLease {
        ip: ack.yiaddr,
        netmask: ack.netmask,
        gateway: ack.gateway,
        dns: ack.dns,
    })
}
