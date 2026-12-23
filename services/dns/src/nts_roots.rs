/// DER certificates that may vouch for `time::NTS_SERVER`. Without one, NTS always fails.
// ISRG Root X1, SHA-256 96bcec06264976f37460779acf28c5a7cfe8a3c0aae11a8ffcee05c0bddf08c6
pub(crate) const ROOTS: &[&[u8]] = &[include_bytes!("isrg-root-x1.der")];
