//! A start's set-up jobs: the one-shot services labelled `isothrum.job`, which no running service
//! waits for. Compose's `up --wait` fails when such a one-shot exits, even with 0, so a whole
//! start brings the rest up first, then starts the jobs on their own (`up --no-deps`) and waits
//! for them to end with Compose's own `wait`.

use super::READ_LIMIT;
use super::failures::{checked, engine_error, up_error};
use crate::Result;
use crate::cli::compose::{self, Existing, Failure, Project, Started, Up};
use crate::cli::{Call, CliError};
use crate::formats::ToolCx;

/// The project's services, split into its jobs and the rest (`compose config`).
pub(super) async fn started(cx: &ToolCx<'_>, project: &Project<'_>) -> Result<Started> {
    checked(cx, compose::started(&cx.read(READ_LIMIT), project).await, |e| engine_error("services", e)).await
}

/// Starts `jobs` once the rest is up (`how`'s start), then waits for them: one that exits other
/// than 0 fails the start, named.
pub(super) async fn run(cx: &ToolCx<'_>, call: &Call<'_>, step: &str, how: &Up<'_>, jobs: &[String]) -> Result<()> {
    let project = &super::Compose::project(cx);
    let up = Up {
        services: jobs,
        wait: false,
        remove_orphans: false,
        no_deps: true,
        existing: if how.existing == Existing::Kept { Existing::Kept } else { Existing::Remade },
    };
    checked(cx, compose::up(call, project, &up).await, |e| up_error(step, e)).await?;
    let waited = match compose::wait(call, project, jobs).await {
        Err(CliError::Failed { tool, .. }) => Err(CliError::Failed {
            tool,
            failure: Failure::Other(failed(cx, project, jobs).await),
        }),
        other => other,
    };
    checked(cx, waited, |e| up_error(step, e)).await
}

/// Which of `jobs` failed, and how, for a `wait` that said only a container's id.
async fn failed(cx: &ToolCx<'_>, project: &Project<'_>, jobs: &[String]) -> String {
    let failed: Vec<String> = compose::ps(&cx.read(READ_LIMIT), project)
        .await
        .unwrap_or_default()
        .iter()
        .filter(|c| c.failed() && jobs.iter().any(|j| j == c.service()))
        .map(|c| format!("{} exited with code {}", c.service(), c.exit_code()))
        .collect();
    if failed.is_empty() {
        format!("a set-up job failed ({})", jobs.join(", "))
    } else {
        format!("set-up job {}", failed.join(", "))
    }
}
