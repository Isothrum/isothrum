//! Starting an installed engine that doesn't answer ([`crate::setup::Action::StartEngine`]), the
//! way its user would: its app opened (`open -a`, Docker Desktop's program on Windows, its user
//! service on Linux: `systemctl --user start docker-desktop`), its CLI run (`colima start`), or Docker Engine's service started as root (`systemctl start docker`,
//! through pkexec's prompt or unattended). Then the CLI is pointed at it and its daemon asked
//! until it answers: Docker Desktop and OrbStack take a while on a first start.
//!
//! Docker Desktop shows Docker's Subscription Service Agreement at its first start, and its engine
//! starts only once its user has accepted it there: nothing accepts it for them. Its settings
//! saying it isn't accepted is said as soon as its window has had time to show
//! ([`StartFailed::AgreementNotAccepted`], after [`AGREEMENT_GRACE`]); a Docker Desktop whose
//! backend never comes up otherwise waits for its user in its window too (its first start's setup
//! to finish: [`StartFailed::WaitingForUser`]). Either is said as soon as it is clear, not after
//! the whole wait.

use std::time::Duration;

use tokio::time::Instant;

use super::{Engine, NoAnswer, daemon_info, daemon_os, engine_context, use_engine};
use crate::context::Context;
use crate::host::HostOs;
use crate::install::Elevation;
use crate::install::{Step, StepFailed, run_steps, step};
use crate::providers;

/// How long a started engine is waited for: asked whether it answers, [`START_POLL`] apart, until
/// it does or this is over, however long each ask takes (one still running then is cut short).
pub const START_WAIT: Duration = Duration::from_secs(180);

/// How long between two of those asks.
pub const START_POLL: Duration = Duration::from_secs(2);

/// How long Docker Desktop, opened, is given to show its window before its agreement, not
/// accepted yet, is said to wait for its user ([`StartFailed::AgreementNotAccepted`]).
pub const AGREEMENT_GRACE: Duration = Duration::from_secs(10);

/// How long Docker Desktop, opened, is given to start its backend (its socket listening:
/// [`crate::host::Devices::docker_desktop_socket`]) before it is taken to wait for its user.
pub const DESKTOP_BACKEND_GRACE: Duration = Duration::from_secs(40);

/// Docker Desktop's program on Windows, under Program Files, opened by PowerShell's
/// `Start-Process` (the shell's own launch): the app inherits none of the runner's pipes, so the
/// step ends once the app is opened, not when it quits.
const DOCKER_DESKTOP_WINDOWS: &str = "Start-Process -FilePath (Join-Path $env:ProgramFiles 'Docker\\Docker\\Docker Desktop.exe')";

/// The steps that start `engine` on `os`, root steps elevated by `elevation` (Linux): `None` when
/// it isn't one a setup starts there (its user starts it).
#[must_use]
pub fn start_steps(os: HostOs, engine: Engine, elevation: Elevation) -> Option<Vec<Step>> {
    let one = match (os, engine) {
        (HostOs::Macos, Engine::DockerDesktop) => step("open", &["-a", "Docker"]),
        (HostOs::Macos, Engine::Orbstack) => step("open", &["-a", "OrbStack"]),
        (HostOs::Windows, Engine::DockerDesktop) => step("powershell", &["-NoProfile", "-NonInteractive", "-Command", DOCKER_DESKTOP_WINDOWS]),
        // Docker Desktop for Linux runs as its user's systemd service, which its app menu entry
        // starts: no root needed.
        (HostOs::Linux, Engine::DockerDesktop) => step("systemctl", &["--user", "start", "docker-desktop"]),
        (HostOs::Linux, Engine::Native) => {
            let (program, args) = elevation.as_root("systemctl", &["start".to_owned(), "docker".to_owned()]);
            step(program, &args.iter().map(String::as_str).collect::<Vec<_>>())
        }
        (HostOs::Macos | HostOs::Linux, Engine::Colima) => step("colima", &["start"]),
        _ => return None,
    };
    Some(vec![one])
}

/// Why an engine wasn't started.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartFailed {
    /// It isn't one a setup starts on this OS: its user starts it.
    NotHere(Engine),
    /// The daemon runs, but refuses this account (its socket's or pipe's permission): starting
    /// it can't help, joining its group (and a new login) does. What the CLI said.
    Denied(String),
    /// A start step failed.
    Step(StepFailed),
    /// Docker Desktop, opened, shows Docker's Subscription Service Agreement in its own window,
    /// which its user hasn't accepted (its settings say so, [`super::agreement_accepted`]): they
    /// accept it there themselves, and its engine answers once they have. Nothing accepts it for
    /// them.
    AgreementNotAccepted(Engine),
    /// Docker Desktop, opened, waits for its user in its own window: its first start's setup to
    /// finish (its backend never started within [`DESKTOP_BACKEND_GRACE`], or, on Windows, it
    /// wrote no settings by then). It answers once they have.
    WaitingForUser(Engine),
    /// Docker Desktop on Linux, whose VM runs on KVM, can't open `/dev/kvm`: the systemd user
    /// manager that starts its service lacks `group`, the one `/dev/kvm` opens through. Starting
    /// it would fail (`UserCanAccessDevKVM`), so it isn't.
    KvmGroupMissing {
        /// The group `/dev/kvm` belongs to.
        group: String,
        /// Whether the account is in it already (joined since the manager started): only the
        /// manager's next start applies it.
        joined: bool,
        /// Whether the manager outlives a login (`loginctl enable-linger`): a restart starts it
        /// again, a new login doesn't.
        lingers: bool,
    },
    /// Started, it gave no answer within [`START_WAIT`]: why the last ask failed.
    NoAnswer {
        /// The engine.
        engine: Engine,
        /// How long it was waited for, from the end of its start steps: [`START_WAIT`], however
        /// long each ask took.
        waited: Duration,
        /// The last ask's reason.
        last: String,
    },
}

impl std::fmt::Display for StartFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartFailed::NotHere(engine) => write!(f, "{} isn't started by a setup here; start it yourself", engine.label()),
            StartFailed::Denied(said) => write!(f, "the Docker daemon refuses this account: {said}"),
            StartFailed::Step(failed) => failed.fmt(f),
            StartFailed::AgreementNotAccepted(engine) => write!(
                f,
                "{} waits for you to accept the Docker Subscription Service Agreement in its window; nothing accepts it for you",
                engine.label()
            ),
            StartFailed::WaitingForUser(engine) => write!(
                f,
                "{} waits for you in its window: accept its agreement or finish its setup there",
                engine.label()
            ),
            StartFailed::KvmGroupMissing { group, joined, lingers } => {
                let then = if *lingers {
                    "restart the computer (your user session lingers, so signing out doesn't start it again)"
                } else {
                    "sign out and back in, or restart the computer"
                };
                if *joined {
                    write!(
                        f,
                        "Docker Desktop can't use KVM yet: your account joined the {group} group after your user session started; {then}, then start it again"
                    )
                } else {
                    write!(
                        f,
                        "Docker Desktop needs KVM, which only the {group} group may use: add your account to it (sudo usermod -aG {group} $USER), {then}, then start it again"
                    )
                }
            }
            StartFailed::NoAnswer { engine, waited, last } => {
                write!(f, "{} gave no answer within {} s of its start: {last}", engine.label(), waited.as_secs())
            }
        }
    }
}

impl std::error::Error for StartFailed {}

/// Starts `engine` ([`start_steps`], each line its steps print handed to `on_line`), points the
/// Docker CLI at it once its context appears, and waits until its daemon answers this account.
/// An engine that runs already (its own context answers) is only pointed at: no step runs.
///
/// # Errors
///
/// [`StartFailed`]: why it wasn't started, or gave no answer.
pub async fn start_engine(cx: &Context, engine: Engine, elevation: Elevation, on_line: &mut (dyn FnMut(&str) + Send)) -> Result<(), StartFailed> {
    let steps = start_steps(cx.host.os, engine, elevation).ok_or(StartFailed::NotHere(engine))?;
    // Running already, but not for this account: starting it again can't help.
    if let Err(NoAnswer::Denied(said)) = daemon_os(cx).await {
        return Err(StartFailed::Denied(said));
    }
    // Running already: nothing is started again (its app isn't brought up, its service isn't
    // asked to start as root); the CLI is pointed at it, as after a start.
    if answers(cx, engine).await {
        drop(use_engine(cx, engine).await);
        return Ok(());
    }
    if let Some(missing) = kvm_group_missing(cx, engine).await {
        return Err(missing);
    }
    run_steps(cx, &steps, on_line).await.map_err(StartFailed::Step)?;
    let started = Instant::now();
    let deadline = started + START_WAIT;
    let mut last = String::new();
    while Instant::now() < deadline {
        // Each ask is cut short at the deadline: its Docker CLI calls, each given a probe's time
        // and made again once when they run out of it, can take a minute and more on an engine
        // that never comes up.
        match tokio::time::timeout_at(deadline, ask_started(cx, engine)).await {
            Err(_) => break,
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(NoAnswer::Denied(said))) => return Err(StartFailed::Denied(said)),
            Ok(Err(why)) => last = why.to_string(),
        }
        if let Some(waiting) = waits_for_user(cx, engine, started.elapsed()) {
            return Err(waiting);
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + START_POLL)).await;
    }
    if last.is_empty() {
        last = format!("the Docker CLI gave no answer within {} s", START_WAIT.as_secs());
    }
    Err(StartFailed::NoAnswer {
        engine,
        waited: started.elapsed(),
        last,
    })
}

/// Whether a started `engine`'s daemon answers: its context appears once it is up, so Docker is
/// pointed at it, then its daemon asked. Not up yet, it has no context to use: its daemon's
/// answer says how it is.
async fn ask_started(cx: &Context, engine: Engine) -> Result<String, NoAnswer> {
    drop(use_engine(cx, engine).await);
    daemon_os(cx).await
}

/// Why Docker Desktop on Linux can't open `/dev/kvm` once its user service starts, when it can't
/// ([`StartFailed::KvmGroupMissing`]): the user manager that starts it lacks the group.
async fn kvm_group_missing(cx: &Context, engine: Engine) -> Option<StartFailed> {
    if engine != Engine::DockerDesktop || cx.host.os != HostOs::Linux || !providers::user_manager_lacks_kvm(cx).await {
        return None;
    }
    let group = providers::kvm_group(&cx.host);
    Some(StartFailed::KvmGroupMissing {
        joined: providers::account_in(cx, &group).await,
        lingers: providers::lingers(cx).await,
        group,
    })
}

/// How `engine`, opened `waited` ago, waits for its user, when it does: Docker Desktop (on every
/// OS) whose settings say its agreement isn't accepted, once [`AGREEMENT_GRACE`] is over; else,
/// once [`DESKTOP_BACKEND_GRACE`] is, Docker Desktop on macOS whose backend hasn't started (its
/// socket doesn't listen), or on Windows and Linux that has written no settings (its first
/// start's window).
fn waits_for_user(cx: &Context, engine: Engine, waited: Duration) -> Option<StartFailed> {
    if engine != Engine::DockerDesktop {
        return None;
    }
    let accepted = super::agreement_accepted(cx);
    if waited >= AGREEMENT_GRACE && accepted == Some(false) {
        return Some(StartFailed::AgreementNotAccepted(engine));
    }
    let first_start = match cx.host.os {
        HostOs::Macos => !listens(&cx.host.devices.docker_desktop_socket),
        _ => accepted.is_none(),
    };
    (waited >= DESKTOP_BACKEND_GRACE && first_start).then_some(StartFailed::WaitingForUser(engine))
}

/// Whether something listens on the unix socket `socket` (a file left behind refuses).
#[cfg(unix)]
fn listens(socket: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// Docker Desktop's socket is a unix one, on macOS only.
#[cfg(not(unix))]
fn listens(_socket: &std::path::Path) -> bool {
    true
}

/// Whether `engine`'s own Docker context answers: it runs already.
async fn answers(cx: &Context, engine: Engine) -> bool {
    match engine_context(cx, engine).await {
        Ok(context) => daemon_info(cx, "{{.OperatingSystem}}", Some(&context)).await.is_ok(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use isothrum_runner::fake::{FakeProcesses, Reply};

    use super::*;
    use crate::testing::linux_host;

    fn cx(os: HostOs, fake: FakeProcesses) -> Context {
        let mut host = linux_host(std::path::Path::new("/nonexistent/isothrum-machine-test"));
        host.os = os;
        Context::new(Arc::new(fake), host)
    }

    fn lines(steps: &[Step]) -> Vec<String> {
        steps.iter().map(crate::install::command_line).collect()
    }

    #[test]
    fn each_engine_starts_the_way_its_user_would_on_its_os() {
        let prompt = Elevation::Prompt;
        let started = |os, engine| start_steps(os, engine, prompt).map(|s| lines(&s));
        assert_eq!(started(HostOs::Macos, Engine::DockerDesktop), Some(vec!["$ open -a Docker".to_owned()]));
        assert_eq!(started(HostOs::Macos, Engine::Orbstack), Some(vec!["$ open -a OrbStack".to_owned()]));
        assert_eq!(started(HostOs::Linux, Engine::Colima), Some(vec!["$ colima start".to_owned()]));
        assert_eq!(
            started(HostOs::Linux, Engine::DockerDesktop),
            Some(vec!["$ systemctl --user start docker-desktop".to_owned()])
        );
        assert_eq!(started(HostOs::Linux, Engine::Native), Some(vec!["$ pkexec systemctl start docker".to_owned()]));
        let windows = started(HostOs::Windows, Engine::DockerDesktop).unwrap();
        assert!(
            windows[0].starts_with("$ powershell -NoProfile -NonInteractive -Command Start-Process -FilePath"),
            "{windows:?}"
        );
        assert!(windows[0].contains("Docker Desktop.exe"), "{windows:?}");
        assert_eq!(started(HostOs::Windows, Engine::Colima), None);
        assert_eq!(started(HostOs::Macos, Engine::Native), None);
        assert_eq!(started(HostOs::Linux, Engine::Podman), None);
    }

    #[test]
    fn docker_engine_starts_unattended_as_root_or_through_sudo() {
        let root = start_steps(HostOs::Linux, Engine::Native, Elevation::Unattended { root: true }).unwrap();
        assert_eq!(lines(&root), ["$ systemctl start docker"]);
        let sudo = start_steps(HostOs::Linux, Engine::Native, Elevation::Unattended { root: false }).unwrap();
        assert_eq!(lines(&sudo), ["$ sudo -n systemctl start docker"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_started_engine_is_used_and_waited_for_until_it_answers() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        // OrbStack answers from its third ask on, its context listed once it is up.
        let (asked, opened) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicBool::new(false)));
        let (asks, open) = (Arc::clone(&asked), Arc::clone(&opened));
        let fake = Arc::new(FakeProcesses::model(move |call| match call.line().as_str() {
            "open -a OrbStack" => {
                open.store(true, Ordering::SeqCst);
                Reply::ok("")
            }
            "docker info --format '{{.OperatingSystem}}'" if asks.fetch_add(1, Ordering::SeqCst) >= 2 => Reply::ok("OrbStack"),
            "docker info --format '{{.OperatingSystem}}'" => Reply::fail(1, "Cannot connect to the Docker daemon"),
            line if line.starts_with("docker context ls") => Reply::ok("default\ttrue\norbstack\tfalse"),
            "docker context use orbstack" => Reply::ok("orbstack"),
            other => Reply::fail(1, &format!("unexpected {other}")),
        }));
        let mut host = linux_host(std::path::Path::new("/nonexistent/isothrum-machine-test"));
        host.os = HostOs::Macos;
        let runner: Arc<dyn isothrum_runner::ProcessRunner> = Arc::<FakeProcesses>::clone(&fake);
        let mut said = Vec::new();
        start_engine(&Context::new(runner, host), Engine::Orbstack, Elevation::Prompt, &mut |l| {
            said.push(l.to_owned());
        })
        .await
        .unwrap();
        assert_eq!(said, ["$ open -a OrbStack"]);
        assert!(opened.load(Ordering::SeqCst));
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert_eq!(fake.made("docker context use orbstack").len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_engine_that_runs_already_is_used_and_not_started_again() {
        // Docker Desktop answers on its own context, the CLI pointed at another: no `open`.
        let fake = FakeProcesses::script()
            .expect("docker info --format {{.OperatingSystem}}", Reply::ok("OrbStack"))
            .expect("docker context ls", Reply::ok("orbstack\ttrue\ndesktop-linux\tfalse"))
            .expect("docker --context desktop-linux info --format {{.OperatingSystem}}", Reply::ok("Docker Desktop"))
            .expect("docker context use desktop-linux", Reply::ok("desktop-linux"))
            .build();
        let mut said = Vec::new();
        let started = start_engine(&cx(HostOs::Macos, fake), Engine::DockerDesktop, Elevation::Prompt, &mut |l| {
            said.push(l.to_owned());
        })
        .await;
        assert_eq!((started, said), (Ok(()), Vec::<String>::new()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_refusing_this_account_is_not_started_again() {
        let fake = FakeProcesses::script()
            .expect(
                "docker info --format {{.OperatingSystem}}",
                Reply::fail(
                    1,
                    "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock",
                ),
            )
            .build();
        let err = start_engine(&cx(HostOs::Linux, fake), Engine::Native, Elevation::Prompt, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, StartFailed::Denied(_)), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_engine_not_started_here_and_a_failed_step_say_so() {
        let none = start_engine(
            &cx(HostOs::Windows, FakeProcesses::script().build()),
            Engine::Podman,
            Elevation::Prompt,
            &mut |_| {},
        )
        .await;
        assert_eq!(none, Err(StartFailed::NotHere(Engine::Podman)));

        let fake = FakeProcesses::script()
            .expect(
                "docker info --format {{.OperatingSystem}}",
                Reply::fail(1, "Cannot connect to the Docker daemon"),
            )
            .expect("docker context ls", Reply::ok("default\ttrue"))
            .expect(
                "docker --context default info --format {{.OperatingSystem}}",
                Reply::fail(1, "Cannot connect to the Docker daemon"),
            )
            .expect("pkexec systemctl start docker", Reply::missing())
            .build();
        let err = start_engine(&cx(HostOs::Linux, fake), Engine::Native, Elevation::Prompt, &mut |_| {}).await;
        assert_eq!(err, Err(StartFailed::Step(StepFailed::NoPkexec)));
    }

    /// Regression (Debian, a lingering account): Docker Desktop's start failed with
    /// `UserCanAccessDevKVM` after its user joined the kvm group and signed in again, as the
    /// lingering user manager that starts its service kept its old groups. It isn't started then,
    /// and says to restart; a manager with the group starts it.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn docker_desktop_on_linux_isnt_started_by_a_user_manager_without_the_kvm_group() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let root = tempfile::tempdir().unwrap();
        let kvm = root.path().join("dev/kvm");
        std::fs::create_dir_all(kvm.parent().unwrap()).unwrap();
        std::fs::write(&kvm, "").unwrap();
        std::fs::set_permissions(&kvm, std::fs::Permissions::from_mode(0o660)).unwrap();
        let gid = std::fs::metadata(&kvm).unwrap().gid();
        std::fs::create_dir_all(root.path().join("etc")).unwrap();
        std::fs::write(root.path().join("etc/group"), format!("kvm:x:{gid}:ada\n")).unwrap();
        let status = root.path().join("proc/4242/status");
        std::fs::create_dir_all(status.parent().unwrap()).unwrap();
        let other = gid + 1;
        std::fs::write(
            &status,
            format!("Name:\tsystemd\nGid:\t{other}\t{other}\t{other}\t{other}\nGroups:\t24 27 {other}\n"),
        )
        .unwrap();
        let fake = Arc::new(FakeProcesses::model(|call| match call.line().as_str() {
            "systemctl --user show -p MainPID --value" => Reply::ok("4242\n"),
            "id -un" => Reply::ok("ada\n"),
            "id -nG ada" => Reply::ok("ada sudo kvm\n"),
            "loginctl show-user ada -p Linger --value" => Reply::ok("yes\n"),
            _ => Reply::fail(1, "Cannot connect to the Docker daemon at unix:///home/ada/.docker/desktop/docker.sock"),
        }));
        let runner: Arc<dyn isothrum_runner::ProcessRunner> = Arc::<FakeProcesses>::clone(&fake);
        let cx = Context::new(runner, linux_host(root.path()));
        let err = start_engine(&cx, Engine::DockerDesktop, Elevation::Prompt, &mut |_| {}).await;
        let missing = StartFailed::KvmGroupMissing {
            group: "kvm".into(),
            joined: true,
            lingers: true,
        };
        assert_eq!(err, Err(missing.clone()));
        assert!(missing.to_string().contains("restart the computer"), "{missing}");
        assert!(
            !fake.calls().iter().any(|c| c.line() == "systemctl --user start docker-desktop"),
            "not started: it would fail"
        );

        // The manager has the group: it is started (and, never answering here, waited for).
        std::fs::write(
            &status,
            format!("Name:\tsystemd\nGid:\t{other}\t{other}\t{other}\t{other}\nGroups:\t24 {gid}\n"),
        )
        .unwrap();
        assert!(!providers::user_manager_lacks_kvm(&cx).await);
        // `/dev/kvm` open to everyone needs no group.
        std::fs::write(&status, "Groups:\t24\n").unwrap();
        std::fs::set_permissions(&kvm, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!providers::user_manager_lacks_kvm(&cx).await);
    }

    /// Docker Desktop on a Mac whose devices are under `root`, its CLI never answering.
    fn desktop_never_answering(root: &std::path::Path) -> (Context, Arc<FakeProcesses>) {
        desktop_never_answering_on(root, HostOs::Macos)
    }

    /// Docker Desktop on `os` whose devices are under `root`, opened, its CLI never answering.
    fn desktop_never_answering_on(root: &std::path::Path, os: HostOs) -> (Context, Arc<FakeProcesses>) {
        let fake = Arc::new(FakeProcesses::model(|call| match call.line().as_str() {
            "open -a Docker" => Reply::ok(""),
            line if line.starts_with("powershell") => Reply::ok(""),
            "systemctl --user start docker-desktop" => Reply::ok(""),
            line if line.starts_with("docker context ls") => Reply::ok("default\ttrue"),
            _ => Reply::fail(1, "Cannot connect to the Docker daemon at unix:///Users/ada/.docker/run/docker.sock"),
        }));
        let mut host = linux_host(root);
        host.os = os;
        let runner: Arc<dyn isothrum_runner::ProcessRunner> = Arc::<FakeProcesses>::clone(&fake);
        (Context::new(runner, host), fake)
    }

    /// Regression (a Mac installed from scratch): Docker Desktop, opened for the first time, waited
    /// in its window for its terms to be accepted, and its start gave up 180 s later with "no
    /// answer". Its backend never listening says it waits for its user, once its grace is over.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(not(unix), ignore = "macOS's Docker Desktop socket is a unix one, which only a unix host can find not listening")]
    async fn docker_desktop_waiting_for_its_user_says_so_instead_of_timing_out() {
        let root = tempfile::tempdir().unwrap();
        let (cx, fake) = desktop_never_answering(root.path());
        let started = tokio::time::Instant::now();
        let err = start_engine(&cx, Engine::DockerDesktop, Elevation::Prompt, &mut |_| {}).await;
        assert_eq!(err, Err(StartFailed::WaitingForUser(Engine::DockerDesktop)));
        assert!(started.elapsed() < DESKTOP_BACKEND_GRACE + START_POLL, "{:?}", started.elapsed());
        assert_eq!(fake.made("open -a Docker").len(), 1);
        assert!(err.unwrap_err().to_string().contains("accept its agreement"));
    }

    /// Docker Desktop installed without `--accept-license` shows Docker's agreement at its first
    /// start: its settings say it isn't accepted, which is said once its window has had time to
    /// show, on macOS, Windows and Linux alike, not as a start that timed out. Accepted, it is waited for.
    #[tokio::test(start_paused = true)]
    async fn docker_desktop_whose_agreement_isnt_accepted_waits_for_its_user_to_accept_it() {
        for os in [HostOs::Macos, HostOs::Windows, HostOs::Linux] {
            let root = tempfile::tempdir().unwrap();
            let (cx, _) = desktop_never_answering_on(root.path(), os);
            let settings = &cx.host.devices.docker_desktop_settings[0];
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(settings, r#"{"AutoStart": false}"#).unwrap();
            let started = tokio::time::Instant::now();
            let err = start_engine(&cx, Engine::DockerDesktop, Elevation::Prompt, &mut |_| {}).await;
            assert_eq!(err, Err(StartFailed::AgreementNotAccepted(Engine::DockerDesktop)), "{os:?}");
            assert!(started.elapsed() < AGREEMENT_GRACE + START_POLL, "{os:?}: {:?}", started.elapsed());
            let said = err.unwrap_err().to_string();
            assert!(said.contains("accept the Docker Subscription Service Agreement in its window"), "{said}");
            // Accepted in Docker's window: no longer said; on Windows and Linux, nothing else to
            // read, it is waited for in full.
            std::fs::write(settings, r#"{"AutoStart": false, "LicenseTermsVersion": 2}"#).unwrap();
            let after = start_engine(&cx, Engine::DockerDesktop, Elevation::Prompt, &mut |_| {}).await;
            assert!(!matches!(after, Err(StartFailed::AgreementNotAccepted(_))), "{os:?}: {after:?}");
            if os != HostOs::Macos {
                assert!(matches!(after, Err(StartFailed::NoAnswer { .. })), "{after:?}");
            }
        }
    }

    /// Docker Desktop on Windows or Linux that wrote no settings within its backend's grace waits
    /// in its first start's window.
    #[tokio::test(start_paused = true)]
    async fn docker_desktop_on_windows_or_linux_without_settings_waits_for_its_user() {
        for os in [HostOs::Windows, HostOs::Linux] {
            let root = tempfile::tempdir().unwrap();
            let (cx, _) = desktop_never_answering_on(root.path(), os);
            let err = start_engine(&cx, Engine::DockerDesktop, Elevation::Prompt, &mut |_| {}).await;
            assert_eq!(err, Err(StartFailed::WaitingForUser(Engine::DockerDesktop)), "{os:?}");
        }
    }

    /// Docker Desktop whose backend listens is starting, not waiting: it is given its whole time.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn docker_desktop_whose_backend_listens_is_waited_for_in_full() {
        // A short path: a unix socket's is limited to about a hundred bytes.
        let root = tempfile::Builder::new().prefix("dd").tempdir_in("/tmp").unwrap();
        let (cx, _) = desktop_never_answering(root.path());
        let socket = &cx.host.devices.docker_desktop_socket;
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _backend = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let err = start_engine(&cx, Engine::DockerDesktop, Elevation::Prompt, &mut |_| {}).await;
        assert!(
            matches!(err, Err(StartFailed::NoAnswer { waited, .. }) if waited == Duration::from_secs(180)),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_engine_that_never_answers_is_given_up_on_with_the_last_reason() {
        let fake = FakeProcesses::model(|call| {
            if call.program == "colima" {
                Reply::ok("")
            } else {
                Reply::fail(1, "Cannot connect to the Docker daemon")
            }
        });
        let err = start_engine(&cx(HostOs::Macos, fake), Engine::Colima, Elevation::Prompt, &mut |_| {})
            .await
            .unwrap_err();
        let StartFailed::NoAnswer { engine, waited, last } = err else {
            panic!("{err:?}")
        };
        assert_eq!((engine, waited), (Engine::Colima, Duration::from_secs(180)));
        assert!(last.contains("Cannot connect"), "{last}");
    }

    /// Regression (Windows on Arm, Docker Desktop whose engine never came up): each ask's Docker
    /// CLI calls ran out of their probe's time, about 50 s an ask, and a wait said to be three
    /// minutes lasted 76, its 90 asks made in full. It ends at [`START_WAIT`] however long each
    /// ask takes, the one still running then cut short, and says how long it waited.
    #[tokio::test(start_paused = true)]
    async fn a_started_engine_whose_cli_answers_late_is_given_up_on_at_the_end_of_the_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // Once Colima is started, its CLI answers late: within a probe's time, or never.
        for (late, said) in [
            (Duration::from_secs(20), "Cannot connect"),
            (Duration::from_secs(3600), "no answer within 25 s"),
        ] {
            let open = AtomicBool::new(false);
            let fake = FakeProcesses::model(move |call| {
                if call.program == "colima" {
                    open.store(true, Ordering::SeqCst);
                    return Reply::ok("");
                }
                let down = Reply::fail(1, "Cannot connect to the Docker daemon");
                if open.load(Ordering::SeqCst) { down.after(late) } else { down }
            });
            let started = Instant::now();
            let err = start_engine(&cx(HostOs::Macos, fake), Engine::Colima, Elevation::Prompt, &mut |_| {})
                .await
                .unwrap_err();
            assert_eq!(started.elapsed(), START_WAIT, "{late:?}");
            let StartFailed::NoAnswer { waited, last, .. } = &err else {
                panic!("{late:?}: {err:?}")
            };
            assert_eq!(*waited, START_WAIT, "{late:?}");
            assert!(last.contains(said), "{late:?}: {last}");
            assert!(err.to_string().contains("within 180 s"), "{err}");
        }
    }
}
