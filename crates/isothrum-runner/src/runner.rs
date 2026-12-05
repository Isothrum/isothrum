//! The engine: one per embedder. It holds the operations in flight, the per-run locks and the
//! ports being pinned, never in process-wide statics, so two runners in one process never share
//! them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::Result;
use crate::clock::{Clock, SystemClock};
use crate::error::Error;
use crate::events::EventLog;
use crate::host_env::HostEnv;
use crate::name::RunName;
use crate::net::{HostPorts, LoopbackPorts, PortReservations};
use crate::process::{ProcessRunner, SystemProcesses};
use crate::project::platform::{Arch, HostOs, Protocol};
use crate::project::{Format, Project};
use crate::run::Running;
use crate::state::{Desired, Op, Transition};
use crate::store::{Home, OperationId, RunLocks, RunRecord};

/// How a runner is built: its home, and the ports it reaches the world through. Start from
/// [`RunnerConfig::new`] and set a field to change it (`config.processes = Arc::new(fake)`).
#[derive(Clone)]
#[non_exhaustive]
pub struct RunnerConfig {
    /// The runner's home (`runs/` under it). An app passes its data folder; the
    /// `isothrum` command line uses `~/.isothrum`.
    pub home: PathBuf,
    /// Starts the tools.
    pub processes: Arc<dyn ProcessRunner>,
    /// The host's ports.
    pub ports: Arc<dyn HostPorts>,
    /// The time.
    pub(crate) clock: Arc<dyn Clock>,
    /// The host's operating system (it picks the providers a Vagrant run may use, and elevation).
    pub host: HostOs,
    /// The user's own Terraform plugin cache (`TF_PLUGIN_CACHE_DIR`), which the runs use as it
    /// is; without one, they share one under the home.
    pub(crate) tf_plugin_cache: Option<PathBuf>,
    /// The variables of the runner's environment it hands on where they aren't inherited (the
    /// proxies, the CA bundles: [`HostEnv`]).
    pub(crate) host_env: HostEnv,
}

impl RunnerConfig {
    /// A runner at `home` on this host: real processes (told the Docker CLI's config, see
    /// [`SystemProcesses`]), the loopback, the system's clock, and what it needs of this process's
    /// environment, read now (`TF_PLUGIN_CACHE_DIR`, the proxies, the CA bundles,
    /// Terraform's CLI configuration, Vagrant's variables, `USERPROFILE`).
    pub fn new(home: impl Into<PathBuf>) -> RunnerConfig {
        RunnerConfig {
            home: home.into(),
            processes: Arc::new(SystemProcesses::default()),
            ports: Arc::new(LoopbackPorts),
            clock: Arc::new(SystemClock),
            host: this_host(),
            tf_plugin_cache: std::env::var_os("TF_PLUGIN_CACHE_DIR").filter(|d| !d.is_empty()).map(PathBuf::from),
            host_env: HostEnv::capture(),
        }
    }
}

impl std::fmt::Debug for RunnerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerConfig")
            .field("home", &self.home)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// This build's host operating system.
#[must_use]
pub fn this_host() -> HostOs {
    if cfg!(windows) {
        HostOs::Windows
    } else if cfg!(target_os = "macos") {
        HostOs::Macos
    } else {
        HostOs::Linux
    }
}

/// This build's CPU architecture, as Vagrant names a box's build (an x86-64 build reads as
/// `amd64`, an ARM one as `arm64`).
#[must_use]
pub fn this_arch() -> Arch {
    if cfg!(target_arch = "aarch64") { Arch::Arm64 } else { Arch::Amd64 }
}

/// The runner.
pub struct Runner {
    pub(crate) config: RunnerConfig,
    pub(crate) store: Home,
    pub(crate) locks: RunLocks,
    flight: Mutex<BTreeMap<RunName, InFlight>>,
    /// Each run's turn to have its tool read (a status, a screen's): one read of a run at a time
    /// in this runner, so two of an embedder's polls never take each other's tool locks
    /// (Vagrant's, which a Hyper-V machine's read holds) and read the run's machines as busy.
    reads: Mutex<BTreeMap<RunName, Arc<tokio::sync::Mutex<()>>>>,
    /// The host ports its runs hold while they start, reserved across the home's processes.
    reservations: PortReservations,
}

/// The variable every tool of a run gets its run's key in ([`copy_key`]): Isothrum's, set for
/// every command of every driver, for a project that names what it makes on the host after it
/// (two copies of one project then never share a VM, a network or a domain name).
pub const RUN_KEY_VAR: &str = "ISOTHRUM_RUN_KEY";

/// The key of run `name`'s copy on the runner whose home is `home`: six lowercase letters and
/// digits (FNV-1a of the home and the name, in base 36), the same at every operation of the run.
/// Every tool of the run gets it in [`RUN_KEY_VAR`]; an embedder hands it on under the name a
/// project reads (`RunOptions::with_env`). The runner's clean-up only ever takes a VM whose name
/// carries it. For an embedder that finds its runs' VMs by name.
#[must_use]
pub fn copy_key(home: &Path, name: &RunName) -> String {
    let seed = format!("{}\n{name}", home.display());
    let mut hash = seed.bytes().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    let mut digits = Vec::with_capacity(7);
    while hash > 0 {
        digits.push(char::from_digit(hash % 36, 36).unwrap_or('0'));
        hash /= 36;
    }
    digits.resize(digits.len().max(6), '0');
    digits.iter().take(6).rev().collect()
}

impl Runner {
    /// A runner with `config`; its home (with its missing parents) and the home's `runs/` folder
    /// are created, owner-only (on Windows, a home outside the user's profile gets an owner-only
    /// DACL), and its store (`state.db`) opened: made, migrated, or imported from a 2.x home's
    /// files ([`crate::store::Store::open`]).
    ///
    /// # Errors
    ///
    /// Fails with `io` when the home can't be created or made owner-only (on Windows, its owner
    /// can't be read or its DACL set), or its `runs/` folder can't be created; as
    /// [`crate::store::Store::open`] does for the store.
    pub fn new(mut config: RunnerConfig) -> Result<Runner> {
        // A relative home is resolved once, here: the tools run in other folders (the run's, its
        // state folder) and would read it against theirs.
        config.home = std::path::absolute(&config.home).map_err(Error::io(&config.home, "made absolute"))?;
        let store = Home::open(&config.home, config.host_env.get("USERPROFILE").map(Path::new))?;
        let reservations = PortReservations::new(Arc::clone(&config.ports), Arc::clone(store.db()));
        Ok(Runner {
            config,
            store,
            locks: RunLocks::default(),
            flight: Mutex::default(),
            reads: Mutex::default(),
            reservations,
        })
    }

    /// The project in folder `dir` (a file in it names its folder), of the format its files show
    /// ([`Format::detect`]), as run `name` (default: the folder's name, made a run name). Nothing
    /// runs: a folder that isn't a project is refused before any tool.
    ///
    /// # Errors
    ///
    /// `project_invalid` when the folder holds no format's files, or several; `run_name` when the
    /// name can't name a run.
    pub fn open(&self, dir: &Path, name: Option<RunName>) -> Result<Running<'_>> {
        self.open_project(dir, None, name)
    }

    /// The project in folder `dir`, of format `format` (the one to run when its files show
    /// several), as run `name` ([`Runner::open`]).
    ///
    /// # Errors
    ///
    /// `project_invalid` when the folder holds no `format` files; `run_name` when the name can't
    /// name a run.
    pub fn open_as(&self, dir: &Path, format: Format, name: Option<RunName>) -> Result<Running<'_>> {
        self.open_project(dir, Some(format), name)
    }

    fn open_project(&self, dir: &Path, format: Option<Format>, name: Option<RunName>) -> Result<Running<'_>> {
        let dir = if dir.is_file() { dir.parent().unwrap_or(dir) } else { dir };
        let project = Project::open(dir, format)?;
        let name = match name {
            Some(name) => name,
            None => RunName::from_folder(&project.dir)?,
        };
        Ok(Running::new(self, project, name))
    }

    /// Recorded run `name`, opened again from the folder and format it was started with.
    ///
    /// # Errors
    ///
    /// `not_running` when no run of that name is recorded; as [`Runner::open_as`] for its folder.
    pub fn reopen(&self, name: &RunName) -> Result<Running<'_>> {
        let record = self.store.record(name)?.ok_or_else(|| Error::NotRunning { run: name.to_string() })?;
        self.open_as(&record.project, record.format, Some(name.clone()))
    }

    /// Every recorded run, with the state its last operation left it in. Reads files only.
    ///
    /// # Errors
    ///
    /// Fails with `io` when a record can't be read.
    pub fn runs(&self) -> Result<Vec<RunRecord>> {
        self.store.records()
    }

    /// Run `name`'s record, with the state its last operation left it in; `None` for a run never
    /// recorded. Reads one file: an embedder asking after one run doesn't fail on another run's
    /// record it can't read, as it would reading [`Runner::runs`].
    ///
    /// # Errors
    ///
    /// Fails with `io` when the record is there and can't be read.
    pub fn run_record(&self, name: &RunName) -> Result<Option<RunRecord>> {
        self.store.record(name)
    }

    /// The key of run `name`'s copy on this runner ([`copy_key`]).
    #[must_use]
    pub fn copy_key(&self, name: &RunName) -> String {
        copy_key(&self.config.home, name)
    }

    /// Run `name`'s logged events, oldest first, with how many of its lines it couldn't read as
    /// one (written by another version of the runner, or cut short).
    ///
    /// # Errors
    ///
    /// Fails with `io` when the run's event log can't be read.
    pub fn events(&self, name: &RunName) -> Result<EventLog> {
        self.store.events(name)
    }

    /// The public half of the runner's SSH key, one line: what an embedder authorizes where a
    /// run's SSH goes (a Proxmox node it jumps through). The key is made when the runner has none.
    ///
    /// # Errors
    ///
    /// Fails with `tool_missing` when `ssh-keygen` isn't installed, `tool_failed` or `timeout`
    /// when it can't make the key, and `io` when the runner's `ssh/` folder can't be created or
    /// its public key can't be read.
    pub async fn ssh_public_key(&self) -> Result<String> {
        crate::ssh::ensure_key(self.config.processes.as_ref(), &self.config.home).await
    }

    /// Waits for run `name`'s turn to have its tool read, held until the guard drops.
    pub(crate) async fn read_turn(&self, name: &RunName) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = Arc::clone(self.reads.lock().unwrap_or_else(PoisonError::into_inner).entry(name.clone()).or_default());
        turn.lock_owned().await
    }

    /// The operations in flight in this runner.
    pub(crate) fn in_flight(&self) -> Vec<(RunName, Op)> {
        self.flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(n, f)| (n.clone(), f.op))
            .collect()
    }

    /// Marks `op` on `name`, journaled as `id`, in flight until the guard drops.
    pub(crate) fn enter(&self, name: &RunName, op: Op, id: OperationId) -> Flight<'_> {
        let flight = InFlight { op, id, begun: None };
        self.flight.lock().unwrap_or_else(PoisonError::into_inner).insert(name.clone(), flight);
        Flight {
            runner: self,
            name: name.clone(),
        }
    }

    /// The operation in flight on `name`, if any.
    pub(crate) fn op_of(&self, name: &RunName) -> Option<Op> {
        self.flight.lock().unwrap_or_else(PoisonError::into_inner).get(name).map(|f| f.op)
    }

    /// The journal id of the operation in flight on `name`, if any.
    pub(crate) fn operation_of(&self, name: &RunName) -> Option<OperationId> {
        self.flight.lock().unwrap_or_else(PoisonError::into_inner).get(name).map(|f| f.id)
    }

    /// The transition the operation in flight on `name` began with, once it began acting, and what
    /// was wanted of the run before it.
    pub(crate) fn begun(&self, name: &RunName) -> Option<(Transition, Desired)> {
        self.flight.lock().unwrap_or_else(PoisonError::into_inner).get(name).and_then(|f| f.begun)
    }

    /// Notes that the operation in flight on `name` began acting with `transition`, `before` wanted
    /// of the run until then.
    pub(crate) fn note_begun(&self, name: &RunName, transition: Transition, before: Desired) {
        if let Some(f) = self.flight.lock().unwrap_or_else(PoisonError::into_inner).get_mut(name) {
            f.begun = Some((transition, before));
        }
    }

    /// Frees every port `name` reserved.
    pub(crate) fn release(&self, name: &RunName) {
        self.reservations.release(name);
    }

    /// A free loopback port over `protocol` reserved for `name` ([`PortReservations::pick_reserved`]).
    ///
    /// # Errors
    ///
    /// The loopback couldn't be bound.
    pub(crate) fn pick_reserved(&self, name: &RunName, protocol: Protocol) -> std::io::Result<Option<crate::net::HeldPort>> {
        self.reservations.pick_reserved(name, protocol, self.operation_of(name))
    }
}

impl Runner {
    /// A free loopback port over `protocol` no other run holds, not reserved
    /// ([`PortReservations::pick_unreserved`]).
    ///
    /// # Errors
    ///
    /// The loopback couldn't be bound.
    pub(crate) fn pick_unreserved(&self, name: &RunName, protocol: Protocol) -> std::io::Result<Option<crate::net::HeldPort>> {
        self.reservations.pick_unreserved(name, protocol)
    }

    /// Claims `ports` for run `name`'s operation ([`PortReservations::claim`]).
    ///
    /// # Errors
    ///
    /// Fails with `port_in_use` at the first port reserved elsewhere or already bound.
    pub(crate) fn claim_ports(&self, name: &RunName, ports: impl IntoIterator<Item = (crate::port::HostPort, Protocol)>) -> Result<()> {
        self.reservations.claim(name, ports, self.operation_of(name))
    }
}

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runner")
            .field("config", &self.config)
            .field("in_flight", &self.in_flight())
            .finish_non_exhaustive()
    }
}

/// An operation in flight: what it is, its journal id, and the transition it began acting with
/// (with what was wanted of the run before it).
#[derive(Debug, Clone, Copy)]
struct InFlight {
    op: Op,
    id: OperationId,
    begun: Option<(Transition, Desired)>,
}

/// An operation in flight; cleared when dropped, whatever the outcome (an error, a cancellation).
pub(crate) struct Flight<'r> {
    runner: &'r Runner,
    name: RunName,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.runner.flight.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.name);
        self.runner.release(&self.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runner(home: &Path) -> Runner {
        Runner::new(RunnerConfig::new(home)).unwrap()
    }

    #[test]
    fn a_copy_key_is_made_of_its_home_and_its_name() {
        let name = RunName::new("web-vm").unwrap();
        assert_eq!(copy_key(Path::new("/h"), &name), "r7hhts");
        assert_eq!(copy_key(Path::new("/other"), &name), "1imar2", "another home, another key");
        assert_eq!(copy_key(Path::new("/h"), &RunName::new("web-vm-2").unwrap()), "yjcqv3", "another run");
        let key = copy_key(Path::new("/h"), &name);
        assert_eq!(key.len(), 6, "{key}");
        isothrum_test_support::assert_every!(key.bytes(), |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit());
    }

    #[test]
    fn a_relative_home_is_made_absolute_once() {
        // Refs #131: a relative home was kept as given, and the tools, run in other folders,
        // read it against theirs (a Terraform state under the project's folder, no SSH key found).
        let dir = tempfile::tempdir_in(".").unwrap();
        let relative = PathBuf::from(dir.path().file_name().unwrap());
        let r = runner(&relative);
        assert!(r.config.home.is_absolute(), "{}", r.config.home.display());
        assert_eq!(r.config.home, std::env::current_dir().unwrap().join(&relative));
        assert!(r.store.db().path().is_absolute());
    }

    #[test]
    fn two_runners_share_nothing() {
        // Regression: the in-flight map and the port reservations kept in statics let two
        // embedders (or two tests) in one process see each other's operations and ports.
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (runner(a.path()), runner(b.path()));
        let name = RunName::new("demo").unwrap();
        let flight = a.enter(&name, Op::Up, crate::store::OperationId(1));
        assert!(a.reservations.reserve(&name, crate::port::HostPort::new(8080), Protocol::Tcp, None));
        assert_eq!(a.in_flight(), [(name.clone(), Op::Up)]);
        assert_eq!(b.in_flight(), []);
        assert!(
            b.reservations
                .reserve(&RunName::new("other").unwrap(), crate::port::HostPort::new(8080), Protocol::Tcp, None),
            "b's ports aren't a's"
        );
        drop(flight);
        assert_eq!(a.in_flight(), []);
    }
}
