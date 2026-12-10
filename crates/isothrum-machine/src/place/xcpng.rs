//! An XCP-ng host's API (XAPI), over HTTPS whose certificate is trusted as the caller says
//! ([`Trust`]: the system's trust store, or a pinned SHA-256 for the host's own self-signed one):
//! signed in with a user's password ([`sign_in`]), then read what a placement needs: the host, its
//! CPUs and memory, its storage repositories and networks ([`Session::placement`]), and whether the
//! ones chosen can take machines ([`check`]).
//!
//! Every call is XAPI's JSON-RPC (`POST /jsonrpc`), the session's reference its first parameter.
//! A refused certificate ends the request before any credential is sent, and the error names the
//! certificate the host offered ([`SignInError::Certificate`]): what a caller asks a user to
//! confirm, as for a Proxmox VE server ([`super::proxmox`]).

use std::time::Duration;

use isothrum_runner::tls::{Refusal, Tls, Trust};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use self::api::{ApiError, Host, HostMetrics, Network, Records, Sr};
use super::host_for_url;
use super::proxmox::chain;

pub mod api;
pub mod check;

/// The port XAPI listens on.
pub const DEFAULT_PORT: u16 = 443;

/// How long one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// The user a host's own accounts sign in as: its control domain's root.
pub const DEFAULT_USER: &str = "root";

/// An XCP-ng host, as its API is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// Its name or address.
    pub host: String,
    /// Its API's port ([`DEFAULT_PORT`] unless changed).
    pub port: u16,
}

impl Server {
    /// The host at `host` on `port`.
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16) -> Server {
        Server { host: host.into(), port }
    }

    /// The API's JSON-RPC URL, `https://<host>:<port>/jsonrpc`.
    #[must_use]
    pub fn api_url(&self) -> String {
        format!("https://{}:{}/jsonrpc", host_for_url(&self.host), self.port)
    }
}

/// Why signing in failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SignInError {
    /// The host refused the user or the password.
    #[error("the XCP-ng host refused the credentials")]
    Rejected,
    /// The host's certificate wasn't trusted: what it presented.
    #[error("{0}")]
    Certificate(Refusal),
    /// Anything else: the host unreachable, an answer that isn't XAPI's.
    #[error("{0}")]
    Failed(String),
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CallError {
    /// The host answered an HTTP error.
    #[error("HTTP {0}")]
    Status(u16),
    /// The host's certificate wasn't trusted.
    #[error("{0}")]
    Certificate(Refusal),
    /// The API answered an error: its name and parameters.
    #[error("XAPI: {}", .0.message)]
    Api(ApiError),
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

/// A signed-in session on a host's API.
pub struct Session {
    http: reqwest::Client,
    tls: Tls,
    url: String,
    reference: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("url", &self.url).finish_non_exhaustive()
    }
}

/// A host's CPUs and memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    /// Its CPUs.
    pub cpus: u64,
    /// All its memory, in bytes.
    pub mem_total: u64,
    /// Its free memory, in bytes.
    pub mem_free: u64,
}

/// What a host offers machines: what it is, its capacity, the storage repositories that can hold
/// their disks and the networks with an interface out of the host (an uplink to stand a router
/// on), each by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// Its name.
    pub name: String,
    /// What it runs (`XCP-ng 8.3.0`).
    pub product: String,
    /// Its CPUs and memory, when it says them.
    pub capacity: Option<Capacity>,
    /// Its storage repositories for disks, the roomiest first.
    pub storage: Vec<Sr>,
    /// Its networks with a physical interface.
    pub uplinks: Vec<Network>,
}

/// One JSON-RPC request's body.
fn request(method: &str, params: &[Value]) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params, "id": 1 })
}

/// POSTs `method` with `params` to `url`; its answer's body, or why there is none.
async fn post(http: &reqwest::Client, tls: &Tls, url: &str, method: &str, params: &[Value]) -> Result<String, CallError> {
    let sent = http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(request(method, params).to_string())
        .send()
        .await;
    let res = match sent {
        Ok(res) => res,
        Err(e) => return Err(tls.refused().map_or_else(|| CallError::Other(chain(&e)), CallError::Certificate)),
    };
    if !res.status().is_success() {
        return Err(CallError::Status(res.status().as_u16()));
    }
    res.text().await.map_err(|e| CallError::Other(chain(&e)))
}

/// Signs in to `server`'s API as `user` with `password`, its certificate trusted as `trust` says.
///
/// # Errors
///
/// The host refused the credentials ([`SignInError::Rejected`]), its certificate wasn't trusted
/// ([`SignInError::Certificate`]), or anything else ([`SignInError::Failed`]).
pub async fn sign_in(server: &Server, user: &str, password: &str, trust: Trust) -> Result<Session, SignInError> {
    let tls = Tls::new(trust).map_err(|e| SignInError::Failed(e.to_string()))?;
    let http = reqwest::Client::builder()
        .tls_backend_preconfigured(tls.config().clone())
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| SignInError::Failed(format!("no HTTP client: {}", chain(&e))))?;
    let url = server.api_url();
    let params = [json!(user), json!(password), json!("1.0"), json!("isothrum")];
    let body = match post(&http, &tls, &url, "session.login_with_password", &params).await {
        Ok(body) => body,
        Err(CallError::Certificate(refusal)) => return Err(SignInError::Certificate(refusal)),
        Err(e) => return Err(SignInError::Failed(e.to_string())),
    };
    match api::result::<String>(&body) {
        Ok(Ok(reference)) => Ok(Session { http, tls, url, reference }),
        Ok(Err(error)) if error.message == api::AUTHENTICATION_FAILED => Err(SignInError::Rejected),
        Ok(Err(error)) => Err(SignInError::Failed(format!("the sign-in's answer: {}", error.message))),
        Err(why) => Err(SignInError::Failed(why)),
    }
}

impl Session {
    /// Calls `method` with `params` after the session's reference, its result read as `T`.
    ///
    /// # Errors
    ///
    /// The request failed, or the API answered an error ([`CallError::Api`]).
    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: &[Value]) -> Result<T, CallError> {
        let all: Vec<Value> = std::iter::once(json!(self.reference)).chain(params.iter().cloned()).collect();
        let body = post(&self.http, &self.tls, &self.url, method, &all).await?;
        api::result(&body).map_err(CallError::Other)?.map_err(CallError::Api)
    }

    /// Every record of `class` (`SR`, `network`), by reference.
    ///
    /// # Errors
    ///
    /// As [`Session::call`].
    pub async fn records<T: DeserializeOwned>(&self, class: &str) -> Result<Records<T>, CallError> {
        self.call(&format!("{class}.get_all_records"), &[]).await
    }

    /// The host: the pool's first (a standalone host is a pool of one).
    ///
    /// # Errors
    ///
    /// As [`Session::call`], or the API lists no host.
    pub async fn host(&self) -> Result<Host, CallError> {
        let hosts: Records<Host> = self.records("host").await?;
        hosts.into_values().next().ok_or_else(|| CallError::Other("the API lists no host".into()))
    }

    /// The host's CPUs and memory, None when it doesn't say them.
    ///
    /// # Errors
    ///
    /// As [`Session::call`].
    pub async fn capacity(&self, host: &Host) -> Result<Option<Capacity>, CallError> {
        let Some(cpus) = host.cpus() else { return Ok(None) };
        let metrics: HostMetrics = self.call("host_metrics.get_record", &[json!(host.metrics)]).await?;
        Ok(Some(Capacity {
            cpus,
            mem_total: metrics.memory_total,
            mem_free: metrics.memory_free,
        }))
    }

    /// The storage repositories.
    ///
    /// # Errors
    ///
    /// As [`Session::call`].
    pub async fn storage_repositories(&self) -> Result<Vec<Sr>, CallError> {
        Ok(self.records::<Sr>("SR").await?.into_values().collect())
    }

    /// The networks.
    ///
    /// # Errors
    ///
    /// As [`Session::call`].
    pub async fn networks(&self) -> Result<Vec<Network>, CallError> {
        Ok(self.records::<Network>("network").await?.into_values().collect())
    }

    /// What the host offers machines ([`Placement`]).
    ///
    /// # Errors
    ///
    /// As [`Session::call`].
    pub async fn placement(&self) -> Result<Placement, CallError> {
        let host = self.host().await?;
        let capacity = self.capacity(&host).await?;
        let mut storage: Vec<Sr> = self.storage_repositories().await?.into_iter().filter(Sr::holds_disks).collect();
        storage.sort_by(|a, b| b.free().cmp(&a.free()).then_with(|| a.name_label.cmp(&b.name_label)));
        let mut uplinks: Vec<Network> = self.networks().await?.into_iter().filter(|n| n.has_uplink() && !n.is_internal()).collect();
        uplinks.sort_by(|a, b| a.name_label.cmp(&b.name_label));
        Ok(Placement {
            name: host.name_label.clone(),
            product: host.product(),
            capacity,
            storage,
            uplinks,
        })
    }

    /// Ends the session on the host: what it holds there goes. A failure is ignored: the host
    /// ends an idle session itself.
    pub async fn sign_out(self) {
        let _ended = post(&self.http, &self.tls, &self.url, "session.logout", &[json!(self.reference)]).await;
    }
}

#[cfg(test)]
mod tests;
