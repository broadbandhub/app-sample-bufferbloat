//! One A or AAAA lookup over UDP, timed. Written here because an app container
//! has no resolver library worth trusting: a static binary's would read
//! a resolv.conf that may not exist and spend its whole timeout failing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// The first nameserver in a resolv.conf that is a plain address. A
/// link-local one with a scope is passed over: it names an interface the
/// container may not have.
pub fn system_resolver(resolv_conf: &str) -> Option<SocketAddr> {
    resolv_conf
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|a| a.trim().parse::<IpAddr>().ok())
        .map(|a| SocketAddr::new(a, 53))
        .next()
}

/// The IPv4 default gateway from /proc/net/route. A container given a
/// network and no resolv.conf is usually behind a gateway that runs the
/// LAN's DNS forwarder, so its gateway is the resolver to try.
pub fn default_gateway(route_table: &str) -> Option<SocketAddr> {
    route_table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (destination, gateway, flags) = (
            f.get(1)?,
            f.get(2)?,
            u32::from_str_radix(f.get(3)?, 16).ok()?,
        );
        // RTF_GATEWAY. The kernel prints addresses in host byte order.
        if *destination != "00000000" || flags & 2 == 0 {
            return None;
        }
        let address = u32::from_str_radix(gateway, 16).ok()?.to_le_bytes();
        Some(SocketAddr::new(Ipv4Addr::from(address).into(), 53))
    })
}

/// The record type for an address family: A or AAAA.
pub fn record_type(v6: bool) -> u16 {
    if v6 {
        28
    } else {
        1
    }
}

pub fn query(id: u16, name: &str, kind: u16) -> Result<Vec<u8>, &'static str> {
    let mut q = Vec::with_capacity(32);
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("bad name");
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&kind.to_be_bytes());
    q.extend_from_slice(&[0, 1]);
    Ok(q)
}

fn skip_name(m: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let len = *m.get(at)? as usize;
        if len & 0xC0 == 0xC0 {
            return Some(at + 2);
        }
        at += 1 + len;
        if len == 0 {
            return Some(at);
        }
    }
}

/// The first record of this type in a response to the query with this id.
pub fn answer(id: u16, m: &[u8], want: u16) -> Result<IpAddr, &'static str> {
    if m.len() < 12 || m[0..2] != id.to_be_bytes() {
        return Err("not our answer");
    }
    match m[3] & 0x0F {
        0 => {}
        3 => return Err("no such name"),
        _ => return Err("server failure"),
    }
    let (questions, answers) = (
        u16::from_be_bytes([m[4], m[5]]),
        u16::from_be_bytes([m[6], m[7]]),
    );
    let mut at = 12;
    for _ in 0..questions {
        at = skip_name(m, at).ok_or("truncated")? + 4;
    }
    for _ in 0..answers {
        at = skip_name(m, at).ok_or("truncated")?;
        let head = m.get(at..at + 10).ok_or("truncated")?;
        let (kind, len) = (
            u16::from_be_bytes([head[0], head[1]]),
            u16::from_be_bytes([head[8], head[9]]) as usize,
        );
        at += 10;
        let data = m.get(at..at + len).ok_or("truncated")?;
        match (
            kind == want,
            <[u8; 4]>::try_from(data),
            <[u8; 16]>::try_from(data),
        ) {
            (true, Ok(a), _) if want == 1 => return Ok(Ipv4Addr::from(a).into()),
            (true, _, Ok(a)) if want == 28 => return Ok(Ipv6Addr::from(a).into()),
            _ => {}
        }
        at += len;
    }
    Err("no address")
}

pub fn lookup(
    resolver: SocketAddr,
    name: &str,
    kind: u16,
    timeout: Duration,
) -> Result<(IpAddr, Duration), &'static str> {
    let local = if resolver.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(local).map_err(|_| "no socket")?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(|_| "no socket")?;
    // The id only has to differ between lookups from this process.
    let id = (Instant::now().elapsed().subsec_nanos() ^ std::process::id()) as u16 ^ rand_bits();
    let sent = Instant::now();
    socket
        .send_to(&query(id, name, kind)?, resolver)
        .map_err(|_| "unreachable")?;
    let mut buf = [0u8; 512];
    loop {
        let (n, from) = socket.recv_from(&mut buf).map_err(|_| "timeout")?;
        if from.ip() == resolver.ip() {
            return answer(id, &buf[..n], kind).map(|a| (a, sent.elapsed()));
        }
    }
}

fn rand_bits() -> u16 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u16)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolver_from_resolv_conf() {
        let conf = "# comment\nsearch lan\nnameserver fe80::1%eth0\nnameserver 192.0.2.53\n";
        assert_eq!(
            system_resolver(conf),
            Some("192.0.2.53:53".parse().unwrap())
        );
        assert_eq!(
            system_resolver("nameserver 2001:db8::53"),
            Some("[2001:db8::53]:53".parse().unwrap())
        );
        assert_eq!(system_resolver(""), None);
    }

    #[test]
    fn gateway_from_the_route_table() {
        let table = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\n";
        assert_eq!(
            default_gateway(table),
            Some("192.168.1.1:53".parse().unwrap())
        );
        assert_eq!(default_gateway("Iface\tDestination\n"), None);
    }

    #[test]
    fn query_encodes_labels_and_type() {
        let q = query(0x1234, "a.example.", 1).unwrap();
        assert_eq!(&q[..2], &[0x12, 0x34]);
        assert_eq!(&q[12..], b"\x01a\x07example\x00\x00\x01\x00\x01");
        assert_eq!(
            &query(1, "a", 28).unwrap()[12..],
            b"\x01a\x00\x00\x1c\x00\x01"
        );
        assert!(query(1, "a..b", 1).is_err());
    }

    #[test]
    fn answer_reads_the_first_a_record_past_a_cname() {
        let mut m = query(7, "a.example", 1).unwrap();
        m[2] = 0x81;
        m[7] = 2;
        // CNAME with a compressed name, then the A record.
        m.extend_from_slice(&[0xC0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xC0, 12]);
        m.extend_from_slice(&[0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 7]);
        assert_eq!(answer(7, &m, 1), Ok("192.0.2.7".parse().unwrap()));
        assert_eq!(answer(7, &m, 28), Err("no address"));
        assert_eq!(answer(8, &m, 1), Err("not our answer"));
        m[3] = 3;
        assert_eq!(answer(7, &m, 1), Err("no such name"));
    }

    #[test]
    fn answer_reads_an_aaaa_record() {
        let mut m = query(7, "a.example", 28).unwrap();
        m[2] = 0x81;
        m[7] = 1;
        m.extend_from_slice(&[0xC0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        m.extend_from_slice(&"2001:db8::7".parse::<Ipv6Addr>().unwrap().octets());
        assert_eq!(answer(7, &m, 28), Ok("2001:db8::7".parse().unwrap()));
    }

    #[test]
    fn answer_rejects_a_truncated_message() {
        let mut m = query(7, "a.example", 1).unwrap();
        m[7] = 1;
        m.extend_from_slice(&[0xC0, 12, 0, 1]);
        assert_eq!(answer(7, &m, 1), Err("truncated"));
    }
}
