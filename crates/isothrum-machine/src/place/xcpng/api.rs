//! What an XCP-ng host's API answers, read once, here, into the fields placement reads. A call's
//! answer is JSON-RPC's `{"result": …}` or `{"error": {"message", "data"}}`; a class's
//! `get_all_records` is a map from each object's reference to its record. Unknown fields are
//! skipped; a missing field is its default, so a host that leaves one out reads as it did.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::DeserializeOwned;

/// A JSON-RPC answer: its result, or the API's error.
#[derive(Debug, Deserialize)]
struct Answer<T> {
    result: Option<T>,
    error: Option<ApiError>,
}

/// The API's error: its code name (`SESSION_AUTHENTICATION_FAILED`) and what it says beside it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct ApiError {
    /// The error's name, as XAPI's error list has it.
    #[serde(default)]
    pub message: String,
    /// Its parameters (the user refused, the reference not found).
    #[serde(default)]
    pub data: Vec<serde_json::Value>,
}

/// The name of the error XAPI answers a refused sign-in with.
pub const AUTHENTICATION_FAILED: &str = "SESSION_AUTHENTICATION_FAILED";

/// What `body`, an answer of the API, holds: its result, or the API's error.
///
/// # Errors
///
/// `body` isn't JSON-RPC, or its result isn't the shape the method answers (the outer `Err`); the
/// API answered an error (the inner one).
pub fn result<T: DeserializeOwned>(body: &str) -> Result<Result<T, ApiError>, String> {
    let answer: Answer<T> = serde_json::from_str(body).map_err(|e| format!("the answer isn't XAPI's: {e}"))?;
    match (answer.result, answer.error) {
        (_, Some(error)) => Ok(Err(error)),
        (Some(result), None) => Ok(Ok(result)),
        (None, None) => Err("the answer holds neither a result nor an error".into()),
    }
}

/// Every record of a class, by reference.
pub type Records<T> = BTreeMap<String, T>;

/// A host (`host.get_all_records`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Host {
    /// Its name.
    pub name_label: String,
    /// What it runs: `product_brand` (`XCP-ng`), `product_version` (`8.3.0`).
    pub software_version: BTreeMap<String, String>,
    /// Its CPUs: `cpu_count`, as text.
    pub cpu_info: BTreeMap<String, String>,
    /// The reference of its metrics (memory).
    pub metrics: String,
}

impl Host {
    /// Its product and version as it says them (`XCP-ng 8.3.0`).
    #[must_use]
    pub fn product(&self) -> String {
        let field = |k: &str| self.software_version.get(k).map(String::as_str).unwrap_or_default();
        format!("{} {}", field("product_brand"), field("product_version")).trim().to_owned()
    }

    /// Its CPU count, when it says one.
    #[must_use]
    pub fn cpus(&self) -> Option<u64> {
        self.cpu_info.get("cpu_count")?.parse().ok()
    }
}

/// A host's metrics (`host_metrics.get_all_records`): its memory in bytes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HostMetrics {
    /// All its memory.
    pub memory_total: u64,
    /// What is free of it.
    pub memory_free: u64,
}

/// A storage repository (`SR.get_all_records`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Sr {
    /// Its name (`Local storage`).
    pub name_label: String,
    /// Its kind (`ext`, `lvm`, `nfs`, `udev`, `iso`).
    #[serde(rename = "type")]
    pub kind: String,
    /// What it holds (`user`, `iso`, `disk`).
    pub content_type: String,
    /// Its size in bytes (-1 when it has none, an ISO library's).
    pub physical_size: i64,
    /// What of it is used, in bytes.
    pub physical_utilisation: i64,
}

impl Sr {
    /// Whether it can hold a VM's disks: not an ISO library, not a removable drive.
    #[must_use]
    pub fn holds_disks(&self) -> bool {
        !matches!(self.kind.as_str(), "iso" | "udev") && self.content_type != "iso"
    }

    /// The bytes left on it.
    #[must_use]
    pub fn free(&self) -> u64 {
        u64::try_from(self.physical_size.saturating_sub(self.physical_utilisation)).unwrap_or(0)
    }
}

/// A network (`network.get_all_records`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Network {
    /// Its name (`Pool-wide network 0`).
    pub name_label: String,
    /// The bridge it is in the control domain (`xenbr0`).
    pub bridge: String,
    /// Its physical interfaces' references: none on a private network.
    #[serde(rename = "PIFs")]
    pub pifs: Vec<String>,
    /// What XAPI keeps beside it: its own internal network says so here.
    pub other_config: BTreeMap<String, String>,
}

impl Network {
    /// Whether it reaches outside the host: it has a physical interface.
    #[must_use]
    pub fn has_uplink(&self) -> bool {
        !self.pifs.is_empty()
    }

    /// Whether it is XAPI's own internal management network, never one for a VM to stand on.
    #[must_use]
    pub fn is_internal(&self) -> bool {
        self.other_config.get("is_host_internal_management_network").is_some_and(|v| v == "true")
    }
}
