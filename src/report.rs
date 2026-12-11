//! URLs, and the collector: one HTTP POST per test. Plain HTTP/1.1 written
//! here, because a TLS library is about a megabyte of binary, which on
//! the smallest gateways is a sixth of the disk an app gets.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;

#[derive(Debug, PartialEq, Clone)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub path: String,
    /// The userinfo, already encoded for an Authorization header.
    pub basic: Option<String>,
}

impl Url {
    pub fn parse(url: &str) -> Result<Url, String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("{url} is not an http:// URL"))?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (basic, authority) = match authority.rsplit_once('@') {
            Some((userinfo, rest)) => (Some(base64(userinfo.as_bytes())), rest),
            None => (None, authority),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || !p.is_empty() => {
                (h, p.parse().map_err(|_| format!("bad port in {url}"))?)
            }
            _ => (authority, 80),
        };
        if host.is_empty() {
            return Err(format!("no host in {url}"));
        }
        Ok(Url {
            host: host.to_string(),
            port,
            path: path.to_string(),
            basic,
        })
    }
}

pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from_be_bytes([
            0,
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn escape(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\')
        .collect()
}

/// The address a URL's host stands for: its own if it is one, otherwise
/// an A lookup through `resolver`. The C library's resolver is not used:
/// it needs an /etc/resolv.conf that an app container often lacks.
pub fn resolve(
    url: &Url,
    resolver: Option<SocketAddr>,
    timeout: Duration,
) -> Result<SocketAddr, String> {
    let host = url.host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(address, url.port));
    }
    let resolver = resolver.ok_or("no resolver")?;
    let (address, _) = crate::dns::lookup(resolver, host, crate::dns::record_type(false), timeout)?;
    Ok(SocketAddr::new(address, url.port))
}

/// The request line and headers every request to `url` starts with.
pub fn head(method: &str, url: &Url) -> String {
    let authorization = url
        .basic
        .as_ref()
        .map(|b| format!("Authorization: Basic {b}\r\n"))
        .unwrap_or_default();
    format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\n{authorization}Connection: close\r\n",
        url.path, url.host
    )
}

/// Reads a response's status line and says whether it is a 2xx.
pub fn status(stream: &mut TcpStream) -> Result<(), String> {
    let mut status = [0u8; 12];
    stream.read_exact(&mut status).map_err(|e| e.to_string())?;
    match &status[9..10] {
        b"2" => Ok(()),
        _ => Err(format!(
            "server answered {}",
            String::from_utf8_lossy(&status[9..12])
        )),
    }
}

pub fn post(url: &Url, to: SocketAddr, body: &str, timeout: Duration) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&to, timeout).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    // One write, so the request leaves in one segment where it fits.
    let request = format!(
        "{}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        head("POST", url),
        body.len(),
        body
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    status(&mut stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        assert_eq!(
            Url::parse("http://collector.example/reports").unwrap(),
            Url {
                host: "collector.example".into(),
                port: 80,
                path: "/reports".into(),
                basic: None,
            }
        );
        assert_eq!(
            Url::parse("http://192.0.2.1:8080").unwrap(),
            Url {
                host: "192.0.2.1".into(),
                port: 8080,
                path: "/".into(),
                basic: None,
            }
        );
        let with_login = Url::parse("http://device:s3cret@collector.example:8080/r").unwrap();
        assert_eq!(
            (with_login.host.as_str(), with_login.port),
            ("collector.example", 8080)
        );
        assert_eq!(with_login.basic.as_deref(), Some("ZGV2aWNlOnMzY3JldA=="));
        assert_eq!(
            Url::parse("http://[2001:db8::1]:8080/r").unwrap().host,
            "[2001:db8::1]"
        );
        assert!(Url::parse("https://collector.example/").is_err());
        assert!(Url::parse("http://:80/").is_err());
    }

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
    }

    #[test]
    fn posts_and_reads_the_status() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap();
            s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        let url = Url {
            host: "127.0.0.1".into(),
            port,
            path: "/r".into(),
            basic: Some("dTpw".into()),
        };
        post(
            &url,
            format!("127.0.0.1:{port}").parse().unwrap(),
            "{}",
            Duration::from_secs(2),
        )
        .unwrap();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /r HTTP/1.1\r\n"));
        assert!(request.contains("\r\nAuthorization: Basic dTpw\r\n"));
        assert!(request.ends_with("\r\n\r\n{}"));
    }
}
