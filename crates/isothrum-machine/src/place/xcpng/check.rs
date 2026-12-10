//! Whether a host can take machines where they are to go: the storage repository for their disks
//! exists and holds disks, and the network the router stands on exists and reaches outside the
//! host. Each problem is a [`Finding`]; how it is told, and what to change, is the caller's.

use super::api::{Network, Sr};
use super::{CallError, Session};

/// The storage repository a fresh XCP-ng install makes on its own disk.
pub const DEFAULT_STORAGE: &str = "Local storage";

/// Where machines go on a host: the storage repository for their disks and the network with an
/// interface out of the host that the router's uplink joins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Needs {
    /// The storage repository's name.
    pub storage: String,
    /// The uplink network's name.
    pub uplink: String,
}

/// A problem with where machines are to go.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Finding {
    /// No storage repository has that name: the ones that hold disks.
    #[error("there is no storage repository \"{asked}\" (found: {})", found.join(", "))]
    NoSuchStorage {
        /// The name asked.
        asked: String,
        /// The storage repositories that hold disks.
        found: Vec<String>,
    },
    /// The storage repository holds no disks (an ISO library, a removable drive).
    #[error("the storage repository \"{0}\" can't hold a VM's disks")]
    NotForDisks(String),
    /// No network has that name: the ones with an interface out of the host.
    #[error("there is no network \"{asked}\" (found: {})", found.join(", "))]
    NoSuchUplink {
        /// The name asked.
        asked: String,
        /// The networks with a physical interface.
        found: Vec<String>,
    },
    /// The network has no physical interface: nothing on it reaches outside the host.
    #[error("the network \"{0}\" has no physical interface: nothing on it reaches outside the host")]
    NoUplink(String),
}

/// The problems with `needs` among `storage` and `networks`, as the host lists them.
#[must_use]
pub fn findings(storage: &[Sr], networks: &[Network], needs: &Needs) -> Vec<Finding> {
    let mut found = Vec::new();
    match storage.iter().find(|s| s.name_label == needs.storage) {
        None => found.push(Finding::NoSuchStorage {
            asked: needs.storage.clone(),
            found: storage.iter().filter(|s| s.holds_disks()).map(|s| s.name_label.clone()).collect(),
        }),
        Some(sr) if !sr.holds_disks() => found.push(Finding::NotForDisks(needs.storage.clone())),
        Some(_) => {}
    }
    match networks.iter().find(|n| n.name_label == needs.uplink) {
        None => found.push(Finding::NoSuchUplink {
            asked: needs.uplink.clone(),
            found: networks
                .iter()
                .filter(|n| n.has_uplink() && !n.is_internal())
                .map(|n| n.name_label.clone())
                .collect(),
        }),
        Some(n) if !n.has_uplink() || n.is_internal() => found.push(Finding::NoUplink(needs.uplink.clone())),
        Some(_) => {}
    }
    found
}

/// The problems with `needs` on the host `session` is signed in to.
///
/// # Errors
///
/// The host's storage repositories or networks couldn't be read.
pub async fn check(session: &Session, needs: &Needs) -> Result<Vec<Finding>, CallError> {
    let storage = session.storage_repositories().await?;
    let networks = session.networks().await?;
    Ok(findings(&storage, &networks, needs))
}
