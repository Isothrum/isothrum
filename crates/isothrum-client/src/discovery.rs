//! Where a home's service is: the files it keeps in the home, and `service.json`, which says
//! where it listens. A client finds the endpoint only there, on every platform.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The files of a home's service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePaths {
    home: PathBuf,
}

impl ServicePaths {
    /// The service files of `home`, written as a plain path ([`plain`]).
    #[must_use]
    pub fn new(home: impl Into<PathBuf>) -> ServicePaths {
        ServicePaths { home: plain(home.into()) }
    }

    /// The home.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The file the service holds an OS lock on while it runs: one service per home.
    #[must_use]
    pub fn lock(&self) -> PathBuf {
        self.home.join("service.lock")
    }

    /// The file a client holds an OS lock on while it replaces the home's service
    /// ([`Client::connect_exact`](crate::Client::connect_exact)): two replace it in turn.
    #[must_use]
    pub fn replace_lock(&self) -> PathBuf {
        self.home.join("service.replace.lock")
    }

    /// Where the running service says who and where it is ([`ServiceInfo`]).
    #[must_use]
    pub fn info(&self) -> PathBuf {
        self.home.join("service.json")
    }

    /// The Unix domain socket a service on Unix listens on.
    #[must_use]
    pub fn socket(&self) -> PathBuf {
        self.home.join("service.sock")
    }

    /// The log a started service writes (its standard output and error).
    #[must_use]
    pub fn log(&self) -> PathBuf {
        self.home.join("service.log")
    }

    /// The running service's [`ServiceInfo`], when `service.json` is there and reads as one (it
    /// may be a dead service's: connecting tells).
    #[must_use]
    pub fn read_info(&self) -> Option<ServiceInfo> {
        let text = std::fs::read_to_string(self.info()).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// What a running service writes to `<home>/service.json` once it listens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceInfo {
    /// Its process id.
    pub pid: u32,
    /// When it started (RFC 3339, UTC).
    pub started: String,
    /// Its version.
    pub version: String,
    /// The protocol it speaks.
    pub protocol: u32,
    /// Where it listens: the socket's path on Unix, the named pipe's name on Windows.
    pub endpoint: String,
    /// Its life: a random number each start draws.
    pub epoch: u64,
    /// The build it runs ([`build_of`]): of the binary the client that started it started (the
    /// [`BUILD_ENV`] it was given), else of its own executable. A service of another build is
    /// replaced as one of another release is ([`Client::connect_exact`](crate::Client::connect_exact));
    /// none from a service of before builds were written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}

/// The variable a client gives the service it starts: the build of the binary it started
/// ([`build_of`]), which the service writes as its [`ServiceInfo::build`].
pub const BUILD_ENV: &str = "ISOTHRUM_SERVICE_BUILD";

/// The build of the executable at `path`: its size and modification time (`<bytes>-<nanoseconds
/// since the epoch>`), which an update of the program changes; none when it can't be read. Two
/// versions of an app may carry the same release of Isothrum: this tells them apart.
#[must_use]
pub fn build_of(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}-{}", meta.len(), modified.as_nanos()))
}

/// `path` without the `\\?\` prefix Windows' `canonicalize` gives (`\\?\C:\x` is `C:\x`,
/// `\\?\UNC\srv\share` is `\\srv\share`): every path of a run is made from the home, and tools
/// that read them choke on the prefix (PowerShell's `Join-Path`, in Vagrant's Hyper-V scripts:
/// "the value of argument drive is null"). Kept as it is when it needs the prefix (too long for a
/// plain path, or a device path), and everywhere but on Windows.
#[must_use]
fn plain(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        const MAX_PATH: usize = 260;
        let Some(text) = path.to_str() else { return path };
        let simple = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = text.strip_prefix(r"\\?\").filter(|r| r.as_bytes().get(1) == Some(&b':')) {
            rest.to_owned()
        } else {
            return path;
        };
        if simple.len() < MAX_PATH { PathBuf::from(simple) } else { path }
    }
    #[cfg(not(windows))]
    path
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_home_reads_as_a_plain_path() {
        assert_eq!(plain(PathBuf::from(r"\\?\C:\Users\p")), PathBuf::from(r"C:\Users\p"));
        assert_eq!(plain(PathBuf::from(r"\\?\UNC\srv\share\h")), PathBuf::from(r"\\srv\share\h"));
        assert_eq!(plain(PathBuf::from(r"C:\Users\p")), PathBuf::from(r"C:\Users\p"));
        // A device path, and one too long without the prefix, keep it.
        assert_eq!(plain(PathBuf::from(r"\\?\Volume{1}\h")), PathBuf::from(r"\\?\Volume{1}\h"));
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(plain(PathBuf::from(&long)), PathBuf::from(&long));
        assert_eq!(ServicePaths::new(r"\\?\C:\h").home(), Path::new(r"C:\h"));
    }
}
