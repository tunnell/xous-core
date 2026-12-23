use std::fmt;
use std::io::ErrorKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Handshake,
    KeyExchange,
    Query,
}

/// What was wrong with the records of the key exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The server did not agree to speak `ntske/1`.
    Alpn,
    /// The connection ended before the End of Message record.
    Closed,
    TooLong,
    /// A known record had a body that it must not have.
    Malformed(u16),
    Duplicate(u16),
    UnknownCritical(u16),
    /// The Server record leads to an address that this server may not name.
    ServerAddress,
    ServerError(u16),
    ServerWarning(u16),
    NoCommonProtocol,
    NoCommonAead,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    NoRoot,
    BadRoot,
    BadName,
    Resolve(ErrorKind),
    Connect(ErrorKind),
    Handshake(rustls::Error),
    KeyExchange(Fault),
    NoCookie,
    Send(ErrorKind),
    Io(Step, ErrorKind),
    Timeout(Step),
    Malformed,
    Identifier,
    Authentication,
    Origin,
    /// A kiss code. `NTSN` is the only one reported without authentication, which it never has.
    Kiss([u8; 4]),
    Unsynchronized,
    /// The certificate does not hold at the time received.
    Certificate(rustls::Error),
    BeforeFloor,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Step::Handshake => "TLS handshake",
            Step::KeyExchange => "key exchange",
            Step::Query => "time query",
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::NoRoot => write!(f, "no root certificate configured"),
            Error::BadRoot => write!(f, "root certificate unreadable"),
            Error::BadName => write!(f, "server name invalid"),
            Error::Resolve(e) => write!(f, "name lookup: {}", e),
            Error::Connect(e) => write!(f, "connect: {}", e),
            Error::Handshake(e) => write!(f, "TLS handshake: {}", e),
            Error::KeyExchange(e) => write!(f, "key exchange: {:?}", e),
            Error::NoCookie => write!(f, "key exchange: no cookie"),
            Error::Send(e) => write!(f, "time query, send: {}", e),
            Error::Io(step, e) => write!(f, "{}: {}", step, e),
            Error::Timeout(step) => write!(f, "{}: timeout", step),
            Error::Malformed => write!(f, "answer malformed"),
            Error::Identifier => write!(f, "answer has a wrong identifier"),
            Error::Authentication => write!(f, "answer not authentic"),
            Error::Origin => write!(f, "answer to another question"),
            Error::Kiss(code) => write!(f, "server refused: {}", code.escape_ascii()),
            Error::Unsynchronized => write!(f, "server has no valid time"),
            Error::Certificate(e) => write!(f, "certificate at the time received: {}", e),
            Error::BeforeFloor => write!(f, "time received is before the build date"),
        }
    }
}

impl std::error::Error for Error {}
