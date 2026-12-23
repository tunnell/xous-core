mod error;
mod ke;
mod ntp;
#[cfg(test)]
mod tests;
mod trust;

use std::time::{Duration, Instant};

pub use error::{Error, Fault, Step};
pub use trust::Time;

const KE_PORT: u16 = 4460;

/// Time limits of one query.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For the TCP connection to one address.
    pub connect: Duration,
    /// For one read or write, and for the wait for the NTP answer. Half of it bounds the error that a
    /// delayed answer can cause.
    pub io: Duration,
    /// For everything together, name lookups included.
    pub total: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { connect: Duration::from_secs(5), io: Duration::from_secs(5), total: Duration::from_secs(20) }
    }
}

pub(crate) struct Deadline {
    limits: Limits,
    end: Instant,
}

impl Deadline {
    fn new(limits: Limits) -> Self { Deadline { limits, end: Instant::now() + limits.total } }

    /// Below one millisecond counts as nothing left, because Xous counts timeouts in milliseconds and takes
    /// zero as "wait for ever".
    fn left(&self, limit: Duration) -> Option<Duration> {
        let left = self.end.saturating_duration_since(Instant::now()).min(limit);
        (left >= Duration::from_millis(1)).then_some(left)
    }

    fn total(&self) -> Option<Duration> { self.left(self.limits.total) }

    fn connect(&self) -> Option<Duration> { self.left(self.limits.connect) }

    fn io(&self) -> Option<Duration> { self.left(self.limits.io) }
}

/// Asks `server` once for the time.
///
/// `roots` are DER certificates. `floor` is the earliest time to believe, in seconds since 1970; the build
/// date is a good one. The system clock is not used: the server's certificate is checked at the time that the
/// server gives, before that time is returned. `random` must fill its argument with unpredictable bytes.
pub fn get_time(
    server: &str,
    roots: &[&[u8]],
    floor: u64,
    random: &mut dyn FnMut(&mut [u8]),
    limits: Limits,
) -> Result<Time, Error> {
    ask(server, KE_PORT, roots, floor, random, limits)
}

fn ask(
    server: &str,
    port: u16,
    roots: &[&[u8]],
    floor: u64,
    random: &mut dyn FnMut(&mut [u8]),
    limits: Limits,
) -> Result<Time, Error> {
    let trust = trust::Trust::new(server, roots)?;
    let deadline = Deadline::new(limits);
    let session = ke::exchange(server, port, &trust, &deadline)?;
    let unchecked = ntp::query(&session, random, &deadline)?;
    trust.check(unchecked, &session.chain, floor)
}
