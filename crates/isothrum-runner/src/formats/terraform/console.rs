//! A console into a module's VM, and a command run in it: an `ssh` along the route the module's
//! outputs and the run's values give ([`super::route`]), the first host on the way pinned first.
//! A container service's container is reached through its cloud's exec instead: ECS Exec
//! ([`super::ecs`]), `az containerapp exec` ([`super::container_apps`]); a Cloud Run service's
//! is not reached at all (Cloud Run has no exec).

use super::route::{self, Route};
use super::{Module, READ_LIMIT, Ran, container_apps, ecs};
use crate::Result;
use crate::cli::CliError;
use crate::console::ShellCommand;
use crate::error::Error;
use crate::graphical::no_console;

/// The exit status `ssh` ends with when it couldn't run the command (no connection, a key
/// refused): the command's own is any other.
const SSH_FAILED: i32 = 255;

/// The console into `machine`: signed in as the module's user there, then a login shell as
/// `user` when given (`sudo -iu`, as a Vagrant VM's console: the account asked for doesn't let the
/// run's key in).
///
/// # Errors
///
/// `machine_unknown` when the module has no such VM; `no_console` when there is no route to it
/// ([`route`]); as the state's and the outputs' reads and the host key's pin fail.
pub(super) async fn of(module: &Module<'_, '_>, machine: &str, user: Option<&str>) -> Result<ShellCommand> {
    match service(module, machine).await? {
        Some(Reached::Ecs(target)) => return ecs::console(module, &target, user).await,
        Some(Reached::ContainerApp(target)) => return container_apps::console(module, &target, user),
        None => {}
    }
    let route = route::to(module, machine, None).await?.map_err(|why| no_console(machine, why))?;
    let mut args = route.options(module).await?;
    args.extend(["-t".to_owned(), route.to.target()]);
    args.extend(user.map(crate::console::shells::login_shell_as));
    Ok(ShellCommand::new("ssh", args, module.cx.project.dir.clone()))
}

/// Runs `argv` in `machine` as the module's user there, with no terminal: what it printed and how
/// it ended. A command that ran and failed is its exit status, not an error.
///
/// # Errors
///
/// `machine_unknown` when the module has no such VM; `unsupported` when there is no route to it
/// ([`route`]); `tool_failed` when `ssh` couldn't run it (it ended with 255); as the reads, the
/// host key's pin and `ssh` itself fail.
pub(super) async fn exec(module: &Module<'_, '_>, machine: &str, argv: &[String]) -> Result<Ran> {
    match service(module, machine).await? {
        Some(Reached::Ecs(target)) => return ecs::exec(module, &target, argv).await,
        Some(Reached::ContainerApp(target)) => return container_apps::exec(module, &target, argv).await,
        None => {}
    }
    let route: Route = route::to(module, machine, None).await?.map_err(|why| Error::Unsupported {
        what: format!("running a command in `{machine}`: {why}"),
    })?;
    let mut ssh_args = route.options(module).await?;
    let command = argv.iter().map(|w| crate::console::sh_word(w)).collect::<Vec<_>>().join(" ");
    ssh_args.extend([route.to.target(), command]);
    let call = module.cx.call(super::super::CHECK_LIMIT);
    let out = call.run::<String>("ssh", ssh_args).await.map_err(|e| module.error("exec", e))?;
    let exit = out.exit.code.unwrap_or(-1);
    if exit == SSH_FAILED {
        return Err(module.error(
            "exec",
            CliError::Failed {
                tool: "ssh",
                failure: format!("it couldn't run the command in `{machine}` ({}): {}", route.to.target(), out.reason()),
            },
        ));
    }
    Ok(Ran {
        exit,
        stdout: out.stdout.join("\n"),
        stderr: out.stderr_tail.join("\n"),
    })
}

/// A container service's container, as its cloud's exec reaches it.
enum Reached {
    /// An ECS service's task, through ECS Exec.
    Ecs(ecs::Target),
    /// A container app's replica, through `az containerapp exec`.
    ContainerApp(container_apps::Target),
}

/// The resource type of a Cloud Run service: a machine nothing is run in.
const CLOUD_RUN: &str = "google_cloud_run_v2_service";

/// Where its cloud's exec reaches `machine`, when it names a container service of the module (or
/// one of its containers, `app/sidecar`); none for anything else. The outputs are read only for
/// a state with a service.
///
/// # Errors
///
/// `unsupported` for a Cloud Run service; as the state's and the outputs' reads fail, and
/// [`ecs::target`] and [`container_apps::target`].
async fn service(module: &Module<'_, '_>, machine: &str) -> Result<Option<Reached>> {
    let state = module.state()?;
    let held = module.shown(state).await?;
    if !held.managed.iter().any(|r| r.service.is_some()) {
        return Ok(None);
    }
    if held
        .managed
        .iter()
        .any(|r| r.kind == CLOUD_RUN && super::machines::machine_name(&r.address, &r.kind) == machine)
    {
        return Err(Error::Unsupported {
            what: format!("reaching `{machine}`: a Cloud Run service runs no command in its container (Cloud Run has no exec)"),
        });
    }
    let outputs = crate::cli::terraform::outputs(&module.call(READ_LIMIT, &crate::formats::discard), state)
        .await
        .map_err(|e| module.error("output", e))?;
    if let Some(target) = ecs::target(&held, &outputs, machine)? {
        return Ok(Some(Reached::Ecs(target)));
    }
    Ok(container_apps::target(&held, &outputs, machine)?.map(Reached::ContainerApp))
}
