//! Round trips to the test server, sampled while something else loads
//! the line.
//!
//! A round trip here is a TCP connect: SYN out, SYN-ACK back. It needs
//! no privilege, which an ICMP echo does on most gateways, and it queues
//! behind the load in both directions like any other packet.

use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Samples kept per phase. A phase is at most thirty seconds at five a
/// second, so this is never reached; it is the bound, not the plan.
const MAX_SAMPLES: usize = 512;

#[derive(Default)]
pub struct Stats {
    pub sent: u32,
    micros: Vec<u32>,
}

impl Stats {
    pub fn record(&mut self, rtt: Option<Duration>) {
        self.sent += 1;
        if let Some(d) = rtt {
            if self.micros.len() < MAX_SAMPLES {
                self.micros
                    .push(d.as_micros().min(u128::from(u32::MAX)) as u32);
            }
        }
    }

    fn sorted(&self) -> Vec<u32> {
        let mut v = self.micros.clone();
        v.sort_unstable();
        v
    }

    pub fn median(&self) -> Option<u32> {
        let v = self.sorted();
        v.get(v.len().checked_sub(1)? / 2).copied()
    }

    /// JSON for the phase. With no answer the round trips are null,
    /// never zero.
    pub fn json(&self) -> String {
        let v = self.sorted();
        let Some(max) = v.last() else {
            return format!(
                r#"{{"sent":{},"received":0,"min_us":null,"median_us":null,"p95_us":null,"max_us":null}}"#,
                self.sent
            );
        };
        format!(
            r#"{{"sent":{},"received":{},"min_us":{},"median_us":{},"p95_us":{},"max_us":{}}}"#,
            self.sent,
            v.len(),
            v[0],
            v[(v.len() - 1) / 2],
            v[(v.len() - 1) * 95 / 100],
            max
        )
    }
}

/// Connects to `to` every `every` until `stop` is set.
pub fn sample(to: SocketAddr, stop: &AtomicBool, every: Duration, timeout: Duration) -> Stats {
    let mut stats = Stats::default();
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        stats.record(
            TcpStream::connect_timeout(&to, timeout)
                .ok()
                .map(|_| started.elapsed()),
        );
        std::thread::sleep(every.saturating_sub(started.elapsed()));
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_answered_is_null() {
        let mut s = Stats::default();
        s.record(None);
        assert_eq!(s.median(), None);
        assert_eq!(
            s.json(),
            r#"{"sent":1,"received":0,"min_us":null,"median_us":null,"p95_us":null,"max_us":null}"#
        );
    }

    #[test]
    fn median_and_p95_of_the_samples() {
        let mut s = Stats::default();
        for ms in [5, 1, 4, 2, 3, 100] {
            s.record(Some(Duration::from_millis(ms)));
        }
        s.record(None);
        assert_eq!(s.median(), Some(3000));
        assert_eq!(
            s.json(),
            r#"{"sent":7,"received":6,"min_us":1000,"median_us":3000,"p95_us":5000,"max_us":100000}"#
        );
    }

    #[test]
    fn samples_until_stopped() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let t = std::thread::spawn(move || {
            sample(to, &flag, Duration::from_millis(10), Duration::from_secs(1))
        });
        std::thread::sleep(Duration::from_millis(80));
        stop.store(true, Ordering::Relaxed);
        let stats = t.join().unwrap();
        assert!(stats.sent >= 3 && stats.median().is_some());
    }
}
