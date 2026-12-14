//! A start whose project has set-up jobs nothing running waits for (labelled `isothrum.job`):
//! Compose's `up --wait` fails when such a one-shot exits, even with 0, so the rest starts and is
//! waited for first, then the jobs start on their own, then Compose's `wait` waits for them.

use super::*;

/// `web` and `db` keep running; `seed` is a job nothing waits for.
const WITH_A_JOB: &str = r#"{"services": {"web": {}, "db": {}, "seed": {"labels": {"isothrum.job": "true"}}}}"#;

const UP_REST: &str = "docker compose -p stack -f * up --detach --wait --remove-orphans --build db web";
const UP_JOB: &str = "docker compose -p stack -f * up --detach --no-deps seed";
const WAIT_JOB: &str = "docker compose -p stack -f * wait seed";

#[tokio::test]
async fn the_jobs_start_once_the_rest_is_up_then_are_waited_for() {
    let (_dir, project) = folder();
    let run = run();
    let fake = FakeProcesses::script()
        .allow(PULL, Reply::ok(""))
        .expect(CONFIG, Reply::ok(WITH_A_JOB))
        .expect_times(UP_REST, 1, Reply::ok(""))
        .expect_times(UP_JOB, 1, Reply::ok(""))
        .expect_times(WAIT_JOB, 1, Reply::ok("container \"abc\" exited with status code 0\n"))
        .build();
    Compose.up(&cx(&project, &run, &fake)).await.expect("up");
    let made: Vec<String> = fake.made("docker compose").into_iter().map(|c| c.args.join(" ")).collect();
    let at = |verb: &str| made.iter().position(|a| a.contains(verb)).unwrap_or_else(|| panic!("{verb}: {made:?}"));
    assert!(at(" --wait ") < at(" --no-deps ") && at(" --no-deps ") < at(" wait "), "{made:?}");
}

#[tokio::test]
async fn a_job_that_fails_fails_the_start() {
    let (_dir, project) = folder();
    let run = run();
    let fake = FakeProcesses::script()
        .allow(PULL, Reply::ok(""))
        .expect(CONFIG, Reply::ok(WITH_A_JOB))
        .expect(UP_REST, Reply::ok(""))
        .expect(UP_JOB, Reply::ok(""))
        .expect(WAIT_JOB, Reply::fail(3, "container \"abc\" exited with status code 3\n"))
        .expect(
            "docker compose -p stack -f * ps --all --format json",
            Reply::ok(&format!(
                "{}\n{}",
                ps_line("web", "running", "healthy", 0, None),
                ps_line("seed", "exited", "", 3, None)
            )),
        )
        .allow(ENGINE_ASKED, Reply::ok("29.9.3"))
        .build();
    let failed = Compose.up(&cx(&project, &run, &fake)).await.expect_err("the job failed");
    assert!(failed.to_string().contains("set-up job seed exited with code 3"), "{failed}");
}

#[tokio::test]
async fn without_a_job_the_start_is_the_one_up() {
    let (_dir, project) = folder();
    let run = run();
    let fake = FakeProcesses::script()
        .allow(PULL, Reply::ok(""))
        .expect(CONFIG, Reply::ok(NO_PORTS))
        .expect_times(UP, 1, Reply::ok(""))
        .build();
    Compose.up(&cx(&project, &run, &fake)).await.expect("up");
}
