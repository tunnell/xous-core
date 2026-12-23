use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use aes_siv::aead::{Aead, KeyInit, Payload};
use aes_siv::{Aes128SivAead, Nonce};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{CertificateError, ServerConfig, ServerConnection, Stream};

use crate::ke::{Response, read_response, request as ke_request, resolve, target};
use crate::ntp::{
    Refused, Request, open, put_authenticator, put_field, read_answer, request, seal, take_authenticator,
    take_field,
};
use crate::trust::{Trust, Unchecked};
use crate::{Deadline, Error, Fault, Limits, Step, Time, ask};

const ROOT: &[u8] = include_bytes!("../testdata/root.der");
const UNKNOWN_ROOT: &[u8] = include_bytes!("../testdata/unknown-root.der");
const INTERMEDIATE: &[u8] = include_bytes!("../testdata/intermediate.der");
const LEAF: &[u8] = include_bytes!("../testdata/leaf.der");
const OTHER_NAME: &[u8] = include_bytes!("../testdata/other-name.der");
const LEAF_KEY: &[u8] = include_bytes!("../testdata/leaf.key.der");
const WRONG_KEY: &[u8] = include_bytes!("../testdata/wrong.key.der");

const YEAR_2025: u64 = 1_735_689_600;
const YEAR_2026: u64 = 1_767_225_600;
const YEAR_2027: u64 = 1_798_761_600;
const YEAR_2038: u64 = 2_145_916_800;
const YEAR_2041: u64 = 2_240_611_200;

const LIMITS: Limits = Limits {
    connect: Duration::from_millis(1000),
    io: Duration::from_millis(1000),
    total: Duration::from_millis(3000),
};

fn random(buf: &mut [u8]) { File::open("/dev/urandom").unwrap().read_exact(buf).unwrap() }

fn hex(s: &str) -> Vec<u8> {
    let digits: Vec<u8> = s.chars().filter_map(|c| c.to_digit(16)).map(|d| d as u8).collect();
    digits.chunks(2).map(|d| d[0] << 4 | d[1]).collect()
}

// AES-SIV

#[test]
fn siv_rfc5297_a1() {
    let key = hex("fffefdfc fbfaf9f8 f7f6f5f4 f3f2f1f0 f0f1f2f3 f4f5f6f7 f8f9fafb fcfdfeff");
    let associated = hex("10111213 14151617 18191a1b 1c1d1e1f 20212223 24252627");
    let plaintext = hex("11223344 55667788 99aabbcc ddee");
    let sealed = hex("85632d07 c6e8f37f 950acd32 0a2ecc93 40c02b96 90c4dc04 daef7f6a fe5c");
    let key = key.as_slice().try_into().unwrap();
    assert_eq!(seal(key, &[&associated], &plaintext), sealed);
    assert_eq!(open(key, &[&associated], &sealed), Ok(plaintext));
}

#[test]
fn siv_rfc5297_a2_with_nonce() {
    let key = hex("7f7e7d7c 7b7a7978 77767574 73727170 40414243 44454647 48494a4b 4c4d4e4f");
    let ad1 =
        hex("00112233 44556677 8899aabb ccddeeff deaddada deaddada ffeeddcc bbaa9988 77665544 33221100");
    let ad2 = hex("10203040 50607080 90a0");
    let nonce = hex("09f91102 9d74e35b d84156c5 635688c0");
    let plaintext = b"this is some plaintext to encrypt using SIV-AES";
    let sealed = hex(
        "7bdb6e3b 432667eb 06f4d14b ff2fbd0f cb900f2f ddbe4043 26601965 c889bf17 dba77ceb 094fa663 b7a3f748 \
         ba8af829 ea64ad54 4a272e9c 485b62a3 fd5c0d",
    );
    let key = key.as_slice().try_into().unwrap();
    assert_eq!(seal(key, &[&ad1, &ad2, &nonce], plaintext), sealed);
    let mut bad = sealed.clone();
    bad[20] ^= 1;
    assert_eq!(open(key, &[&ad1, &ad2, &nonce], &bad), Err(Error::Authentication));
    assert_eq!(open(key, &[&ad1, &ad2, &nonce], &sealed[..15]), Err(Error::Authentication));
}

// records

const AGREED: &[u8] = &[0x80, 1, 0, 2, 0, 0, 0x80, 4, 0, 2, 0, 15];
const ONE_COOKIE: &[u8] = &[0, 5, 0, 4, 1, 2, 3, 4];
const END: &[u8] = &[0x80, 0, 0, 0];

fn read(parts: &[&[u8]]) -> Result<Response, Error> { read_response(&mut parts.concat().as_slice()) }

#[test]
fn records_request() {
    assert_eq!(ke_request(), [0x80, 1, 0, 2, 0, 0, 0x80, 4, 0, 2, 0, 15, 0x80, 0, 0, 0]);
}

#[test]
fn records_accepted() {
    let cookie = vec![1, 2, 3, 4];
    let plain = Response { cookie: cookie.clone(), server: None, port: None };
    assert_eq!(read(&[AGREED, ONE_COOKIE, END]), Ok(plain));
    let full = Response { cookie, server: Some("a.test".into()), port: Some(4123) };
    let second_cookie = &[0, 5, 0, 1, 9];
    let server = b"\x80\x06\x00\x06a.test";
    let port = &[0x80, 7, 0, 2, 0x10, 0x1b];
    let unknown = &[0x40, 0, 0, 3, 7, 7, 7];
    assert_eq!(read(&[unknown, server, AGREED, ONE_COOKIE, second_cookie, port, END, b"after"]), Ok(full));
}

#[test]
fn records_refused() {
    let cases: &[(&[&[u8]], Error)] = &[
        (&[AGREED, END], Error::NoCookie),
        (&[ONE_COOKIE, END], Error::KeyExchange(Fault::NoCommonProtocol)),
        (&[&AGREED[..6], ONE_COOKIE, END], Error::KeyExchange(Fault::NoCommonAead)),
        (&[&[0x80, 1, 0, 0]], Error::KeyExchange(Fault::NoCommonProtocol)),
        (&[&[0x80, 1, 0, 2, 0, 1]], Error::KeyExchange(Fault::NoCommonProtocol)),
        (&[&[0x80, 4, 0, 0]], Error::KeyExchange(Fault::NoCommonAead)),
        (&[&[0x80, 4, 0, 2, 0, 16]], Error::KeyExchange(Fault::NoCommonAead)),
        (&[&[0x80, 4, 0, 4, 0, 15, 0, 16]], Error::KeyExchange(Fault::Malformed(4))),
        (&[&[0x80, 2, 0, 2, 0, 1]], Error::KeyExchange(Fault::ServerError(1))),
        (&[&[0x80, 3, 0, 2, 0, 9]], Error::KeyExchange(Fault::ServerWarning(9))),
        (&[&[0x80, 2, 0, 1, 0]], Error::KeyExchange(Fault::Malformed(2))),
        (&[&[0x80, 0, 0, 1, 0]], Error::KeyExchange(Fault::Malformed(0))),
        (&[&[0, 5, 0, 0]], Error::KeyExchange(Fault::Malformed(5))),
        (&[&[0, 6, 0, 0]], Error::KeyExchange(Fault::Malformed(6))),
        (&[&[0, 6, 0, 2, b'a', 0]], Error::KeyExchange(Fault::Malformed(6))),
        (&[&[0, 7, 0, 2, 0, 0]], Error::KeyExchange(Fault::Malformed(7))),
        (&[&[0, 7, 0, 3, 0, 0, 1]], Error::KeyExchange(Fault::Malformed(7))),
        (&[&[0x80, 8, 0, 0]], Error::KeyExchange(Fault::UnknownCritical(8))),
        (&[&[0xff, 0xff, 0, 0]], Error::KeyExchange(Fault::UnknownCritical(0x7fff))),
        (&[AGREED, AGREED], Error::KeyExchange(Fault::Duplicate(1))),
        (&[&[0, 7, 0, 2, 0, 1, 0, 7, 0, 2, 0, 1]], Error::KeyExchange(Fault::Duplicate(7))),
        (&[&[0, 5, 0xff, 0xff]], Error::KeyExchange(Fault::TooLong)),
    ];
    for (parts, error) in cases {
        assert_eq!(read(parts).as_ref(), Err(error), "{:02x?}", parts);
    }
    let endless = ONE_COOKIE.repeat(10_000);
    assert_eq!(read(&[AGREED, &endless]), Err(Error::KeyExchange(Fault::TooLong)));
}

#[test]
fn records_long() {
    let cookie = |length: u16| [&[0, 5][..], &length.to_be_bytes(), &vec![7; length as usize]].concat();
    let eight = cookie(1024).repeat(8);
    assert_eq!(read(&[AGREED, &eight, END]).unwrap().cookie, [7; 1024]);
    let error = Error::KeyExchange(Fault::TooLong);
    assert_eq!(read(&[AGREED, &cookie(1025), END]), Err(error.clone()));

    let filler = |length: u16| [&[0x40, 0][..], &length.to_be_bytes(), &vec![0; length as usize]].concat();
    let rest = (65536 - AGREED.len() - ONE_COOKIE.len() - END.len() - 4) as u16;
    assert!(read(&[AGREED, ONE_COOKIE, &filler(rest), END]).is_ok());
    assert_eq!(read(&[AGREED, ONE_COOKIE, &filler(rest + 1), END]), Err(error));

    let name = |length: u16| [&[0, 6][..], &length.to_be_bytes(), &vec![b'a'; length as usize]].concat();
    assert!(read(&[AGREED, ONE_COOKIE, &name(253), END]).is_ok());
    assert_eq!(read(&[AGREED, ONE_COOKIE, &name(254), END]), Err(Error::KeyExchange(Fault::Malformed(6))));
}

#[test]
fn records_truncated() {
    let whole = [AGREED, ONE_COOKIE, END].concat();
    for length in 0..whole.len() {
        assert_eq!(read(&[&whole[..length]]), Err(Error::KeyExchange(Fault::Closed)), "{}", length);
    }
}

// packets

#[test]
fn fields() {
    let mut out = Vec::new();
    put_field(&mut out, 0x0204, &[1, 2, 3, 4, 5]);
    assert_eq!(out, [2, 4, 0, 12, 1, 2, 3, 4, 5, 0, 0, 0]);
    out.extend_from_slice(&[9, 9]);
    assert_eq!(take_field(&out), Some((0x0204, &[1, 2, 3, 4, 5, 0, 0, 0][..], &[9, 9][..])));
    for length in 0..12 {
        assert_eq!(take_field(&out[..length]), None, "{}", length);
    }
    for bad in [0u8, 3, 5, 255] {
        assert_eq!(take_field(&[1, 4, 0, bad, 0, 0, 0, 0]), None);
    }
}

#[test]
fn authenticators() {
    let mut out = vec![7; 8];
    put_authenticator(&mut out, &[1; 32], &[2; 16], &[]);
    assert_eq!(out.len(), 48);
    assert_eq!(out[8..16], [4, 4, 0, 40, 0, 16, 0, 16]);
    let (nonce, sealed) = take_authenticator(&out[12..]).unwrap();
    assert_eq!((nonce, sealed.len()), (&[2; 16][..], 16));
    for length in 12..48 {
        assert_eq!(take_authenticator(&out[12..length]), None, "{}", length);
    }
    assert_eq!(take_authenticator(&[0xff; 40]), None);
    let short_nonce = [0, 1, 0, 2, 5, 0, 0, 0, 6, 7, 0, 0];
    assert_eq!(take_authenticator(&short_nonce), Some((&[5][..], &[6, 7][..])));
}

#[test]
fn request_layout() {
    let made = request(&[3; 101], &[1; 32], &mut random).packet;
    assert_eq!(made.len(), 128 + 104);
    assert_eq!((made[0], &made[1..40]), (0x23, &[0; 39][..]));
    assert_eq!(made[48..52], [1, 4, 0, 36]);
    assert_eq!(made[84..88], [2, 4, 0, 108]);
    assert_eq!(made[88 + 101..192], [0; 3]);
    assert_eq!(made[192..200], [4, 4, 0, 40, 0, 16, 0, 16]);
    let again = request(&[3; 101], &[1; 32], &mut random).packet;
    assert!(
        made[40..48] != again[40..48] && made[52..84] != again[52..84] && made[200..216] != again[200..216]
    );
}

fn ntp(unix: u64) -> u64 { (unix + 2_208_988_800) << 32 }

struct Answer {
    header: [u8; 48],
    identifier: Vec<u8>,
}

impl Answer {
    fn new(request: &[u8], unix: u64) -> Self {
        let mut header = [0u8; 48];
        header[0] = 0x24;
        header[1] = 1;
        header[24..32].copy_from_slice(&request[40..48]);
        header[32..40].copy_from_slice(&ntp(unix).to_be_bytes());
        header[40..48].copy_from_slice(&ntp(unix).to_be_bytes());
        Answer { header, identifier: request[48..84].to_vec() }
    }

    fn plain(&self) -> Vec<u8> { [&self.header[..], &self.identifier].concat() }

    fn sealed(&self, key: &[u8; 32]) -> Vec<u8> {
        let mut out = self.plain();
        let new_cookie = [&[2, 4, 0, 104][..], &[8; 100]].concat();
        let nonce = [6u8; 16];
        let sealed = Aes128SivAead::new(key.into())
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: &new_cookie, aad: &out })
            .unwrap();
        out.extend_from_slice(&[4, 4, 0, 144, 0, 16, 0, 120]);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        out
    }
}

fn asked() -> Request { request(&[3; 100], &[1; 32], &mut random) }

fn changed(change: impl Fn(&mut Answer)) -> Result<(u64, u64), Refused> {
    let request = asked();
    let mut answer = Answer::new(&request.packet, YEAR_2027);
    change(&mut answer);
    read_answer(&answer.sealed(&[2; 32]), &request, &[2; 32])
}

#[test]
fn answer_accepted() {
    assert_eq!(changed(|_| ()), Ok((ntp(YEAR_2027), ntp(YEAR_2027))));
}

#[test]
fn answer_refused() {
    let drop = |e| Err(Refused::Drop(e));
    let stop = |e| Err(Refused::Stop(e));
    assert_eq!(changed(|a| a.header[0] = 0x23), drop(Error::Malformed));
    assert_eq!(changed(|a| a.header[0] = 0x1c), drop(Error::Malformed));
    assert_eq!(changed(|a| a.identifier[4] ^= 1), drop(Error::Identifier));
    assert_eq!(changed(|a| a.identifier.clear()), drop(Error::Identifier));
    assert_eq!(changed(|a| a.identifier = a.identifier.repeat(2)), drop(Error::Identifier));
    assert_eq!(changed(|a| a.header[24] ^= 1), drop(Error::Origin));
    assert_eq!(changed(|a| a.header[0] = 0xe4), stop(Error::Unsynchronized));
    assert_eq!(changed(|a| a.header[1] = 16), stop(Error::Unsynchronized));
    assert_eq!(changed(|a| a.header[40..].fill(0)), stop(Error::Unsynchronized));
    let kiss = |a: &mut Answer| {
        a.header[0] = 0xe4;
        a.header[1] = 0;
        a.header[12..16].copy_from_slice(b"RATE");
    };
    assert_eq!(changed(kiss), stop(Error::Kiss(*b"RATE")));
}

#[test]
fn answer_tampered_anywhere() {
    let request = asked();
    let whole = Answer::new(&request.packet, YEAR_2027).sealed(&[2; 32]);
    for at in 0..whole.len() {
        let mut bad = whole.clone();
        bad[at] ^= 1;
        assert!(matches!(read_answer(&bad, &request, &[2; 32]), Err(Refused::Drop(_))), "{}", at);
        let cut = read_answer(&whole[..at], &request, &[2; 32]);
        assert!(matches!(cut, Err(Refused::Drop(_))), "{}", at);
    }
    assert_eq!(read_answer(&whole, &request, &[1; 32]), Err(Refused::Drop(Error::Authentication)));
}

#[test]
fn answer_without_authenticator() {
    let request = asked();
    let mut answer = Answer::new(&request.packet, YEAR_2027);
    let read = |a: &Answer| read_answer(&a.plain(), &request, &[2; 32]);
    assert_eq!(read(&answer), Err(Refused::Drop(Error::Authentication)));
    answer.header[1] = 0;
    answer.header[12..16].copy_from_slice(b"DENY");
    assert_eq!(read(&answer), Err(Refused::Drop(Error::Authentication)));
    answer.header[12..16].copy_from_slice(b"NTSN");
    assert_eq!(read(&answer), Err(Refused::Drop(Error::Kiss(*b"NTSN"))));
}

// whole exchanges with a made-up server

struct Server {
    leaf: &'static [u8],
    key: &'static [u8],
    alpn: &'static [&'static [u8]],
    server_record: &'static [u8],
}

const SERVER: Server = Server { leaf: LEAF, key: LEAF_KEY, alpn: &[b"ntske/1"], server_record: &[] };

type Session = (ServerConnection, TcpStream);

impl Server {
    fn config(&self) -> ServerConfig {
        let mut config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(self.leaf), CertificateDer::from(INTERMEDIATE)],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(self.key)),
            )
            .unwrap();
        config.alpn_protocols = self.alpn.iter().map(|name| name.to_vec()).collect();
        config
    }

    fn accept(&self, listener: &TcpListener) -> Result<Session, std::io::Error> {
        let mut tls = ServerConnection::new(Arc::new(self.config())).unwrap();
        let (mut tcp, _) = listener.accept()?;
        tls.complete_io(&mut tcp)?;
        let mut request = [0; 16];
        Stream::new(&mut tls, &mut tcp).read_exact(&mut request)?;
        assert_eq!(request, [0x80, 1, 0, 2, 0, 0, 0x80, 4, 0, 2, 0, 15, 0x80, 0, 0, 0]);
        Ok((tls, tcp))
    }

    /// Runs the key exchange, checks the question and sends the packets that `answers` makes from it and from
    /// the key for the answer.
    fn run(
        self,
        roots: &[&[u8]],
        floor: u64,
        answers: impl FnOnce(&[u8], &[u8; 32]) -> Vec<Vec<u8>> + Send + 'static,
    ) -> Result<Time, Error> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let Ok((mut tls, mut tcp)) = self.accept(&listener) else { return };
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let port = udp.local_addr().unwrap().port().to_be_bytes();
            let cookie = [&[0, 5, 0, 100][..], &[5; 100]].concat();
            let records = [AGREED, &cookie, self.server_record, &[0, 7, 0, 2], &port, END].concat();
            Stream::new(&mut tls, &mut tcp).write_all(&records).unwrap();
            let label = b"EXPORTER-network-time-security";
            let from_client: [u8; 32] =
                tls.export_keying_material([0; 32], label, Some(b"\x00\x00\x00\x0f\x00")).unwrap();
            let to_client: [u8; 32] =
                tls.export_keying_material([0; 32], label, Some(b"\x00\x00\x00\x0f\x01")).unwrap();

            let mut question = [0; 1000];
            let (length, from) = udp.recv_from(&mut question).unwrap();
            assert_eq!(length, 228);
            assert_eq!(question[84..88], [2, 4, 0, 104]);
            assert_eq!(question[88..188], [5; 100]);
            let opened = Aes128SivAead::new(&from_client.into()).decrypt(
                Nonce::from_slice(&question[196..212]),
                Payload { msg: &question[212..228], aad: &question[..188] },
            );
            assert_eq!(opened, Ok(vec![]));
            for packet in answers(&question[..length], &to_client) {
                udp.send_to(&packet, from).unwrap();
            }
        });
        let result = ask("localhost", port, roots, floor, &mut random, LIMITS);
        server.join().unwrap();
        result
    }

    fn at(self, unix: u64, floor: u64) -> Result<Time, Error> {
        self.run(&[ROOT], floor, move |question, key| vec![Answer::new(question, unix).sealed(key)])
    }
}

fn close_to(time: Result<Time, Error>, unix: u64) {
    let time = time.unwrap();
    assert!(time.round_trip() < LIMITS.io);
    let now = time.now();
    assert!(now >= Duration::from_secs(unix) && now < Duration::from_secs(unix + 2), "{:?}", now);
}

#[test]
fn exchange() { close_to(SERVER.at(YEAR_2027, YEAR_2026), YEAR_2027); }

#[test]
fn exchange_with_server_record() {
    let server = Server { server_record: b"\x00\x06\x00\x09127.0.0.1", ..SERVER };
    close_to(server.at(YEAR_2027, YEAR_2026), YEAR_2027);
}

#[test]
fn exchange_after_2036() {
    close_to(SERVER.at(YEAR_2038, YEAR_2027), YEAR_2038);
    close_to(SERVER.at(YEAR_2038 + 9, YEAR_2038), YEAR_2038 + 9);
}

#[test]
fn exchange_on_a_small_stack() {
    let run = || close_to(SERVER.at(YEAR_2027, YEAR_2026), YEAR_2027);
    thread::Builder::new().stack_size(128 * 1024).spawn(run).unwrap().join().unwrap();
}

#[test]
fn forged_packets_do_not_end_the_wait() {
    let time = SERVER.run(&[ROOT], YEAR_2026, |question, key| {
        let good = Answer::new(question, YEAR_2027);
        let mut kiss = Answer::new(question, YEAR_2027);
        kiss.header[1] = 0;
        kiss.header[12..16].copy_from_slice(b"NTSN");
        let nak = kiss.plain();
        kiss.identifier[4] ^= 1;
        let mut tampered = good.sealed(key);
        tampered[43] ^= 1;
        vec![vec![], vec![0; 9], kiss.plain(), nak, tampered, good.sealed(key)]
    });
    close_to(time, YEAR_2027);
}

fn only(make: fn(&mut Answer), key_change: u8) -> Result<Time, Error> {
    SERVER.run(&[ROOT], YEAR_2026, move |question, key| {
        let mut answer = Answer::new(question, YEAR_2027);
        make(&mut answer);
        let mut key = *key;
        key[0] ^= key_change;
        vec![answer.sealed(&key)]
    })
}

#[test]
fn wrong_answers() {
    assert_eq!(only(|a| a.identifier[4] ^= 1, 0).unwrap_err(), Error::Identifier);
    assert_eq!(only(|_| (), 1).unwrap_err(), Error::Authentication);
    assert_eq!(only(|a| a.header[24] ^= 1, 0).unwrap_err(), Error::Origin);
    let kiss = |a: &mut Answer| {
        a.header[1] = 0;
        a.header[12..16].copy_from_slice(b"DENY");
    };
    assert_eq!(only(kiss, 0).unwrap_err(), Error::Kiss(*b"DENY"));
}

#[test]
fn half_the_round_trip() {
    let trust = Trust::new("localhost", &[ROOT]).unwrap();
    let chain = [CertificateDer::from(LEAF), CertificateDer::from(INTERMEDIATE)];
    let time = |held: u64, round_trip, floor| {
        let sent = ntp(YEAR_2027);
        let round_trip = Duration::from_secs(round_trip);
        trust.check(Unchecked::new(sent - (held << 32), sent, round_trip, Instant::now()), &chain, floor)
    };
    close_to_second(time(0, 6, YEAR_2026), YEAR_2027 + 3);
    close_to_second(time(2, 6, YEAR_2026), YEAR_2027 + 2);
    close_to_second(time(9, 6, YEAR_2026), YEAR_2027);
    assert!(time(0, 6, u64::MAX).is_err());
}

fn close_to_second(time: Result<Time, Error>, unix: u64) {
    assert_eq!(time.unwrap().now().as_secs(), unix);
}

#[test]
fn server_record_leads_no_further_inside() {
    let addr = |ip: &str| std::net::SocketAddr::new(ip.parse().unwrap(), 123);
    let refused = Err(Error::KeyExchange(Fault::ServerAddress));
    let public = "192.0.2.1 100.63.0.1 100.128.0.1 2001:db8::1 ::ffff:192.0.2.1 64:ff9b::192.0.2.1";
    let private = "10.0.0.1 172.16.0.1 192.168.1.1 169.254.1.1 100.64.0.1 100.127.255.254 198.18.0.1 fd00::1 \
                   fe80::1 fec0::1 ::ffff:10.0.0.1 ::ffff:100.64.0.1 ::10.0.0.1 64:ff9b::10.0.0.1 \
                   64:ff9b:1::1 2002:a00:1::1";
    let here = "127.0.0.2 0.0.0.0 0.0.0.1 255.255.255.255 240.0.0.1 224.0.1.1 ::1 :: ff02::1 \
                ::ffff:127.0.0.1 ::ffff:0.0.0.0 ::127.0.0.1 64:ff9b::127.0.0.1 2002:7f00:1::1";
    let groups = [public, private, here];
    for (inside, group) in groups.iter().enumerate() {
        for ip in group.split_whitespace() {
            for (allowed, peer) in ["192.0.2.9", "10.0.0.9", "127.0.0.1"].iter().enumerate() {
                let expected = if inside <= allowed { Ok(addr(ip)) } else { refused.clone() };
                assert_eq!(target([addr(ip)], addr(peer).ip()), expected, "{} {}", ip, peer);
            }
        }
    }
    let found = [addr("127.0.0.1"), addr("192.0.2.1")];
    assert_eq!(target(found, addr("192.0.2.9").ip()), Ok(addr("192.0.2.1")));
}

#[test]
fn slow_name_lookup() {
    let start = Instant::now();
    let deadline = Deadline::new(Limits { total: Duration::from_millis(200), ..LIMITS });
    let lookup = || {
        thread::sleep(Duration::from_secs(5));
        Ok(vec![].into_iter())
    };
    let error = resolve(lookup, &deadline).unwrap_err();
    assert_eq!(error, Error::Resolve(std::io::ErrorKind::TimedOut));
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn certificate_outside_its_dates() {
    let expired = rustls::Error::InvalidCertificate(CertificateError::Expired);
    let early = rustls::Error::InvalidCertificate(CertificateError::NotValidYet);
    assert_eq!(SERVER.at(YEAR_2041, YEAR_2026).unwrap_err(), Error::Certificate(expired));
    assert_eq!(SERVER.at(YEAR_2025, YEAR_2025).unwrap_err(), Error::Certificate(early));
}

#[test]
fn certificate_for_another_name() {
    let server = Server { leaf: OTHER_NAME, ..SERVER };
    let error = rustls::Error::InvalidCertificate(CertificateError::NotValidForName);
    assert_eq!(server.at(YEAR_2027, YEAR_2026).unwrap_err(), Error::Certificate(error));
}

#[test]
fn unknown_root() {
    let result = SERVER
        .run(&[UNKNOWN_ROOT], YEAR_2026, |question, key| vec![Answer::new(question, YEAR_2027).sealed(key)]);
    let error = rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer);
    assert_eq!(result.unwrap_err(), Error::Certificate(error));
}

#[test]
fn time_before_the_floor() {
    assert_eq!(SERVER.at(YEAR_2027 - 1, YEAR_2027).unwrap_err(), Error::BeforeFloor);
}

#[test]
fn handshake_with_another_key() {
    let server = Server { key: WRONG_KEY, ..SERVER };
    let error = rustls::Error::InvalidCertificate(CertificateError::BadSignature);
    assert_eq!(server.at(YEAR_2027, YEAR_2026).unwrap_err(), Error::Handshake(error));
}

#[test]
fn other_protocol() {
    let server = Server { alpn: &[b"http/1.1"], ..SERVER };
    assert!(matches!(server.at(YEAR_2027, YEAR_2026), Err(Error::Handshake(_))));
    let server = Server { alpn: &[], ..SERVER };
    assert_eq!(server.at(YEAR_2027, YEAR_2026).unwrap_err(), Error::KeyExchange(Fault::Alpn));
}

#[test]
fn silent_after_the_key_exchange() {
    let start = Instant::now();
    let result = SERVER.run(&[ROOT], YEAR_2026, |_, _| vec![]);
    assert_eq!(result.unwrap_err(), Error::Timeout(Step::Query));
    assert!(start.elapsed() < LIMITS.total);
}

/// Runs `serve` on the server's side of the TCP connection and returns how `ask` failed.
fn broken(serve: impl FnOnce(TcpListener) + Send + 'static) -> Error {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || serve(listener));
    let start = Instant::now();
    let error = ask("localhost", port, &[ROOT], YEAR_2026, &mut random, LIMITS).unwrap_err();
    assert!(start.elapsed() < LIMITS.total + Duration::from_millis(500));
    server.join().unwrap();
    error
}

#[test]
fn silent_in_the_handshake() {
    let error = broken(|listener| {
        let mut tcp = listener.accept().unwrap().0;
        tcp.read_to_end(&mut Vec::new()).ok();
    });
    assert_eq!(error, Error::Timeout(Step::Handshake));
}

#[test]
fn close_notify_in_the_handshake() {
    let error = broken(|listener| {
        let mut tcp = listener.accept().unwrap().0;
        tcp.write_all(&[0x15, 3, 3, 0, 2, 1, 0]).unwrap();
        tcp.read_to_end(&mut Vec::new()).ok();
    });
    assert_eq!(error, Error::Io(Step::Handshake, std::io::ErrorKind::UnexpectedEof));
}

#[test]
fn fatal_alert_in_the_handshake() {
    let error = broken(|listener| {
        let mut tcp = listener.accept().unwrap().0;
        tcp.write_all(&[0x15, 3, 3, 0, 2, 2, 40]).unwrap();
        tcp.read_to_end(&mut Vec::new()).ok();
    });
    assert_eq!(
        error,
        Error::Handshake(rustls::Error::AlertReceived(rustls::AlertDescription::HandshakeFailure))
    );
}

/// The error record travels in one segment with the server's Finished and a close_notify; it must not be
/// lost.
#[test]
fn answer_in_the_flight_of_the_handshake() {
    let error = broken(|listener| {
        let mut config = SERVER.config();
        config.send_half_rtt_data = true;
        let mut tls = ServerConnection::new(Arc::new(config)).unwrap();
        let mut tcp = listener.accept().unwrap().0;
        while !tls.wants_write() {
            tls.read_tls(&mut tcp).unwrap();
            tls.process_new_packets().unwrap();
        }
        tls.writer().write_all(&[0x80, 2, 0, 2, 0, 7]).unwrap();
        tls.send_close_notify();
        let mut flight = Vec::new();
        while tls.wants_write() {
            tls.write_tls(&mut flight).unwrap();
        }
        tcp.write_all(&flight).unwrap();
        tcp.read_to_end(&mut Vec::new()).ok();
    });
    assert_eq!(error, Error::KeyExchange(Fault::ServerError(7)));
}

#[test]
fn slow_handshake() {
    let error = broken(|listener| {
        let mut tcp = listener.accept().unwrap().0;
        tcp.write_all(&[0x16, 3, 3, 0x40, 0, 2, 0, 0x3f, 0xfc]).unwrap();
        while tcp.write_all(&[3]).is_ok() {
            thread::sleep(Duration::from_millis(200));
        }
    });
    assert_eq!(error, Error::Timeout(Step::Handshake));
}

#[test]
fn closed_in_the_handshake() {
    let error = broken(|listener| {
        let mut tcp = listener.accept().unwrap().0;
        let mut head = [0; 5];
        tcp.read_exact(&mut head).unwrap();
        let hello = u16::from_be_bytes([head[3], head[4]]) as usize;
        tcp.read_exact(&mut vec![0; hello]).unwrap();
    });
    assert_eq!(error, Error::Io(Step::Handshake, std::io::ErrorKind::UnexpectedEof));
}

#[test]
fn closed_in_the_key_exchange() {
    let error = broken(|listener| {
        let (mut tls, mut tcp) = SERVER.accept(&listener).unwrap();
        Stream::new(&mut tls, &mut tcp).write_all(AGREED).unwrap();
    });
    assert_eq!(error, Error::KeyExchange(Fault::Closed));
}

/// Each read succeeds within its own limit, so that only the overall one can end this.
#[test]
fn slow_key_exchange() {
    let error = broken(|listener| {
        let (mut tls, mut tcp) = SERVER.accept(&listener).unwrap();
        while Stream::new(&mut tls, &mut tcp).write_all(ONE_COOKIE).is_ok() {
            thread::sleep(Duration::from_millis(200));
        }
    });
    assert_eq!(error, Error::Timeout(Step::KeyExchange));
}

#[test]
fn nobody_listens() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let error = ask("localhost", port, &[ROOT], 0, &mut random, LIMITS).unwrap_err();
    assert_eq!(error, Error::Connect(std::io::ErrorKind::ConnectionRefused));
}

#[test]
fn unusable_arguments() {
    let ask = |name: &str, roots: &[&[u8]]| ask(name, 1, roots, 0, &mut random, LIMITS).unwrap_err();
    assert_eq!(ask("localhost", &[]), Error::NoRoot);
    assert_eq!(ask("localhost", &[b"no certificate"]), Error::BadRoot);
    assert_eq!(ask("not a name", &[ROOT]), Error::BadName);
}

/// `NTS_TEST_SERVER` is "host port root.der"; the certificate must be for that host.
#[test]
#[ignore = "needs a server, see the doc comment"]
fn real_server() {
    let setting = std::env::var("NTS_TEST_SERVER").expect("NTS_TEST_SERVER is not set");
    let [host, port, root] = setting.split(' ').collect::<Vec<_>>()[..] else { panic!("three words") };
    let root = std::fs::read(root).unwrap();
    let time = ask(host, port.parse().unwrap(), &[&root], YEAR_2026, &mut random, LIMITS).unwrap();
    let here = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let off = time.now().as_secs_f64() - here.as_secs_f64();
    println!("off by {:.6} s, round trip {:?}", off, time.round_trip());
    assert!(off.abs() < 1.0);
}
