//! A Vagrant run whose controller powers itself off at the end of its own set-up.

use std::collections::BTreeMap;
use std::path::Path;

use super::*;
use crate::process::fake::FakeProcesses;

/// `vagrant --version`, as Vagrant 2.4.1 prints it.
pub(super) const VERSION: &str = "Vagrant 2.4.1";

/// What VirtualBox holds of the stack: each machine's state label, by name.
#[derive(Debug, Default)]
struct Stack {
    machines: BTreeMap<String, &'static str>,
}

/// The stack's `status --machine-readable`, as Vagrant prints it.
fn status_of(stack: &Stack) -> String {
    ["controller", "web"]
        .iter()
        .flat_map(|m| {
            let state = stack.machines.get(*m).copied().unwrap_or("not_created");
            [
                format!("1794305819,{m},metadata,provider,virtualbox"),
                format!("1794305819,{m},provider-name,virtualbox"),
                format!("1794305819,{m},state,{state}"),
            ]
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Records machine `m` as Vagrant does, in the dotfile folder `call` is given.
fn record(call: &Call, m: &str) {
    let dot = call.env("VAGRANT_DOTFILE_PATH").expect("the dotfile folder");
    let dir = Path::new(dot).join("machines").join(m).join("virtualbox");
    std::fs::create_dir_all(&dir).expect("its folder");
    std::fs::write(dir.join("id"), format!("uuid-{m}")).expect("its id");
}

/// Vagrant over VirtualBox. An `up` boots both machines, and the controller's last provisioner
/// powers it off; a `halt` powers every machine off.
fn answer(stack: &Mutex<Stack>, call: &Call) -> Reply {
    let mut stack = stack.lock().unwrap_or_else(PoisonError::into_inner);
    let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
    match (call.program.as_str(), args.as_slice()) {
        ("vagrant", ["--version"]) => Reply::ok(VERSION),
        ("vagrant", ["up", "--provider", "virtualbox", ..]) => {
            for m in ["controller", "web"] {
                record(call, m);
            }
            stack.machines.insert("web".into(), "running");
            stack.machines.insert("controller".into(), "poweroff");
            Reply::ok("==> controller: Running provisioner: halt (shell)...")
        }
        ("vagrant", ["status", "--machine-readable"]) => Reply::ok(&status_of(&stack)),
        ("vagrant", ["port", m, "--machine-readable"]) => Reply::ok(&format!("1794305819,{m},forwarded_port,22,2222")),
        ("vagrant", ["halt"]) => {
            for state in stack.machines.values_mut() {
                *state = "poweroff";
            }
            Reply::ok("")
        }
        ("VBoxManage", ["showvminfo", _, "--machinereadable"]) => Reply::ok("VMState=\"running\""),
        // What the runner reads of the boxes around an `up`: none held.
        ("vagrant", ["box", "list", ..]) => Reply::ok(""),
        _ => panic!("a call the model doesn't know: {}", call.line()),
    }
}

/// A modelled VirtualBox `M` (its state, `Default` at first), a fake answering from it with
/// `answer`, and a Vagrant project with a runner on that fake.
pub(super) fn a_modelled_vagrant_stack<M: Default + Send + 'static>(
    answer: fn(&Mutex<M>, &Call) -> Reply,
) -> (Arc<Mutex<M>>, Arc<FakeProcesses>, tempfile::TempDir, std::path::PathBuf, Runner) {
    let stack = Arc::new(Mutex::new(M::default()));
    let fake = Arc::new(FakeProcesses::model({
        let stack = Arc::clone(&stack);
        move |call| answer(&stack, call)
    }));
    let (root, project, runner) = a_vagrant_stack_on(&fake);
    (stack, fake, root, project, runner)
}

/// A modelled Vagrant over VirtualBox's answer to `call`: what every model answers the same way
/// (the preamble's look at a saved state, none cut off, and `vagrant --version`), else `rest`'s,
/// given the model locked and the call's arguments.
pub(super) fn vagrant_answer<M>(stack: &Mutex<M>, call: &Call, rest: impl FnOnce(&mut M, &[&str]) -> Reply) -> Reply {
    if call.program == "VBoxManage" {
        return Reply::ok("VMState=\"running\"");
    }
    let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
    if args == ["--version"] {
        return Reply::ok(VERSION);
    }
    rest(&mut stack.lock().unwrap_or_else(PoisonError::into_inner), &args)
}

/// A Vagrant project in a temporary folder, and a runner with a temporary home on `fake`.
pub(super) fn a_vagrant_stack_on(fake: &Arc<FakeProcesses>) -> (tempfile::TempDir, std::path::PathBuf, Runner) {
    let root = tempfile::tempdir().expect("a folder");
    let project = root.path().join("stack");
    std::fs::create_dir(&project).expect("the project");
    std::fs::write(project.join("Vagrantfile"), "Vagrant.configure('2') do |c|\nend\n").expect("a Vagrantfile");
    let config = runner_config(&root.path().join("home"), processes(fake), no_ports(), crate::runner::this_host());
    let runner = Runner::new(config).expect("a runner");
    (root, project, runner)
}

/// `run` brought up with `opts`, and its status, read ready.
pub(super) async fn up_and_ready(run: &crate::Running<'_>, opts: &RunOptions) -> crate::Status {
    run.up(opts, &Recorder::new()).await.expect("up");
    let status = run.status_with(opts).await.expect("status");
    assert_eq!(status.state, RunState::Ready, "{:?}", status.machines);
    status
}

/// [`a_vagrant_stack_on`] `fake`, which the test doesn't read.
fn a_vagrant_stack(fake: FakeProcesses) -> (tempfile::TempDir, std::path::PathBuf, Runner) {
    a_vagrant_stack_on(&Arc::new(fake))
}

#[tokio::test]
async fn a_controller_that_powered_itself_off_leaves_the_run_ready_to_update_and_park() {
    let stack = Arc::new(Mutex::new(Stack::default()));
    let (_root, project, runner) = a_vagrant_stack(FakeProcesses::model({
        let stack = Arc::clone(&stack);
        move |call| answer(&stack, call)
    }));
    let run = runner.open(&project, None).expect("opened");
    let opts = RunOptions::new().with_provider(crate::Provider::Virtualbox);

    let status = up_and_ready(&run, &opts).await;
    let machines: Vec<(&str, &MachineState)> = status.machines.iter().map(|m| (m.name.as_str(), &m.state)).collect();
    assert_eq!(machines, [("controller", &MachineState::Stopped), ("web", &MachineState::Running)]);

    run.update(&opts, &Recorder::new()).await.expect("an update is accepted");
    run.park(crate::Park::Shutdown, &opts, &Recorder::new()).await.expect("a park is accepted");
    assert_eq!(run.status_with(&opts).await.expect("status").state, RunState::Parked);
}

/// A refused sign-in to the ESXi host, as the `vmware_esxi` plugin says it.
const REFUSED: &str = include_str!("../../tool_output/fixtures/vagrant/vmware-esxi-2.5.5-auth-failed.txt");

/// Vagrant with the `vmware_esxi` plugin, whose host takes the password `right` only.
fn esxi(call: &Call) -> Reply {
    let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version"] => Reply::ok(VERSION),
        ["plugin", "list", "--machine-readable"] => Reply::ok("1794305819,,plugin-name,vagrant-vmware-esxi"),
        ["status", "--machine-readable"] if call.env("ESXI_PASSWORD") == Some("right") => {
            Reply::ok("1794305819,web,metadata,provider,vmware_esxi\n1794305819,web,provider-name,vmware_esxi\n1794305819,web,state,powered_off")
        }
        ["status", "--machine-readable"] => Reply::fail(1, REFUSED),
        _ => panic!("a call the model doesn't know: {}", call.line()),
    }
}

/// A Vagrant stack on the ESXi model, and options giving its run the host's password.
fn an_esxi_stack_given_its_password() -> (Arc<FakeProcesses>, tempfile::TempDir, std::path::PathBuf, Runner, RunOptions) {
    let fake = Arc::new(FakeProcesses::model(esxi));
    let (root, project, runner) = a_vagrant_stack_on(&fake);
    let mut secrets = crate::Secrets::new();
    secrets.insert("ESXI_PASSWORD", crate::SecretValue::new("right"));
    let given = RunOptions::new().with_provider(crate::Provider::VmwareEsxi).with_secrets(secrets);
    (fake, root, project, runner, given)
}

#[tokio::test]
async fn an_esxi_status_gets_the_secrets_given_and_a_refused_sign_in_is_server_auth_failed() {
    let (fake, _root, project, runner, given) = an_esxi_stack_given_its_password();
    let run = runner.open(&project, None).expect("opened");

    let status = run.status_with(&given).await.expect("the host takes the password given");
    assert_eq!(status.state, RunState::Parked);
    let read = fake.made("vagrant status");
    assert_eq!(read.last().and_then(|c| c.env("ESXI_PASSWORD")), Some("right"), "the status read got it");

    let none = RunOptions::new().with_provider(crate::Provider::VmwareEsxi);
    let e = run.status_with(&none).await.expect_err("no password");
    assert_eq!(e.code(), ErrorCode::ServerAuthFailed, "{e}");
    let detail = e.detail().expect("a detail");
    assert_eq!(
        detail.data,
        crate::error::Detail::ServerAuthFailed {
            server: Some("esxi.stack.example".to_owned())
        }
    );
}

/// Regression: a shell into an ESXi run's VM read no secret given, so `vagrant ssh` stopped
/// at the plugin's "Unable to read environment variable: `ESXI_PASSWORD`".
#[tokio::test]
async fn an_esxi_shell_gets_the_secrets_given() {
    let (_fake, _root, project, runner, given) = an_esxi_stack_given_its_password();
    let run = runner.open(&project, None).expect("opened");

    let shell = run.console_command_with("web", None, &given).await.expect("a shell");
    assert_eq!(shell.program, "vagrant");
    let password = shell.env.iter().find(|(k, _)| k == "ESXI_PASSWORD").map(|(_, v)| v.as_str());
    assert_eq!(password, Some("right"), "{:?}", shell.env.iter().map(|(k, _)| k).collect::<Vec<_>>());
    let bare = run.console_command("web", None).await.expect("a shell");
    assert!(bare.env.iter().all(|(k, _)| k != "ESXI_PASSWORD"), "none given, none passed");
}

/// What libvirt holds of a stack whose controller powers itself off at the end of its set-up: the
/// controller's state, and how many more `status` reads call it `inaccessible` while it goes down
/// (`usize::MAX`: it never settles).
#[derive(Debug, Default)]
struct GoingDown {
    up: bool,
    inaccessible_reads: usize,
    reads: usize,
}

/// Vagrant over libvirt for [`GoingDown`]: `web` runs, the controller reads `inaccessible` for
/// its reads left, then `shutoff`.
fn going_down(stack: &Mutex<GoingDown>, call: &Call) -> Reply {
    vagrant_answer(stack, call, |stack, args| match args {
        // The status's look at a VM's console: none here.
        _ if call.program == "virsh" => Reply::fail(1, "error: no console"),
        ["up", "--provider", "libvirt", ..] => {
            for m in ["controller", "web"] {
                let dot = call.env("VAGRANT_DOTFILE_PATH").expect("the dotfile folder");
                let dir = Path::new(dot).join("machines").join(m).join("libvirt");
                std::fs::create_dir_all(&dir).expect("its folder");
                std::fs::write(dir.join("id"), format!("uuid-{m}")).expect("its id");
            }
            stack.up = true;
            Reply::ok("==> controller: Running provisioner: halt (shell)...")
        }
        ["status", "--machine-readable"] => {
            stack.reads += 1;
            let controller = if !stack.up {
                "not_created"
            } else if stack.inaccessible_reads > 0 {
                stack.inaccessible_reads = stack.inaccessible_reads.saturating_sub(usize::from(stack.inaccessible_reads != usize::MAX));
                "inaccessible"
            } else {
                "shutoff"
            };
            let web = if stack.up { "running" } else { "not_created" };
            Reply::ok(&format!(
                "1794305819,controller,provider-name,libvirt\n1794305819,controller,state,{controller}\n1794305819,web,provider-name,libvirt\n1794305819,web,state,{web}"
            ))
        }
        ["port", m, "--machine-readable"] => Reply::ok(&format!("1794305819,{m},forwarded_port,22,2222")),
        ["plugin", "list", "--machine-readable"] => {
            Reply::ok("1794305819,,plugin-name,vagrant-libvirt\n1794305819,,plugin-version,0.12.2%!(VAGRANT_COMMA) global")
        }
        ["ssh-config", m] => Reply::ok(&format!("Host {m}\n  HostName 192.168.121.10\n  User vagrant\n  Port 22\n")),
        ["box", "list", ..] => Reply::ok(""),
        _ => panic!("a call the model doesn't know: {}", call.line()),
    })
}

#[tokio::test(start_paused = true)]
async fn a_controller_read_inaccessible_while_it_powers_itself_off_leaves_the_start_ready() {
    // Regression: GOAD-Light's start on libvirt read its controller `inaccessible` 25 seconds after
    // its `halt`, and failed not ready; a moment later it read `shutoff`.
    let (stack, _fake, _root, project, runner) = a_modelled_vagrant_stack::<GoingDown>(going_down);
    stack.lock().unwrap().inaccessible_reads = 2;
    let run = runner.open(&project, None).expect("opened");
    let opts = RunOptions::new().with_provider(crate::Provider::Libvirt);

    run.up(&opts, &Recorder::new()).await.expect("ready once the controller is off");
    let status = run.status_with(&opts).await.expect("status");
    assert_eq!(status.state, RunState::Ready, "{:?}", status.machines);
    let machines: Vec<(&str, &MachineState)> = status.machines.iter().map(|m| (m.name.as_str(), &m.state)).collect();
    assert_eq!(machines, [("controller", &MachineState::Stopped), ("web", &MachineState::Running)]);
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_stays_in_a_state_of_its_own_fails_the_start_after_a_while() {
    let (stack, _fake, _root, project, runner) = a_modelled_vagrant_stack::<GoingDown>(going_down);
    stack.lock().unwrap().inaccessible_reads = usize::MAX;
    let run = runner.open(&project, None).expect("opened");
    let opts = RunOptions::new().with_provider(crate::Provider::Libvirt);

    let started = tokio::time::Instant::now();
    let e = run.up(&opts, &Recorder::new()).await.expect_err("never settles");
    assert_eq!(e.code(), ErrorCode::NotReady, "{e}");
    assert!(
        matches!(&e, crate::Error::NotReady { detail, .. } if detail == "`controller` inaccessible"),
        "{e:?}"
    );
    assert!(
        started.elapsed() >= crate::run::operate::SETTLE,
        "looked again for a while: {:?}",
        started.elapsed()
    );
    let reads = stack.lock().unwrap().reads;
    assert!(reads > 2 && reads < 30, "a look every few seconds, not a busy loop: {reads}");
}
