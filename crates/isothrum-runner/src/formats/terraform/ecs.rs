//! A console into a container service's task, and a command run in it, through ECS Exec (`aws
//! ecs execute-command`, which needs the AWS CLI and its Session Manager plugin).
//!
//! - The machine is the service (`aws_ecs_service.app` is `app`), its running task found when
//!   it is reached; `app/sidecar` names another container of that task.
//! - The container is the one `<machine>/<container>` names, else the one the module's
//!   `containers` output gives the machine (`{ app = "web" }`), else the one named like the
//!   service.
//! - ECS Exec always runs in a terminal of the container's and gives no exit status back: a
//!   command is handed over encoded (no quote of it meets the agent's own reading of the line),
//!   and prints its status last, on a line of its own the result is read from. Its output and
//!   its errors come back as one, its output.
//! - The plugin ends the session when its input ends: the call's input is held open until it
//!   exits.

use super::{Module, READ_LIMIT, Ran};
use crate::Result;
use crate::cli::CliError;
use crate::cli::terraform as tf;
use crate::console::ShellCommand;
use crate::error::Error;

/// The output naming each service machine's container: `{ app = "web" }`.
const CONTAINERS_OUTPUT: &str = "containers";

/// The line a command's exit status is printed on, last: `isothrum-exit:<status>`.
const EXIT_MARK: &str = "isothrum-exit:";

/// The plugin's tool name, as a missing one is named.
const PLUGIN: &str = "session-manager-plugin";

/// A task's container ECS Exec reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    /// The region, from the cluster's ARN; none when the cluster is named only (the CLI's own
    /// region then).
    region: Option<String>,
    /// The cluster.
    cluster: String,
    /// The service.
    service: String,
    /// The container.
    container: String,
}

/// The machine and container `machine` names: `app` or `app/sidecar`. A service whose own name
/// holds a `/` (a key, `app["team/a"]`) is that service, whole (`is_service`); a container is
/// split off only outside a key.
fn split(machine: &str, is_service: impl Fn(&str) -> bool) -> (&str, Option<&str>) {
    if is_service(machine) {
        return (machine, None);
    }
    match machine.rsplit_once('/') {
        Some((service, container)) if !service.is_empty() && !container.is_empty() && !container.contains(['[', ']', '"']) => (service, Some(container)),
        _ => (machine, None),
    }
}

/// The region of an ARN (`arn:aws:ecs:eu-west-3:…`).
fn region_of(arn: &str) -> Option<String> {
    let mut parts = arn.split(':');
    (parts.next() == Some("arn")).then_some(())?;
    parts.nth(2).filter(|r| !r.is_empty()).map(str::to_owned)
}

/// Where ECS Exec reaches `machine` in `held`, when it names a container service of it (else
/// none: it is a VM, or nothing). `outputs` are the module's, for its `containers` output.
///
/// # Errors
///
/// `unsupported` when the service doesn't take ECS Exec, or the state doesn't say its cluster.
pub(super) fn target(held: &tf::Shown, outputs: &std::collections::BTreeMap<String, tf::Output>, machine: &str) -> Result<Option<Target>> {
    let service_named = |name: &str| {
        held.managed.iter().find_map(|r| {
            let facts = r.service.as_ref()?;
            (super::machines::machine_name(&r.address, &r.kind) == name).then_some(facts)
        })
    };
    let (name, container) = split(machine, |m| service_named(m).is_some());
    let found = service_named(name);
    let Some(facts) = found else { return Ok(None) };
    let no = |why: &str| Error::Unsupported {
        what: format!("reaching `{name}`: {why}"),
    };
    if !facts.exec {
        return Err(no("its service doesn't take ECS Exec (`enable_execute_command = true`)"));
    }
    let cluster = facts.cluster.clone().ok_or_else(|| no("the state doesn't say its cluster"))?;
    let service = facts.name.clone().ok_or_else(|| no("the state doesn't say its service's name"))?;
    let named = outputs
        .get(CONTAINERS_OUTPUT)
        .and_then(|o| o.value.get(name))
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.is_empty());
    let container = container.or(named).unwrap_or(&service).to_owned();
    Ok(Some(Target {
        region: region_of(&cluster),
        cluster,
        service,
        container,
    }))
}

impl Target {
    /// `--region` when the cluster's ARN says it.
    fn region_args(&self) -> Vec<String> {
        self.region.iter().flat_map(|r| ["--region".to_owned(), r.clone()]).collect()
    }

    /// `aws ecs execute-command`'s arguments into `task`, running `command`.
    fn exec_args(&self, task: &str, command: &str) -> Vec<String> {
        let mut args = vec!["ecs".to_owned(), "execute-command".to_owned()];
        args.extend(self.region_args());
        args.extend(
            [
                "--cluster",
                &self.cluster,
                "--task",
                task,
                "--container",
                &self.container,
                "--interactive",
                "--command",
                command,
            ]
            .map(str::to_owned),
        );
        args
    }
}

/// The service's running task: its ARN.
///
/// # Errors
///
/// `unsupported` when it has none running; as the AWS CLI fails.
async fn task(module: &Module<'_, '_>, target: &Target) -> Result<String> {
    let mut args = vec!["ecs".to_owned(), "list-tasks".to_owned()];
    args.extend(target.region_args());
    args.extend(
        [
            "--cluster",
            &target.cluster,
            "--service-name",
            &target.service,
            "--desired-status",
            "RUNNING",
            "--query",
            "taskArns[0]",
            "--output",
            "text",
        ]
        .map(str::to_owned),
    );
    let call = module.cx.call(READ_LIMIT);
    let out = call.run::<String>("aws", args).await.map_err(|e| module.error("exec", e))?;
    if !out.success() {
        return Err(module.error(
            "exec",
            CliError::Failed {
                tool: "aws",
                failure: out.reason(),
            },
        ));
    }
    let arn = out.stdout.join("").trim().to_owned();
    if arn.is_empty() || arn == "None" {
        return Err(Error::Unsupported {
            what: format!("reaching `{}`: its service has no task running", target.service),
        });
    }
    Ok(arn)
}

/// The command ECS Exec runs for `argv`: it, encoded, through `sh`, then its status on a line
/// of its own.
fn wrapped(argv: &[String]) -> String {
    let line = argv.iter().map(|w| crate::console::sh_word(w)).collect::<Vec<_>>().join(" ");
    let encoded = crate::encoding::base64(format!("{line}\n").as_bytes());
    format!("sh -c 'printf %s {encoded} | base64 -d | sh; echo {EXIT_MARK}$?'")
}

/// What a session printed (`lines`, as the CLI and the plugin print them): the command's output,
/// after the plugin's banner, and its exit status from its last line; none when that line never
/// came (the session ended first). Without the banner, every line is the command's.
fn read_session(lines: &[String]) -> (String, Option<i32>) {
    let lines: Vec<&str> = lines.iter().map(|l| l.trim_end_matches('\r')).collect();
    // After the plugin's banner; all of it when the plugin words it otherwise.
    let start = lines
        .iter()
        .position(|l| l.starts_with("Starting session with SessionId"))
        .map_or(0, |at| at + 1);
    let mut out = Vec::new();
    let mut exit = None;
    for &line in lines.iter().skip(start) {
        if line.starts_with("Exiting session with sessionId") {
            break;
        }
        if let Some(code) = line.trim().strip_prefix(EXIT_MARK).and_then(|c| c.parse().ok()) {
            exit = Some(code);
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    (out.join("\n"), exit)
}

/// Whether the AWS CLI said its Session Manager plugin isn't installed.
fn plugin_missing(said: &str) -> bool {
    said.contains("SessionManagerPlugin is not found")
}

/// Runs `argv` in `target`'s container, with no terminal of this side: what it printed and how
/// it ended.
///
/// # Errors
///
/// `tool_missing` (`session-manager-plugin`) when the plugin isn't installed; `tool_failed` when
/// the session ended before the command did; as finding the task and the AWS CLI fail.
pub(super) async fn exec(module: &Module<'_, '_>, target: &Target, argv: &[String]) -> Result<Ran> {
    let task = task(module, target).await?;
    let call = module.cx.call(super::super::CHECK_LIMIT);
    let out = call
        .run_held::<String>("aws", target.exec_args(&task, &wrapped(argv)))
        .await
        .map_err(|e| module.error("exec", e))?;
    let said = format!("{}\n{}", out.stdout.join("\n"), out.stderr_tail.join("\n"));
    if plugin_missing(&said) {
        return Err(module.error("exec", CliError::<String>::Missing { tool: PLUGIN }));
    }
    let (stdout, exit) = read_session(&out.stdout);
    let Some(exit) = exit else {
        return Err(module.error(
            "exec",
            CliError::Failed {
                tool: "aws",
                failure: format!("the ECS Exec session into `{}` ended before the command did: {}", target.service, out.reason()),
            },
        ));
    };
    Ok(Ran {
        exit,
        stdout,
        stderr: String::new(),
    })
}

/// The console into `target`'s container: its login shell (`bash`, else `sh`), or `user`'s
/// (`su -`).
///
/// # Errors
///
/// `unsupported` for a user name a shell would read as more than a name; as finding the task
/// fails.
pub(super) async fn console(module: &Module<'_, '_>, target: &Target, user: Option<&str>) -> Result<ShellCommand> {
    let shell = match user {
        Some(user) if user.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) && !user.starts_with('-') => format!("su - {user}"),
        Some(user) => {
            return Err(Error::Unsupported {
                what: format!("a console as `{user}`: not a user name"),
            });
        }
        None => "sh -c 'command -v bash >/dev/null && exec bash -l || exec sh -l'".to_owned(),
    };
    let task = task(module, target).await?;
    Ok(ShellCommand::new("aws", target.exec_args(&task, &shell), module.cx.project.dir.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(json: &serde_json::Value) -> tf::Shown {
        tf::shown(&json.to_string()).expect("state")
    }

    fn service(name: &str, exec: bool) -> serde_json::Value {
        serde_json::json!({
            "address": format!("aws_ecs_service.{name}"), "mode": "managed", "type": "aws_ecs_service",
            "values": {
                "id": format!("arn:aws:ecs:eu-west-3:111122223333:service/stack/{name}"),
                "cluster": "arn:aws:ecs:eu-west-3:111122223333:cluster/stack",
                "name": name,
                "enable_execute_command": exec
            }
        })
    }

    fn state() -> tf::Shown {
        shown(&serde_json::json!({ "values": { "root_module": { "resources": [
            service("app", true),
            service("quiet", false),
            { "address": "aws_ecs_cluster.env", "mode": "managed", "type": "aws_ecs_cluster", "values": { "id": "arn:aws:ecs:eu-west-3:111122223333:cluster/stack" } }
        ] } } }))
    }

    fn outputs(json: serde_json::Value) -> std::collections::BTreeMap<String, tf::Output> {
        serde_json::from_value(json).expect("outputs")
    }

    #[test]
    fn a_service_is_reached_in_its_own_container_or_the_one_named() {
        let held = state();
        let none = outputs(serde_json::json!({}));
        let t = target(&held, &none, "app").unwrap().expect("a service");
        assert_eq!(
            (t.region.as_deref(), t.cluster.as_str(), t.service.as_str(), t.container.as_str()),
            (Some("eu-west-3"), "arn:aws:ecs:eu-west-3:111122223333:cluster/stack", "app", "app")
        );
        let other = target(&held, &none, "app/sidecar").unwrap().expect("a service");
        assert_eq!((other.service.as_str(), other.container.as_str()), ("app", "sidecar"));
        let named = outputs(serde_json::json!({ "containers": { "value": { "app": "web" } } }));
        assert_eq!(target(&held, &named, "app").unwrap().expect("a service").container, "web", "the output's");
        assert_eq!(
            target(&held, &named, "app/side").unwrap().expect("a service").container,
            "side",
            "the one named wins"
        );
        assert_eq!(target(&held, &none, "web").unwrap(), None, "not a service");
        let keyed = shown(&serde_json::json!({ "values": { "root_module": { "resources": [
            { "address": "aws_ecs_service.app[\"team/a\"]", "mode": "managed", "type": "aws_ecs_service", "index": "team/a",
              "values": { "cluster": "stack", "name": "team-a", "enable_execute_command": true } }
        ] } } }));
        let whole = target(&keyed, &none, "app[\"team/a\"]").unwrap().expect("a keyed service");
        assert_eq!(
            (whole.service.as_str(), whole.container.as_str()),
            ("team-a", "team-a"),
            "its key's `/` isn't a container"
        );
        let sidecar = target(&keyed, &none, "app[\"team/a\"]/sidecar").unwrap().expect("a keyed service");
        assert_eq!(sidecar.container, "sidecar");
        assert_eq!(target(&held, &none, "env").unwrap(), None, "a cluster isn't a machine");
        let err = target(&held, &none, "quiet").unwrap_err();
        assert!(err.to_string().contains("enable_execute_command"), "{err}");
    }

    #[test]
    fn a_command_is_handed_over_encoded_and_prints_its_status_last() {
        let argv = ["sh".to_owned(), "-c".to_owned(), "echo 'it''s' \"$HOME\"; exit 3".to_owned()];
        let command = wrapped(&argv);
        let encoded = crate::encoding::base64(b"sh -c 'echo '\\''it'\\'''\\''s'\\'' \"$HOME\"; exit 3'\n");
        assert_eq!(command, format!("sh -c 'printf %s {encoded} | base64 -d | sh; echo isothrum-exit:$?'"));
        let inside = command.trim_start_matches("sh -c '").trim_end_matches('\'');
        assert!(!inside.contains('\''), "no quote inside the outer one: {command}");
    }

    #[test]
    fn a_sessions_output_is_the_commands_and_its_status_its_last_line() {
        let lines: Vec<String> = [
            "",
            "The Session Manager plugin was installed successfully. Use the AWS CLI to start a session.",
            "",
            "Starting session with SessionId: ecs-execute-command-abc",
            "check: PASS one\r",
            "check: END 1 passed, 0 failed\r",
            "isothrum-exit:0\r",
            "\r",
            "",
            "Exiting session with sessionId: ecs-execute-command-abc.",
            "",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(read_session(&lines), ("check: PASS one\ncheck: END 1 passed, 0 failed".to_owned(), Some(0)));
        let failed: Vec<String> = ["Starting session with SessionId: x", "nope", "isothrum-exit:3"].map(str::to_owned).to_vec();
        assert_eq!(read_session(&failed), ("nope".to_owned(), Some(3)));
        let dropped: Vec<String> = ["Starting session with SessionId: x", "a", "", "Cannot perform start session: EOF"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(read_session(&dropped).1, None, "no status: the session ended first");
        let unbannered: Vec<String> = ["Session started: x", "ok", "isothrum-exit:0"].map(str::to_owned).to_vec();
        assert_eq!(
            read_session(&unbannered),
            ("Session started: x\nok".to_owned(), Some(0)),
            "a banner worded otherwise"
        );
    }

    #[test]
    fn a_region_is_read_from_an_arn_only() {
        assert_eq!(region_of("arn:aws:ecs:eu-west-3:111122223333:cluster/stack").as_deref(), Some("eu-west-3"));
        assert_eq!(region_of("stack"), None);
        assert_eq!(region_of("arn:aws:ecs::1:cluster/stack"), None);
    }

    #[test]
    fn a_missing_plugin_is_read_from_what_the_cli_said() {
        assert!(plugin_missing(
            "\nSessionManagerPlugin is not found. Please refer to SessionManager Documentation here: https://docs.aws.amazon.com/..."
        ));
        assert!(!plugin_missing("An error occurred (InvalidParameterException)"));
    }
}
