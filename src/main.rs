//! Latency under load, measured from the gateway.
//!
//! A test times round trips to a server while the line is idle, again
//! while several streams download from it, and again while they upload.
//! The difference is the latency the line adds when it is busy, which is
//! what a subscriber feels as lag on a call while someone else uploads.
//!
//! A test fills the line for seconds and moves real traffic, so it runs
//! against a server the ISP names, rarely, at a time each gateway picks
//! for itself, and under a byte cap.

mod dns;
mod latency;
mod load;
mod report;

use load::Direction;
use report::Url;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TIMEOUT: Duration = Duration::from_secs(2);
const SAMPLE_EVERY: Duration = Duration::from_millis(200);

struct Config {
    download: Url,
    upload: Option<Url>,
    collector: Option<Url>,
    duration: Duration,
    streams: usize,
    interval: u64,
    start_jitter: u64,
    max_bytes: u64,
    resolver: Option<SocketAddr>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A whole number setting within a range, or its default.
fn number(name: &str, default: u64, range: std::ops::RangeInclusive<u64>) -> Result<u64, String> {
    match env(name) {
        None => Ok(default),
        Some(v) => v
            .parse()
            .ok()
            .filter(|n| range.contains(n))
            .ok_or_else(|| format!("{name} is {} to {}", range.start(), range.end())),
    }
}

fn url(name: &str) -> Result<Option<Url>, String> {
    env(name)
        .map(|u| Url::parse(&u).map_err(|e| format!("{name}: {e}")))
        .transpose()
}

impl Config {
    fn from_env() -> Result<Config, String> {
        let file = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let resolver = match env("BUFFERBLOAT_RESOLVER") {
            Some(r) => Some(SocketAddr::new(
                r.parse()
                    .map_err(|_| format!("BUFFERBLOAT_RESOLVER: {r} is not an address"))?,
                53,
            )),
            None => dns::system_resolver(&file("/etc/resolv.conf"))
                .or_else(|| dns::default_gateway(&file("/proc/net/route"))),
        };
        Ok(Config {
            download: url("BUFFERBLOAT_DOWNLOAD_URL")?
                .ok_or("BUFFERBLOAT_DOWNLOAD_URL is not set: there is no default test server")?,
            upload: url("BUFFERBLOAT_UPLOAD_URL")?,
            collector: url("BUFFERBLOAT_COLLECTOR_URL")?,
            duration: Duration::from_secs(number("BUFFERBLOAT_DURATION_SECONDS", 10, 2..=30)?),
            streams: number("BUFFERBLOAT_STREAMS", 4, 1..=8)? as usize,
            interval: number("BUFFERBLOAT_INTERVAL_SECONDS", 86_400, 300..=2_592_000)?,
            start_jitter: number("BUFFERBLOAT_START_JITTER_SECONDS", 300, 0..=3600)?,
            max_bytes: number("BUFFERBLOAT_MAX_MEGABYTES", 250, 1..=10_000)? * 1_000_000,
            resolver,
        })
    }
}

/// A number below `below`, different on every gateway. Only spread is
/// needed, so the kernel's pool is asked and the clock is the fallback.
fn spread(below: u64) -> u64 {
    if below == 0 {
        return 0;
    }
    let mut bytes = [0u8; 8];
    let random = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    let n = match random {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(_) => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    };
    n % below
}

/// Samples latency to `to` while `during` runs.
fn phase<T>(to: SocketAddr, during: impl FnOnce() -> T) -> (latency::Stats, T) {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let sampler = std::thread::spawn(move || latency::sample(to, &flag, SAMPLE_EVERY, TIMEOUT));
    let out = during();
    stop.store(true, Ordering::Relaxed);
    (sampler.join().unwrap_or_default(), out)
}

fn loaded(
    cfg: &Config,
    direction: Direction,
    url: &Url,
    latency_to: SocketAddr,
) -> (Option<u32>, String) {
    let to = match report::resolve(url, cfg.resolver, TIMEOUT) {
        Ok(to) => to,
        Err(e) => return (None, format!(r#"{{"error":"{}"}}"#, report::escape(&e))),
    };
    let plan = load::Plan {
        direction,
        url: url.clone(),
        to,
        streams: cfg.streams,
        duration: cfg.duration,
        max_bytes: cfg.max_bytes,
    };
    let (stats, out) = phase(latency_to, || load::run(plan));
    let json = format!(
        r#"{{"bytes":{},"seconds":{:.1},"capped":{},"bits_per_second":{},"latency":{},"error":{}}}"#,
        out.bytes,
        out.seconds,
        out.capped,
        out.bits_per_second()
            .map(|b| b.to_string())
            .unwrap_or_else(|| "null".into()),
        stats.json(),
        out.error
            .map(|e| format!("\"{}\"", report::escape(&e)))
            .unwrap_or_else(|| "null".into()),
    );
    // A load that moved nothing loaded nothing: its latency is not a
    // measurement of the line under load.
    (stats.median().filter(|_| out.bytes > 0), json)
}

fn added(idle: Option<u32>, busy: Option<u32>) -> String {
    match (idle, busy) {
        (Some(i), Some(b)) => (i64::from(b) - i64::from(i)).to_string(),
        _ => "null".into(),
    }
}

/// One test, as a line of JSON.
fn test(cfg: &Config) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let start = format!(
        r#"{{"app":"bufferbloat","version":"{}","time":{now},"server":"{}","streams":{}"#,
        env!("CARGO_PKG_VERSION"),
        report::escape(&cfg.download.host),
        cfg.streams
    );
    let to = match report::resolve(&cfg.download, cfg.resolver, TIMEOUT) {
        Ok(to) => to,
        Err(e) => return format!(r#"{start},"error":"{}"}}"#, report::escape(&e)),
    };
    let (idle, ()) = phase(to, || {
        std::thread::sleep((cfg.duration / 2).max(Duration::from_secs(3)))
    });
    let (down_median, down) = loaded(cfg, Direction::Download, &cfg.download, to);
    let (up_median, up) = match &cfg.upload {
        Some(url) => {
            // Let the queues the download filled drain first.
            std::thread::sleep(Duration::from_secs(2));
            loaded(cfg, Direction::Upload, url, to)
        }
        None => (None, "null".into()),
    };
    format!(
        r#"{start},"latency_method":"tcp-connect","idle":{},"download":{down},"upload":{up},"added_latency_us":{{"download":{},"upload":{}}}}}"#,
        idle.json(),
        added(idle.median(), down_median),
        added(idle.median(), up_median),
    )
}

fn main() {
    let once = std::env::args().any(|a| a == "--once");
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("bufferbloat: {e}");
            std::process::exit(2);
        }
    };
    if !once {
        // A fleet installed together must not test together.
        std::thread::sleep(Duration::from_secs(spread(cfg.start_jitter + 1)));
    }
    loop {
        let line = test(&cfg);
        println!("{line}");
        if let Some(url) = &cfg.collector {
            let sent = report::resolve(url, cfg.resolver, TIMEOUT)
                .and_then(|to| report::post(url, to, &line, TIMEOUT));
            if let Err(e) = sent {
                eprintln!("bufferbloat: collector: {e}");
            }
        }
        if once {
            return;
        }
        // A tenth either way, so tests do not drift into step.
        let tenth = cfg.interval / 10;
        std::thread::sleep(Duration::from_secs(
            cfg.interval - tenth + spread(2 * tenth + 1),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_latency_needs_both_measurements() {
        assert_eq!(added(Some(10_000), Some(85_000)), "75000");
        assert_eq!(added(Some(10_000), Some(9_000)), "-1000");
        assert_eq!(added(Some(10_000), None), "null");
        assert_eq!(added(None, Some(1)), "null");
    }

    #[test]
    fn spread_stays_below_its_bound() {
        assert_eq!(spread(0), 0);
        assert!((0..50).all(|_| spread(7) < 7));
    }
}
