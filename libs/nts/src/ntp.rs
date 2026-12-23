use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::Instant;

use aes_siv::KeyInit;
use aes_siv::siv::Aes128Siv;

use crate::ke::{Key, Session};
use crate::trust::Unchecked;
use crate::{Deadline, Error, Step};

const HEADER: usize = 48;
const VERSION_4: u8 = 4 << 3;
const MODE_CLIENT: u8 = 3;
const MODE_SERVER: u8 = 4;
const MAX_STRATUM: u8 = 15;

const UNIQUE_IDENTIFIER: u16 = 0x0104;
const NTS_COOKIE: u16 = 0x0204;
const AUTHENTICATOR: u16 = 0x0404;

const NTS_NAK: &[u8; 4] = b"NTSN";

pub(crate) struct Request {
    pub(crate) packet: Vec<u8>,
    transmit: [u8; 8],
    identifier: [u8; 32],
}

/// Anyone can send a packet, so one that is not from the server is dropped and the wait goes on.
#[derive(Debug, PartialEq)]
pub(crate) enum Refused {
    Drop(Error),
    Stop(Error),
}

/// AEAD_AES_SIV_CMAC_256. The crate names it after the AES key, which is half of the 256 bits.
pub(crate) fn seal(key: &Key, associated: &[&[u8]], plaintext: &[u8]) -> Vec<u8> {
    Aes128Siv::new(key.into()).encrypt(associated, plaintext).expect("fewer than 126 strings")
}

pub(crate) fn open(key: &Key, associated: &[&[u8]], ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
    Aes128Siv::new(key.into()).decrypt(associated, ciphertext).map_err(|_| Error::Authentication)
}

fn padded(length: usize) -> usize { (length + 3) & !3 }

pub(crate) fn put_field(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    let length = padded(body.len());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(length as u16 + 4).to_be_bytes());
    out.extend_from_slice(body);
    out.resize(out.len() + length - body.len(), 0);
}

/// Returns type, body and what follows.
pub(crate) fn take_field(rest: &[u8]) -> Option<(u16, &[u8], &[u8])> {
    let kind = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
    let length = u16::from_be_bytes(rest.get(2..4)?.try_into().ok()?) as usize;
    if length & 3 != 0 {
        return None;
    }
    Some((kind, rest.get(4..length)?, rest.get(length..)?))
}

pub(crate) fn put_authenticator(out: &mut Vec<u8>, key: &Key, nonce: &[u8; 16], plaintext: &[u8]) {
    let sealed = seal(key, &[out, nonce], plaintext);
    let mut body = Vec::new();
    body.extend_from_slice(&(nonce.len() as u16).to_be_bytes());
    body.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
    body.extend_from_slice(nonce);
    body.extend_from_slice(&sealed);
    put_field(out, AUTHENTICATOR, &body);
}

/// Returns nonce and ciphertext.
pub(crate) fn take_authenticator(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let nonce = u16::from_be_bytes(body.get(..2)?.try_into().ok()?) as usize;
    let sealed = u16::from_be_bytes(body.get(2..4)?.try_into().ok()?) as usize;
    let start = 4 + padded(nonce);
    Some((body.get(4..4 + nonce)?, body.get(start..start + sealed)?))
}

pub(crate) fn request(cookie: &[u8], c2s: &Key, random: &mut dyn FnMut(&mut [u8])) -> Request {
    let (mut transmit, mut identifier, mut nonce) = ([0u8; 8], [0u8; 32], [0u8; 16]);
    random(&mut transmit);
    random(&mut identifier);
    random(&mut nonce);
    let mut packet = vec![0u8; HEADER];
    packet[0] = VERSION_4 | MODE_CLIENT;
    packet[40..48].copy_from_slice(&transmit);
    put_field(&mut packet, UNIQUE_IDENTIFIER, &identifier);
    put_field(&mut packet, NTS_COOKIE, cookie);
    put_authenticator(&mut packet, c2s, &nonce, &[]);
    Request { packet, transmit, identifier }
}

/// Returns the server's receive and transmit timestamps.
pub(crate) fn read_answer(packet: &[u8], request: &Request, s2c: &Key) -> Result<(u64, u64), Refused> {
    let drop = |e| Err(Refused::Drop(e));
    if packet.len() < HEADER || packet[0] & 0x3f != VERSION_4 | MODE_SERVER {
        return drop(Error::Malformed);
    }
    let stratum = packet[1];
    let code: [u8; 4] = packet[12..16].try_into().unwrap();

    let mut identified = false;
    let mut authenticator = None;
    let mut rest = &packet[HEADER..];
    while !rest.is_empty() {
        let Some((kind, body, next)) = take_field(rest) else { return drop(Error::Malformed) };
        if kind == UNIQUE_IDENTIFIER {
            if identified || body != request.identifier {
                return drop(Error::Identifier);
            }
            identified = true;
        } else if kind == AUTHENTICATOR {
            authenticator = Some((&packet[..packet.len() - rest.len()], body));
            break;
        }
        rest = next;
    }
    if !identified {
        return drop(Error::Identifier);
    }
    let Some((associated, body)) = authenticator else {
        let nak = stratum == 0 && code == *NTS_NAK;
        return drop(if nak { Error::Kiss(code) } else { Error::Authentication });
    };
    let Some((nonce, sealed)) = take_authenticator(body) else { return drop(Error::Malformed) };
    open(s2c, &[associated, nonce], sealed).map_err(Refused::Drop)?;

    if packet[24..32] != request.transmit {
        return drop(Error::Origin);
    }
    if stratum == 0 {
        return Err(Refused::Stop(Error::Kiss(code)));
    }
    let timestamp = |at: usize| u64::from_be_bytes(packet[at..at + 8].try_into().unwrap());
    let (received, sent) = (timestamp(32), timestamp(40));
    if packet[0] >> 6 == 3 || stratum > MAX_STRATUM || sent == 0 {
        return Err(Refused::Stop(Error::Unsynchronized));
    }
    Ok((received, sent))
}

fn bind(server: &SocketAddr, random: &mut dyn FnMut(&mut [u8])) -> io::Result<UdpSocket> {
    let mut tries = 0;
    loop {
        let mut port = [0u8; 2];
        random(&mut port);
        let port = u16::from_be_bytes(port) | 0xc000;
        let bound = match server {
            SocketAddr::V4(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)),
            SocketAddr::V6(_) => UdpSocket::bind((Ipv6Addr::UNSPECIFIED, port)),
        };
        tries += 1;
        if bound.is_ok() || tries == 5 {
            return bound;
        }
    }
}

pub(crate) fn query(
    session: &Session,
    random: &mut dyn FnMut(&mut [u8]),
    deadline: &Deadline,
) -> Result<Unchecked, Error> {
    let request = request(&session.cookie, &session.c2s, random);
    let socket = bind(&session.server, random).map_err(|e| Error::Send(e.kind()))?;
    let end = Deadline {
        limits: deadline.limits,
        end: Instant::now() + deadline.io().ok_or(Error::Timeout(Step::Query))?,
    };
    let sent = Instant::now();
    socket.send_to(&request.packet, session.server).map_err(|e| Error::Send(e.kind()))?;

    let mut why = Error::Timeout(Step::Query);
    let mut buffer = vec![0u8; request.packet.len() + 1024];
    while let Some(left) = end.io() {
        socket.set_read_timeout(Some(left)).map_err(|e| Error::Io(Step::Query, e.kind()))?;
        let length = match socket.recv_from(&mut buffer) {
            Ok((length, _)) => length,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Io(Step::Query, e.kind())),
        };
        let received = Instant::now();
        match read_answer(&buffer[..length], &request, &session.s2c) {
            Ok((server_received, server_sent)) => {
                let round_trip = received.duration_since(sent);
                return Ok(Unchecked::new(server_received, server_sent, round_trip, received));
            }
            Err(Refused::Drop(e)) => why = e,
            Err(Refused::Stop(e)) => return Err(e),
        }
    }
    Err(why)
}
