use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, PeerIncompatible, RootCertStore, SignatureScheme};

use crate::Error;

const UNIX_TO_NTP: u64 = 2_208_988_800;

/// An authenticated time. Only `Trust::check` makes one.
#[derive(Debug, Clone, Copy)]
pub struct Time {
    unix: Duration,
    round_trip: Duration,
    received: Instant,
}

impl Time {
    /// The time now, since 1970: the time received plus what has passed since.
    pub fn now(&self) -> Duration { self.unix + self.received.elapsed() }

    pub fn round_trip(&self) -> Duration { self.round_trip }
}

/// The time from an authentic answer of a server whose certificate has not been checked yet. The fields stay
/// private to this module, so that `Trust::check` is the only way to read them.
pub(crate) struct Unchecked {
    server_received: u64,
    server_sent: u64,
    round_trip: Duration,
    received: Instant,
}

impl Unchecked {
    pub(crate) fn new(
        server_received: u64,
        server_sent: u64,
        round_trip: Duration,
        received: Instant,
    ) -> Self {
        Unchecked { server_received, server_sent, round_trip, received }
    }

    /// NTP seconds wrap in 2036; the era is the one nearest to `floor`.
    fn unix(&self, floor: u64) -> Option<Duration> {
        let ahead =
            ((self.server_sent >> 32) as u32).wrapping_sub(floor.wrapping_add(UNIX_TO_NTP) as u32) as i32;
        let sent = Duration::new(floor.checked_add_signed(ahead as i64)?, nanos(self.server_sent as u32));
        let held = self.server_sent.wrapping_sub(self.server_received) as i64;
        let held = held.max(0) as u64;
        let held = Duration::new(held >> 32, nanos(held as u32));
        sent.checked_add(self.round_trip.saturating_sub(held) / 2)
    }
}

fn nanos(fraction: u32) -> u32 { ((fraction as u64 * 1_000_000_000) >> 32) as u32 }

pub(crate) struct Trust {
    pub(crate) name: ServerName<'static>,
    pub(crate) provider: Arc<CryptoProvider>,
    verifier: Arc<WebPkiServerVerifier>,
}

impl Trust {
    pub(crate) fn new(server: &str, roots: &[&[u8]]) -> Result<Self, Error> {
        if roots.is_empty() {
            return Err(Error::NoRoot);
        }
        let mut store = RootCertStore::empty();
        for root in roots {
            store.add(CertificateDer::from(*root)).map_err(|_| Error::BadRoot)?;
        }
        let provider = Arc::new(ring::default_provider());
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider.clone())
            .build()
            .map_err(|_| Error::BadRoot)?;
        let name = ServerName::try_from(server.to_string()).map_err(|_| Error::BadName)?;
        Ok(Trust { name, provider, verifier })
    }

    pub(crate) fn check(
        &self,
        answer: Unchecked,
        chain: &[CertificateDer],
        floor: u64,
    ) -> Result<Time, Error> {
        let unix = answer.unix(floor).ok_or(Error::BeforeFloor)?;
        let (leaf, intermediates) =
            chain.split_first().ok_or(Error::Certificate(rustls::Error::NoCertificatesPresented))?;
        self.verifier
            .verify_server_cert(leaf, intermediates, &self.name, &[], UnixTime::since_unix_epoch(unix))
            .map_err(Error::Certificate)?;
        if unix.as_secs() < floor {
            return Err(Error::BeforeFloor);
        }
        Ok(Time { unix, round_trip: answer.round_trip, received: answer.received })
    }
}

/// Accepts any certificate whose key signed the handshake. The clock is unknown at that point, so chain, name
/// and dates are left to `Trust::check`, without which no time leaves this crate.
#[derive(Debug)]
pub(crate) struct KeyOnly(pub(crate) Arc<CryptoProvider>);

impl ServerCertVerifier for KeyOnly {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer,
        _intermediates: &[CertificateDer],
        _server_name: &ServerName,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(PeerIncompatible::Tls12NotOffered.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
