//! The servers a computer places machines on, checked before anything is placed there: whether
//! the server answers at all ([`reach`], a TCP connection and how long it took), and what it
//! answers as: a Proxmox VE API that accepts a sign-in and has the nodes, storages and bridges a
//! placement needs ([`proxmox`]), an ESXi host's SSH ([`esxi`]), an XCP-ng host's API (XAPI) that
//! accepts a sign-in and has the storage repository and uplink network a placement needs
//! ([`xcpng`]).
//!
//! Each finding is typed; how it is put to a user, and what they are told to fix, is the caller's.

use std::time::{Duration, Instant};

use isothrum_runner::tls::{Fingerprint, Refusal, Tls, Trust, chain};
use tokio::net::TcpStream;

/// `From<NoBody>` for a module's call error, whose `Status`, `Certificate` and `Other` cases
/// are [`NoBody`]'s.
macro_rules! from_no_body {
    ($error:ident) => {
        impl From<super::NoBody> for $error {
            fn from(no: super::NoBody) -> $error {
                match no {
                    super::NoBody::Status(status) => $error::Status(status),
                    super::NoBody::Certificate(refusal) => $error::Certificate(refusal),
                    super::NoBody::Other(why) => $error::Other(why),
                }
            }
        }
    };
}

pub mod esxi;
pub mod proxmox;
pub mod ssh;
pub mod xcpng;

/// How long a server may take to accept a connection, or to answer once connected.
pub const REACH_TIMEOUT: Duration = Duration::from_secs(6);

/// A host as it goes in a URL: an IPv6 address in brackets.
#[must_use]
pub fn host_for_url(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

/// Why a server couldn't be reached.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Unreachable {
    /// The connection was refused or failed (name not resolved, no route): why.
    #[error("can't reach {host}:{port}: {why}")]
    Failed {
        /// The host asked.
        host: String,
        /// The port asked.
        port: u16,
        /// Why, as the system said it.
        why: String,
    },
    /// Nothing answered within the time given.
    #[error("timed out reaching {host}:{port}")]
    TimedOut {
        /// The host asked.
        host: String,
        /// The port asked.
        port: u16,
    },
}

/// A connection to `host:port`, and how long it took to accept it, within `limit`.
///
/// # Errors
///
/// It wasn't accepted ([`Unreachable::Failed`]) or not within `limit` ([`Unreachable::TimedOut`]).
pub async fn connect(host: &str, port: u16, limit: Duration) -> Result<(TcpStream, Duration), Unreachable> {
    let started = Instant::now();
    match tokio::time::timeout(limit, TcpStream::connect((host, port))).await {
        Ok(Ok(stream)) => Ok((stream, started.elapsed())),
        Ok(Err(e)) => Err(Unreachable::Failed {
            host: host.to_owned(),
            port,
            why: e.to_string(),
        }),
        Err(_) => Err(Unreachable::TimedOut { host: host.to_owned(), port }),
    }
}

/// Whether `host:port` accepts a TCP connection within `limit`, and how long it took.
///
/// # Errors
///
/// As [`connect`].
pub async fn reach(host: &str, port: u16, limit: Duration) -> Result<Duration, Unreachable> {
    connect(host, port, limit).await.map(|(_, latency)| latency)
}

/// Why a server's certificate couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NoCertificate {
    /// No TLS handshake got as far as the certificate (no connection, not TLS, timed out): why.
    #[error("couldn't read the certificate of {host}:{port}: {why}")]
    Unread {
        /// The host asked.
        host: String,
        /// The port asked.
        port: u16,
        /// Why.
        why: String,
    },
}

/// The SHA-256 fingerprint of the certificate `host` offers on `port`, for a user to confirm
/// before it is pinned ([`isothrum_runner::tls::Trust::Pinned`]): read from the handshake alone,
/// which is refused before any request, so nothing is sent to the server.
///
/// # Errors
///
/// No handshake got as far as the certificate within `limit`.
pub async fn certificate(host: &str, port: u16, limit: Duration) -> Result<Fingerprint, NoCertificate> {
    offered(host, port, limit).await.map(|(fingerprint, _)| fingerprint)
}

/// Why a pinned certificate couldn't be had as PEM.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NoPinnedCertificate {
    /// It couldn't be read.
    #[error(transparent)]
    Unread(#[from] NoCertificate),
    /// The server offers another certificate than the one pinned.
    #[error("{0}")]
    Refused(Refusal),
}

/// The certificate `host` offers on `port`, as PEM, when it is the one pinned for it (`pin`):
/// what a client that trusts a server by a CA file rather than a fingerprint is given, so it
/// trusts that certificate alone (a self-signed certificate is its own authority, and its names
/// are still checked). Read as [`certificate`] reads it: nothing is sent to the server.
///
/// # Errors
///
/// It couldn't be read ([`NoPinnedCertificate::Unread`]), or it isn't the pinned one
/// ([`NoPinnedCertificate::Refused`]).
pub async fn pinned_pem(host: &str, port: u16, pin: Fingerprint, limit: Duration) -> Result<String, NoPinnedCertificate> {
    let (presented, der) = offered(host, port, limit).await?;
    if presented != pin {
        return Err(NoPinnedCertificate::Refused(Refusal::Changed { pinned: pin, presented }));
    }
    Ok(pem(&der))
}

/// The certificate `der` as PEM: its base64, 64 characters a line, between the markers.
fn pem(der: &[u8]) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in encoded.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// The certificate `host` offers on `port`: its fingerprint and DER, from a handshake refused
/// before any request.
async fn offered(host: &str, port: u16, limit: Duration) -> Result<(Fingerprint, Vec<u8>), NoCertificate> {
    let unread = |why: String| NoCertificate::Unread {
        host: host.to_owned(),
        port,
        why,
    };
    let tls = Tls::new(Trust::Pinned(None)).map_err(|e| unread(e.to_string()))?;
    let http = tls.http_client(limit).map_err(unread)?;
    let answer = http.get(format!("https://{}:{port}/", host_for_url(host))).send().await;
    match (tls.refused(), tls.presented(), answer) {
        (Some(Refusal::Unconfirmed { presented } | Refusal::Changed { presented, .. }), Some(der), _) => Ok((presented, der)),
        (_, _, Err(e)) => Err(unread(chain(&e))),
        (_, _, Ok(_)) => Err(unread("no certificate was offered".to_owned())),
    }
}

/// Why an HTTPS call to a host's API brought no body back.
pub(crate) enum NoBody {
    /// The answer's HTTP status, not a success.
    Status(u16),
    /// The certificate the client's TLS refused.
    Certificate(Refusal),
    /// Anything else, on one line.
    Other(String),
}

/// The body of `sent`'s answer, a success, over `tls`: else its status, the certificate `tls`
/// refused, or why there is none.
pub(crate) async fn body(tls: &Tls, sent: reqwest::Result<reqwest::Response>) -> Result<String, NoBody> {
    let res = match sent {
        Ok(res) => res,
        Err(e) => return Err(tls.refused().map_or_else(|| NoBody::Other(chain(&e)), NoBody::Certificate)),
    };
    if !res.status().is_success() {
        return Err(NoBody::Status(res.status().as_u16()));
    }
    res.text().await.map_err(|e| NoBody::Other(chain(&e)))
}

/// What a self-signed server's sign-ins are refused for before its certificate is pinned.
#[cfg(test)]
pub(crate) mod pinning {
    use isothrum_runner::fake_https;
    use isothrum_runner::tls::{Fingerprint, Refusal};

    /// A certificate that isn't the fake server's.
    pub(crate) fn other() -> Fingerprint {
        Fingerprint::parse(&"AB".repeat(32)).unwrap()
    }

    /// The refusal of a sign-in trusting no certificate yet: the fake server's is unconfirmed.
    pub(crate) fn unconfirmed() -> Refusal {
        Refusal::Unconfirmed {
            presented: fake_https::fingerprint(),
        }
    }

    /// The refusal of a sign-in pinned to [`other`]: the fake server's certificate changed.
    pub(crate) fn changed() -> Refusal {
        Refusal::Changed {
            pinned: other(),
            presented: fake_https::fingerprint(),
        }
    }
}

#[cfg(test)]
mod tests;
