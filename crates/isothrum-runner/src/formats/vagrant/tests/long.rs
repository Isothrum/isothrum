//! A long start: an `up` whose set-up runs for more than an hour goes on while it makes progress;
//! one whose progress stopped is ended as such.

use super::*;
use crate::error::TimedOut;

/// A fake whose `up` prints `lines`, one every `pace`; every other call answers at once.
fn up_printing(lines: Vec<String>, pace: std::time::Duration) -> FakeProcesses {
    FakeProcesses::model(move |c| {
        if c.args.first().is_some_and(|a| a == "up") {
            Reply::ok(&lines.join("\n")).paced(pace)
        } else {
            Reply::ok("")
        }
    })
}

/// Regression: a project's set-up (an Active Directory forest, IIS and MSSQL built by Ansible)
/// took more than an hour, and its start was stopped at the hour an `up` could run, still going.
#[tokio::test(start_paused = true)]
async fn an_up_still_making_progress_runs_past_an_hour() {
    let f = Fixture::new();
    let tasks: Vec<String> = (1..=100).map(|n| format!("TASK [set-up step {n}]")).collect();
    let fake = up_printing(tasks, std::time::Duration::from_secs(60));
    let started = tokio::time::Instant::now();
    Vagrant.up(&cx(&f, &fake, LIBVIRT)).await.expect("through: it kept making progress");
    assert!(started.elapsed() >= std::time::Duration::from_secs(100 * 60), "{:?}", started.elapsed());
}

/// An `up` that only prints what it just printed is ended once it went [`UP_IDLE`] without
/// progress: a timeout that says so, with its last line.
#[tokio::test(start_paused = true)]
async fn an_up_whose_progress_stopped_is_ended_as_making_no_progress() {
    let f = Fixture::new();
    let fake = up_printing(vec!["Waiting for machine to boot".to_owned(); 10], std::time::Duration::from_secs(20 * 60));
    let e = Vagrant.up(&cx(&f, &fake, LIBVIRT)).await.expect_err("its progress stopped");
    assert!(
        matches!(&e, Error::Timeout { timed_out: TimedOut::NoProgress { after_s, last_line: Some(l) }, .. }
            if *after_s == UP_IDLE.as_secs() && l == "Waiting for machine to boot"),
        "{e:?}"
    );
}
