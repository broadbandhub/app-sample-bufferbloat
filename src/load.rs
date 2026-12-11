//! The load: several HTTP streams to the test server, down or up, for a
//! fixed time and under a byte cap.
//!
//! Every stream reads or writes through one small buffer and counts
//! bytes. Nothing received is kept.

use crate::report::{head, status, Url};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUFFER: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Direction {
    Download,
    Upload,
}

pub struct Plan {
    pub direction: Direction,
    pub url: Url,
    pub to: SocketAddr,
    pub streams: usize,
    pub duration: Duration,
    pub max_bytes: u64,
}

pub struct Outcome {
    pub bytes: u64,
    pub seconds: f64,
    /// The byte cap ended the load before its time was up.
    pub capped: bool,
    /// The first thing that went wrong on any stream.
    pub error: Option<String>,
}

impl Outcome {
    pub fn bits_per_second(&self) -> Option<u64> {
        (self.bytes > 0 && self.seconds > 0.0)
            .then(|| (self.bytes as f64 * 8.0 / self.seconds) as u64)
    }
}

struct Shared {
    plan: Plan,
    bytes: AtomicU64,
    deadline: Instant,
    error: Mutex<Option<String>>,
}

impl Shared {
    fn done(&self) -> bool {
        Instant::now() >= self.deadline || self.bytes.load(Ordering::Relaxed) >= self.plan.max_bytes
    }
}

fn connect(shared: &Shared) -> Result<TcpStream, String> {
    let timeout = Duration::from_secs(2);
    let stream = TcpStream::connect_timeout(&shared.plan.to, timeout).map_err(|e| e.to_string())?;
    // Short, so a stalled stream still notices the deadline.
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .map_err(|e| e.to_string())?;
    Ok(stream)
}

/// Whether an I/O error is only the short timeout passing.
fn timed_out(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// One GET, counted until the server closes, the deadline or the cap.
fn download_once(shared: &Shared) -> Result<(), String> {
    let mut stream = connect(shared)?;
    stream
        .write_all(format!("{}\r\n", head("GET", &shared.plan.url)).as_bytes())
        .map_err(|e| e.to_string())?;
    status(&mut stream)?;
    let mut buf = [0u8; BUFFER];
    // The rest of the headers are counted with the body: a few hundred
    // bytes in megabytes.
    while !shared.done() {
        match stream.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                shared.bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(e) if timed_out(&e) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// Bytes written to a socket that the far end has not yet acknowledged:
/// still in the socket's buffer or in a queue on the way out.
fn unacknowledged(stream: &TcpStream) -> u64 {
    let mut queued: libc::c_int = 0;
    // SAFETY: TIOCOUTQ writes one int through the pointer, which outlives
    // the call.
    let ok = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &mut queued) } == 0;
    if ok {
        queued.max(0) as u64
    } else {
        0
    }
}

/// One chunked POST of zeros until the deadline or the cap. A write
/// returns when the kernel has taken the bytes, not when they have
/// crossed the line, so what is still unacknowledged at the end is taken
/// back off the count: on a slow uplink it is a large share of a short
/// test.
fn upload_once(shared: &Shared) -> Result<(), String> {
    let stream = connect(shared)?;
    let mut counted = 0;
    let result = upload_into(shared, &stream, &mut counted);
    shared
        .bytes
        .fetch_sub(unacknowledged(&stream).min(counted), Ordering::Relaxed);
    result
}

fn upload_into(shared: &Shared, mut stream: &TcpStream, counted: &mut u64) -> Result<(), String> {
    let request = format!(
        "{}Content-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
        head("POST", &shared.plan.url)
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    // One chunk: its size line, the zeros, and the line end after them.
    let mut chunk = format!("{BUFFER:x}\r\n").into_bytes();
    chunk.resize(chunk.len() + BUFFER, 0);
    chunk.extend_from_slice(b"\r\n");
    while !shared.done() {
        let mut written = 0;
        while written < chunk.len() {
            match stream.write(&chunk[written..]) {
                Ok(0) => return Err("server closed the upload".into()),
                Ok(n) => written += n,
                Err(e) if timed_out(&e) && !shared.done() => {}
                Err(e) if timed_out(&e) => return Ok(()),
                Err(e) => return Err(e.to_string()),
            }
        }
        shared.bytes.fetch_add(BUFFER as u64, Ordering::Relaxed);
        *counted += BUFFER as u64;
    }
    // The server's answer is not waited for: the measurement is over.
    let _ = stream.write_all(b"0\r\n\r\n");
    Ok(())
}

/// Runs the plan and returns when its time is up.
pub fn run(plan: Plan) -> Outcome {
    let started = Instant::now();
    let streams = plan.streams;
    let shared = Arc::new(Shared {
        deadline: started + plan.duration,
        plan,
        bytes: AtomicU64::new(0),
        error: Mutex::new(None),
    });
    let threads: Vec<_> = (0..streams)
        .map(|_| {
            let shared = shared.clone();
            std::thread::Builder::new()
                .stack_size(96 * 1024)
                .spawn(move || {
                    // A download that ends early is fetched again: the load
                    // has to last the whole time.
                    while !shared.done() {
                        let result = match shared.plan.direction {
                            Direction::Download => download_once(&shared),
                            Direction::Upload => upload_once(&shared),
                        };
                        if let Err(e) = result {
                            shared.error.lock().unwrap().get_or_insert(e);
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                })
        })
        .collect();
    for t in threads.into_iter().flatten() {
        let _ = t.join();
    }
    let error = shared.error.lock().unwrap().take();
    Outcome {
        bytes: shared.bytes.load(Ordering::Relaxed),
        seconds: started.elapsed().as_secs_f64(),
        capped: Instant::now() < shared.deadline,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A server that answers every request with 200 and then either sends
    /// zeros for ever or reads for ever.
    fn server(send: bool) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                    loop {
                        let ok = if send {
                            s.write(&buf).is_ok()
                        } else {
                            matches!(s.read(&mut buf), Ok(n) if n > 0)
                        };
                        if !ok {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    fn plan(direction: Direction, to: SocketAddr, max_bytes: u64) -> Plan {
        let url = Url::parse(&format!("http://{to}/x")).unwrap();
        Plan {
            direction,
            url,
            to,
            streams: 2,
            duration: Duration::from_millis(400),
            max_bytes,
        }
    }

    #[test]
    fn a_download_counts_bytes_for_its_duration() {
        let out = run(plan(Direction::Download, server(true), u64::MAX));
        assert!(out.bytes > 0 && out.error.is_none());
        assert!(out.seconds >= 0.4 && out.seconds < 3.0);
        assert!(out.bits_per_second().is_some() && !out.capped);
    }

    #[test]
    fn an_upload_counts_bytes_for_its_duration() {
        let out = run(plan(Direction::Upload, server(false), u64::MAX));
        assert!(out.bytes > 0 && out.error.is_none());
    }

    #[test]
    fn the_byte_cap_ends_a_load_early() {
        let mut p = plan(Direction::Download, server(true), 64 * 1024);
        p.duration = Duration::from_secs(20);
        let out = run(p);
        assert!(out.seconds < 5.0 && out.capped);
    }

    #[test]
    fn a_refused_connection_is_reported_and_measures_nothing() {
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let out = run(plan(Direction::Download, closed, u64::MAX));
        assert_eq!(out.bytes, 0);
        assert!(out.error.is_some() && out.bits_per_second().is_none());
    }
}
