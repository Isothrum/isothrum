//! A Vagrant run read while something else acts on it: an operation of another process that
//! moves no state (an attach provisioning its machine for minutes), and a Vagrant process outside
//! the runner holding a machine's lock. Its status never contends with them: the run as last
//! read, not live, and a machine another process acts on is busy.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use super::vagrant::{a_modelled_vagrant_stack, vagrant_answer};
use super::*;
use crate::process::fake::FakeProcesses;

/// What Vagrant 2.4.9 prints when another process holds machine `name`'s lock.
fn locked(name: &str) -> Reply {
    let said = include_str!("../../tool_output/fixtures/vagrant/2.4.9-error-machine-locked.txt").replace("Name: probe", &format!("Name: {name}"));
    Reply { code: 1, ..Reply::ok(&said) }
}

/// VirtualBox's machines, whether each runs; the machine another Vagrant process holds; how long
/// an attach provisions; how long a `status` read takes, and until when one holds the machines'
/// locks (Hyper-V's reads take them: one meets another's); and the `status` reads made.
#[derive(Debug, Default)]
struct Stack {
    made: BTreeMap<&'static str, bool>,
    held_by_another: Option<&'static str>,
    attach_takes: Duration,
    up_takes: Duration,
    read_takes: Duration,
    reading_until: Option<tokio::time::Instant>,
    reads: usize,
}

/// Vagrant over VirtualBox for `web` (started by `up`) and `toolbox` (by an attach).
fn answer(stack: &Mutex<Stack>, call: &Call) -> Reply {
    vagrant_answer(stack, call, |stack, args| match args {
        ["up", "--provider", "virtualbox", "toolbox"] => {
            stack.made.insert("toolbox", true);
            Reply {
                delay: stack.attach_takes,
                ..Reply::ok("")
            }
        }
        // An update meets a read under way: Vagrant's index lock, once it announced provisioning.
        ["up", "--provider", "virtualbox", "--provision"] if stack.reading_until.is_some_and(|until| tokio::time::Instant::now() < until) => {
            let mut said = locked("web");
            said.stdout.insert(0, "==> web: Running provisioner: shell...".to_owned());
            said
        }
        ["up", "--provider", "virtualbox", ..] => {
            stack.made.insert("web", true);
            Reply {
                delay: stack.up_takes,
                ..Reply::ok("")
            }
        }
        ["status", "--machine-readable"] => {
            stack.reads += 1;
            if let Some(name) = stack.held_by_another {
                return locked(name);
            }
            let now = tokio::time::Instant::now();
            if stack.reading_until.is_some_and(|until| now < until) {
                return locked("web");
            }
            stack.reading_until = Some(now + stack.read_takes);
            let line = |m: &str| format!("1,{m},state,{}", stack.made.get(m).map_or("not_created", |_| "running"));
            Reply {
                delay: stack.read_takes,
                ..Reply::ok(&format!("{}\n{}", line("toolbox"), line("web")))
            }
        }
        ["port", m, "--machine-readable"] => Reply::ok(&format!("1,{m},forwarded_port,22,2222")),
        ["destroy", "-f"] => {
            stack.made.clear();
            Reply::ok("")
        }
        _ => Reply::ok(""),
    })
}

/// The model, its fake, and the project with a runner on it.
fn stack() -> (Arc<Mutex<Stack>>, Arc<FakeProcesses>, tempfile::TempDir, std::path::PathBuf, Runner) {
    a_modelled_vagrant_stack(answer)
}

/// Another runner on `root`'s home, over `fake`: an app reading the run from another process.
fn another(root: &Path, fake: &Arc<FakeProcesses>) -> Runner {
    let config = runner_config(&root.join("home"), processes(fake), no_ports(), crate::runner::this_host());
    Runner::new(config).expect("a second runner")
}

/// A run's options on VirtualBox, the provider the model answers for.
fn virtualbox() -> RunOptions {
    RunOptions::new().with_provider(crate::Provider::Virtualbox)
}

/// The model, locked (a test that panicked holding it leaves it as it was).
fn model(stack: &Mutex<Stack>) -> std::sync::MutexGuard<'_, Stack> {
    stack.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Each machine's state, by name.
fn states(status: &crate::Status) -> BTreeMap<String, MachineState> {
    status.machines.iter().map(|m| (m.name.clone(), m.state.clone())).collect()
}

/// `run` brought up, then its status read.
async fn up_and_read(run: &crate::Running<'_>, opts: &RunOptions) -> crate::Status {
    run.up(opts, &Recorder::new()).await.expect("up");
    run.status_with(opts).await.expect("read once")
}

/// `run` up, the machines `attached` attached, read live once, then `web` held by another
/// Vagrant process.
async fn held_after_a_live_read(run: &crate::Running<'_>, opts: &RunOptions, stack: &Mutex<Stack>, attached: &[&str]) {
    run.up(opts, &Recorder::new()).await.expect("up");
    for name in attached {
        run.attach(name, opts, &Recorder::new()).await.expect("attached");
    }
    run.status_with(opts).await.expect("read live once");
    model(stack).held_by_another = Some("web");
}

#[tokio::test(start_paused = true)]
async fn a_status_while_another_process_attaches_reads_the_run_as_last_read_without_asking_vagrant() {
    let (stack, fake, root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    assert!(up_and_read(&run, &opts).await.live);
    model(&stack).attach_takes = Duration::from_secs(600);

    let app = another(root.path(), &fake);
    let watched = app.open(&project, None).expect("opened from the app");
    let reads = async {
        tokio::time::sleep(Duration::from_secs(120)).await;
        let before = model(&stack).reads;
        let read = watched.status_with(&opts).await;
        (read, before, model(&stack).reads)
    };
    let events = Recorder::new();
    let (attached, (read, before, after)) = tokio::join!(run.attach("toolbox", &opts, &events), reads);
    attached.expect("attached");
    let read = read.expect("a status while the attach provisions");
    assert_eq!(
        (read.state, read.live, before, after),
        (RunState::Ready, false, before, before),
        "Vagrant isn't asked"
    );
    assert_eq!(states(&read).get("web"), Some(&MachineState::Running), "as last read");

    let live = watched.status_with(&opts).await.expect("status");
    assert!(live.live && states(&live).get("toolbox") == Some(&MachineState::Running), "{live:?}");
}

#[tokio::test(start_paused = true)]
async fn a_machine_another_vagrant_process_holds_reads_busy_and_its_screen_is_asked_as_last_read() {
    let (stack, _fake, _root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    held_after_a_live_read(&run, &opts, &stack, &[]).await;

    let read = run.status_with(&opts).await.expect("a status Vagrant's lock refused still reads");
    assert_eq!((read.state, read.live), (RunState::Ready, false));
    assert_eq!(states(&read).get("web"), Some(&MachineState::Busy), "{:?}", read.machines);
    // It ran when last read: its hypervisor is asked of its screen, whatever acts on it.
    for asked in [run.native_console("web", &opts).await.err(), run.graphical_console("web", &opts).await.err()] {
        assert!(asked.as_ref().is_none_or(|e| !e.to_string().contains("another process")), "{asked:?}");
    }

    model(&stack).held_by_another = None;
    let after = run.status_with(&opts).await.expect("status");
    assert!(after.live, "{after:?}");
    isothrum_test_support::assert_every!(states(&after).into_values(), |s: &MachineState| *s != MachineState::Busy);
}

/// Vagrant's lock refused the read for one machine: the run's others stand as last read, so
/// asking for one of their screens never says the run lacks it (a Hyper-V run whose app polled
/// its status as the user opened a VM in Hyper-V Manager was told "has no machine").
#[tokio::test(start_paused = true)]
async fn a_machine_another_process_holds_leaves_the_others_screens_to_ask() {
    let (stack, _fake, _root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    held_after_a_live_read(&run, &opts, &stack, &["toolbox"]).await;

    for asked in [
        run.native_console("toolbox", &opts).await.err(),
        run.graphical_console("toolbox", &opts).await.err(),
    ] {
        assert!(asked.as_ref().is_none_or(|e| e.code() != ErrorCode::MachineUnknown), "{asked:?}");
    }
    let missing = run.native_console("nope", &opts).await.expect_err("no such machine");
    assert_eq!(missing.code(), ErrorCode::MachineUnknown, "{missing}");
}

#[tokio::test(start_paused = true)]
async fn a_held_status_after_a_down_shows_none_of_the_machines_that_went() {
    let (stack, fake, root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    assert_eq!(up_and_read(&run, &opts).await.machines.len(), 2);
    run.down(&opts, &Recorder::new()).await.expect("down");
    model(&stack).up_takes = Duration::from_secs(600);

    // The next start, read from the app while it brings the machines up.
    let app = another(root.path(), &fake);
    let watched = app.open(&project, None).expect("opened from the app");
    let reads = async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        watched.status_with(&opts).await
    };
    let events = Recorder::new();
    let (started, read) = tokio::join!(run.up(&opts, &events), reads);
    started.expect("up again");
    let read = read.expect("status");
    assert_eq!((read.state, read.live), (RunState::Creating, false));
    assert_eq!(read.machines, [], "nothing of the run that went");
}

/// Regression: an application polled a Hyper-V run's status from two places at once (two of its
/// views), and each `vagrant status` met the other's lock: a running machine read as
/// busy, its screen refused (a Hyper-V read outlasts the patience a refused read gets). A runner
/// reads a run one read at a time.
#[tokio::test(start_paused = true)]
async fn two_reads_of_a_run_at_once_never_meet_each_others_locks() {
    let (stack, _fake, _root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    run.up(&opts, &Recorder::new()).await.expect("up");
    model(&stack).read_takes = Duration::from_secs(15);

    let (page, card, screen) = tokio::join!(run.status_with(&opts), run.status_with(&opts), run.native_console("web", &opts));
    for read in [page, card] {
        let read = read.expect("status");
        assert!(read.live, "{read:?}");
        isothrum_test_support::assert_every!(states(&read).into_values(), |s: &MachineState| *s != MachineState::Busy);
    }
    assert!(screen.as_ref().err().is_none_or(|e| !e.to_string().contains("another process")), "{screen:?}");
}

/// Regression: an app's "Open in VMware ESXi" waited minutes, its read in line behind the
/// status reads the app polls (each a minute or more on ESXi). A machine the run read running
/// moments ago opens in its app without another read; one it never read running is read.
#[tokio::test(start_paused = true)]
async fn a_machine_read_running_moments_ago_opens_in_its_app_without_another_read() {
    let (stack, _fake, _root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    assert!(up_and_read(&run, &opts).await.live);
    let before = model(&stack).reads;

    let opened = run.native_console("web", &opts).await;
    assert!(opened.as_ref().err().is_none_or(|e| e.code() != ErrorCode::MachineUnknown), "{opened:?}");
    assert_eq!(model(&stack).reads, before, "Vagrant isn't asked again");

    let never_up = run.native_console("toolbox", &opts).await.expect_err("toolbox isn't up");
    assert_eq!(model(&stack).reads, before + 1, "a machine not read running is read: {never_up}");
}

/// A machine's screen, asked moments after a read that found it running, isn't read again
/// either (an ESXi VM's screen window waited minutes behind the app's polling).
#[tokio::test(start_paused = true)]
async fn a_machine_read_running_moments_ago_reaches_its_screen_without_another_read() {
    let (stack, _fake, _root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    assert!(up_and_read(&run, &opts).await.live);
    let before = model(&stack).reads;
    let reached = run.graphical_console("web", &opts).await;
    assert!(reached.as_ref().err().is_none_or(|e| e.code() != ErrorCode::MachineUnknown), "{reached:?}");
    assert_eq!(model(&stack).reads, before, "Vagrant isn't asked again");
}

/// Regression: an update adding a machine to an ESXi run failed ("another process holds the
/// machine's lock"): the app's status read was under way, each of its Vagrant calls seconds long,
/// when the update began, and an update that had announced provisioning isn't made again. An operation
/// waits for a read of its own runner already asking the tool, and a read waiting behind it then
/// asks nothing.
#[tokio::test(start_paused = true)]
async fn an_operation_waits_for_a_read_under_way_before_it_acts() {
    let (stack, _fake, _root, project, runner) = stack();
    let opts = virtualbox();
    let run = runner.open(&project, None).expect("opened");
    assert!(up_and_read(&run, &opts).await.live);
    model(&stack).read_takes = Duration::from_secs(15);

    let update = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        run.update(&opts, &Recorder::new()).await
    };
    let later_read = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        run.status_with(&opts).await
    };
    let (read, updated, later) = tokio::join!(run.status_with(&opts), update, later_read);
    assert!(read.expect("the read under way").live);
    updated.expect("the update went through once the read ended");
    let later = later.expect("a read during the update");
    assert!(!later.live, "a read behind the update asks nothing of Vagrant: {later:?}");
}
