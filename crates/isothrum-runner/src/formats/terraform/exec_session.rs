//! What the clouds' execs into a container service share ([`super::ecs`],
//! [`super::container_apps`]): the machine and container a name says, the container the module's
//! `containers` output gives, and a command's result read from what its session printed.

use super::{Module, Ran};
use crate::Result;
use crate::cli::CliError;
use crate::cli::terraform as tf;
use crate::process::Captured;

/// The output naming each service machine's container: `{ app = "web" }`.
const CONTAINERS_OUTPUT: &str = "containers";

/// The machine and container `machine` names: `app` or `app/sidecar`. A service whose own name
/// holds a `/` (a key, `app["team/a"]`) is that service, whole (`is_service`); a container is
/// split off only outside a key.
pub(super) fn split(machine: &str, is_service: impl Fn(&str) -> bool) -> (&str, Option<&str>) {
    if is_service(machine) {
        return (machine, None);
    }
    match machine.rsplit_once('/') {
        Some((service, container)) if !service.is_empty() && !container.is_empty() && !container.contains(['[', ']', '"']) => (service, Some(container)),
        _ => (machine, None),
    }
}

/// The container the module's `containers` output gives machine `name`, when it gives one.
pub(super) fn named_container<'o>(outputs: &'o std::collections::BTreeMap<String, tf::Output>, name: &str) -> Option<&'o str> {
    outputs
        .get(CONTAINERS_OUTPUT)
        .and_then(|o| o.value.get(name))
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.is_empty())
}

/// A command's output from the lines its session printed of it, the blank ones at its end left
/// out.
pub(super) fn output_of(mut lines: Vec<&str>) -> String {
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// How a command ended, from what its session printed (`read`: its output and its status, none
/// when the session ended first). `session` names the session in the error.
///
/// # Errors
///
/// `tool_failed` (`tool`) when the session ended before the command did.
pub(super) fn ran(module: &Module<'_, '_>, tool: &'static str, out: &Captured, read: (String, Option<i32>), session: &str) -> Result<Ran> {
    let (stdout, exit) = read;
    let Some(exit) = exit else {
        return Err(module.error(
            "exec",
            CliError::Failed {
                tool,
                failure: format!("{session} ended before the command did: {}", out.reason()),
            },
        ));
    };
    Ok(Ran {
        exit,
        stdout,
        stderr: String::new(),
    })
}
