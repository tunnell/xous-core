use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, mpsc};
use std::{thread, vec};

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, ClientConnection, Stream};

use crate::trust::{KeyOnly, Trust};
use crate::{Deadline, Error, Fault, Step};

const ALPN: &[u8] = b"ntske/1";
const EXPORT_LABEL: &[u8] = b"EXPORTER-network-time-security";
const NTP_PORT: u16 = 123;
const MAX_RESPONSE: usize = 65536;
/// Keeps the NTP request below the smallest MTU of IPv6.
const MAX_COOKIE: usize = 1024;
/// The longest name that DNS can carry.
const MAX_NAME: usize = 253;

const CRITICAL: u16 = 0x8000;
const END: u16 = 0;
const NEXT_PROTOCOL: u16 = 1;
const ERROR: u16 = 2;
const WARNING: u16 = 3;
const AEAD: u16 = 4;
const COOKIE: u16 = 5;
const SERVER: u16 = 6;
const PORT: u16 = 7;

const NTPV4: u16 = 0;
const AES_SIV_CMAC_256: u16 = 15;

pub(crate) type Key = [u8; 32];

pub(crate) struct Session {
    pub(crate) chain: Vec<CertificateDer<'static>>,
    pub(crate) c2s: Key,
    pub(crate) s2c: Key,
    pub(crate) cookie: Vec<u8>,
    pub(crate) server: SocketAddr,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Response {
    pub(crate) cookie: Vec<u8>,
    pub(crate) server: Option<String>,
    pub(crate) port: Option<u16>,
}

struct Timed<'a> {
    tcp: TcpStream,
    deadline: &'a Deadline,
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.tcp.set_read_timeout(Some(self.deadline.io().ok_or(ErrorKind::TimedOut)?))?;
        self.tcp.read(buf)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.set_write_timeout(Some(self.deadline.io().ok_or(ErrorKind::TimedOut)?))?;
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> { self.tcp.flush() }
}

fn io_error(step: Step, e: io::Error) -> Error {
    if let Some(tls) = e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        return Error::Handshake(tls.clone());
    }
    match (e.kind(), step) {
        (ErrorKind::TimedOut | ErrorKind::WouldBlock, _) => Error::Timeout(step),
        (ErrorKind::UnexpectedEof, Step::KeyExchange) => Error::KeyExchange(Fault::Closed),
        (kind, _) => Error::Io(step, kind),
    }
}

/// Runs `lookup` in a thread of its own, because the system's resolver takes no time limit. A thread that is
/// given up ends when the resolver does.
pub(crate) fn resolve(
    lookup: impl FnOnce() -> io::Result<vec::IntoIter<SocketAddr>> + Send + 'static,
    deadline: &Deadline,
) -> Result<vec::IntoIter<SocketAddr>, Error> {
    let left = deadline.total().ok_or(Error::Resolve(ErrorKind::TimedOut))?;
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new().spawn(move || sender.send(lookup()).ok()).map_err(|e| Error::Resolve(e.kind()))?;
    receiver
        .recv_timeout(left)
        .map_err(|_| Error::Resolve(ErrorKind::TimedOut))?
        .map_err(|e| Error::Resolve(e.kind()))
}

/// The IPv4 address that a mapped, compatible, NAT64 or 6to4 address leads to.
fn embedded(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let (high, low) = match ip.segments() {
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low]
        | [0x64, 0xff9b, 0, 0, 0, 0, high, low]
        | [0x2002, high, low, ..] => (high, low),
        _ => return None,
    };
    Some(Ipv4Addr::from((high as u32) << 16 | low as u32))
}

/// 0 for a public address, 1 for one of a private network, 2 for this machine or a group of machines.
fn reach(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(ip) => match ip.octets() {
            [0 | 127 | 224.., ..] => 2,
            // the second is shared by a provider's customers, the third is for test networks
            [10, ..] | [100, 64..=127, ..] | [198, 18 | 19, ..] => 1,
            _ => (ip.is_private() || ip.is_link_local()) as u8,
        },
        IpAddr::V6(ip) => match (embedded(ip), ip.segments()[0]) {
            (Some(ip), _) => reach(ip.into()),
            (_, 0xff00..) => 2,
            // unique local, then link-local and the old site-local, then NAT64 of a private network
            (_, 0xfc00..=0xfdff | 0xfe80..=0xfeff) => 1,
            _ => ip.segments().starts_with(&[0x64, 0xff9b, 1]) as u8,
        },
    }
}

/// The server's certificate has not been checked when its Server record is followed, so the record must not
/// lead further inside than the server itself is.
pub(crate) fn target(found: impl IntoIterator<Item = SocketAddr>, peer: IpAddr) -> Result<SocketAddr, Error> {
    found
        .into_iter()
        .find(|addr| reach(addr.ip()) <= reach(peer))
        .ok_or(Error::KeyExchange(Fault::ServerAddress))
}

fn connect(server: &str, port: u16, deadline: &Deadline) -> Result<(TcpStream, SocketAddr), Error> {
    let mut why = Error::Resolve(ErrorKind::NotFound);
    let name = server.to_string();
    for addr in resolve(move || (name.as_str(), port).to_socket_addrs(), deadline)? {
        let Some(left) = deadline.connect() else { return Err(Error::Connect(ErrorKind::TimedOut)) };
        match TcpStream::connect_timeout(&addr, left) {
            Ok(tcp) => return Ok((tcp, addr)),
            Err(e) => why = Error::Connect(e.kind()),
        }
    }
    Err(why)
}

/// Not `complete_io`: before rustls 0.22.4 that spins for ever on a close_notify (RUSTSEC-2024-0336).
fn handshake(tls: &mut ClientConnection, tcp: &mut Timed) -> Result<(), Error> {
    while tls.is_handshaking() || tls.wants_write() {
        let moved = if tls.wants_write() {
            tls.write_tls(tcp)
        } else if tls.wants_read() {
            tls.read_tls(tcp)
        } else {
            Ok(0)
        };
        match moved {
            Ok(0) => return Err(io_error(Step::Handshake, ErrorKind::UnexpectedEof.into())),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error(Step::Handshake, e)),
            Ok(_) => (),
        }
        if let Err(e) = tls.process_new_packets() {
            tls.write_tls(tcp).ok();
            return Err(Error::Handshake(e));
        }
    }
    Ok(())
}

pub(crate) fn exchange(
    server: &str,
    port: u16,
    trust: &Trust,
    deadline: &Deadline,
) -> Result<Session, Error> {
    let mut config = ClientConfig::builder_with_provider(trust.provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(Error::Handshake)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(KeyOnly(trust.provider.clone())))
        .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    let mut tls = ClientConnection::new(Arc::new(config), trust.name.clone()).map_err(Error::Handshake)?;

    let (tcp, peer) = connect(server, port, deadline)?;
    let mut tcp = Timed { tcp, deadline };

    handshake(&mut tls, &mut tcp)?;
    if tls.alpn_protocol() != Some(ALPN) {
        return Err(Error::KeyExchange(Fault::Alpn));
    }

    let mut stream = Stream::new(&mut tls, &mut tcp);
    stream.write_all(&request()).and_then(|_| stream.flush()).map_err(|e| io_error(Step::KeyExchange, e))?;
    let response = read_response(&mut stream)?;

    let export = |direction| {
        tls.export_keying_material(
            [0u8; 32],
            EXPORT_LABEL,
            Some(&[0, NTPV4 as u8, 0, AES_SIV_CMAC_256 as u8, direction]),
        )
        .map_err(Error::Handshake)
    };
    let (c2s, s2c) = (export(0)?, export(1)?);
    let chain = tls.peer_certificates().unwrap_or_default().iter().map(|c| c.clone().into_owned()).collect();

    let port = response.port.unwrap_or(NTP_PORT);
    let server = match response.server {
        None => SocketAddr::new(peer.ip(), port),
        Some(name) => target(resolve(move || (name.as_str(), port).to_socket_addrs(), deadline)?, peer.ip())?,
    };
    Ok(Session { chain, c2s, s2c, cookie: response.cookie, server })
}

fn put_record(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
}

pub(crate) fn request() -> Vec<u8> {
    let mut out = Vec::new();
    put_record(&mut out, CRITICAL | NEXT_PROTOCOL, &NTPV4.to_be_bytes());
    put_record(&mut out, CRITICAL | AEAD, &AES_SIV_CMAC_256.to_be_bytes());
    put_record(&mut out, CRITICAL | END, &[]);
    out
}

fn number(kind: u16, body: &[u8]) -> Result<u16, Error> {
    let body = body.try_into().map_err(|_| Error::KeyExchange(Fault::Malformed(kind)))?;
    Ok(u16::from_be_bytes(body))
}

/// An empty list means that the server supports nothing of what was offered.
fn chosen(kind: u16, body: &[u8], offered: u16, none: Fault) -> Result<(), Error> {
    if body.is_empty() || number(kind, body)? != offered {
        return Err(Error::KeyExchange(none));
    }
    Ok(())
}

pub(crate) fn read_response(stream: &mut impl Read) -> Result<Response, Error> {
    let fault = |f| Err(Error::KeyExchange(f));
    let mut response = Response::default();
    let mut seen = [false; 8];
    let mut total = 0;
    loop {
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).map_err(|e| io_error(Step::KeyExchange, e))?;
        let kind = u16::from_be_bytes([head[0], head[1]]);
        let length = u16::from_be_bytes([head[2], head[3]]) as usize;
        total += head.len() + length;
        if total > MAX_RESPONSE {
            return fault(Fault::TooLong);
        }
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).map_err(|e| io_error(Step::KeyExchange, e))?;

        let critical = kind & CRITICAL != 0;
        let kind = kind & !CRITICAL;
        if let Some(seen) = seen.get_mut(kind as usize) {
            if *seen && kind != COOKIE {
                return fault(Fault::Duplicate(kind));
            }
            *seen = true;
        }
        match kind {
            END if body.is_empty() => break,
            NEXT_PROTOCOL => chosen(kind, &body, NTPV4, Fault::NoCommonProtocol)?,
            ERROR => return fault(Fault::ServerError(number(kind, &body)?)),
            WARNING => return fault(Fault::ServerWarning(number(kind, &body)?)),
            AEAD => chosen(kind, &body, AES_SIV_CMAC_256, Fault::NoCommonAead)?,
            COOKIE if body.is_empty() => return fault(Fault::Malformed(kind)),
            COOKIE if body.len() > MAX_COOKIE => return fault(Fault::TooLong),
            COOKIE if response.cookie.is_empty() => response.cookie = body,
            COOKIE => {}
            SERVER if (1..=MAX_NAME).contains(&body.len()) && body.iter().all(u8::is_ascii_graphic) => {
                response.server = Some(body.iter().map(|b| *b as char).collect())
            }
            PORT => match number(kind, &body)? {
                0 => return fault(Fault::Malformed(kind)),
                port => response.port = Some(port),
            },
            END | SERVER => return fault(Fault::Malformed(kind)),
            _ if critical => return fault(Fault::UnknownCritical(kind)),
            _ => {}
        }
    }
    if !seen[NEXT_PROTOCOL as usize] {
        return fault(Fault::NoCommonProtocol);
    }
    if !seen[AEAD as usize] {
        return fault(Fault::NoCommonAead);
    }
    if response.cookie.is_empty() {
        return Err(Error::NoCookie);
    }
    Ok(response)
}
