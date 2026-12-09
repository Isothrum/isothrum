//! A console into a container app's replica, and a command run in it, through `az containerapp
//! exec` (the Azure CLI).
//!
//! - The machine is the app (`azurerm_container_app.web` is `web`), in the resource group and
//!   the subscription its state gives; `web/sidecar` names another container of it.
//! - The container is the one `<machine>/<container>` names, else the one the module's
//!   `containers` output gives the machine (`{ web = "app" }`), else the app's first (the CLI's
//!   own choice), in its first replica.
//! - The CLI runs one program, with no arguments, in a terminal of the container's, and reads
//!   what is typed to it from a terminal only: a command is typed into its shell (`sh`), encoded,
//!   between a line it prints first and its status, printed last on a line of its own. What the
//!   terminal echoes and prompts before the first line is not the command's output. Its output
//!   and its errors come back as one, its output; the CLI gives no exit status back.
//! - The session ends when the shell does: the typed command ends with `exit`, and the terminal
//!   stays open until then.

use super::{Module, Ran, exec_session};
use crate::Result;
use crate::cli::terraform as tf;
use crate::console::ShellCommand;
use crate::error::Error;

/// The resource type of a container app.
pub(super) const KIND: &str = "azurerm_container_app";

/// The line a typed command prints first: what comes before it is the terminal's.
const START: &str = "isothrum-start";

/// What a typed command's exit status is printed after, last: `isothrum-exit:<status>`.
const EXIT_MARK: &str = "isothrum-exit:";

/// The line the encoded command ends at, in the typed input: none of base64's characters.
const END_OF_INPUT: &str = "ISOTHRUM_INPUT";

/// How long a line of the encoded command is: well inside what a terminal takes in one line.
const LINE: usize = 76;

/// A container app's container the CLI reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    /// The subscription, from the app's id; none when the state doesn't say (the CLI's own
    /// then).
    subscription: Option<String>,
    /// The resource group.
    group: String,
    /// The app.
    app: String,
    /// The container, when one is named; else the app's first.
    container: Option<String>,
}

/// The subscription of an Azure resource id (`/subscriptions/<id>/resourceGroups/…`).
fn subscription_of(id: &str) -> Option<String> {
    let mut parts = id.trim_start_matches('/').split('/');
    (parts.next()?.eq_ignore_ascii_case("subscriptions")).then_some(())?;
    parts.next().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Where the CLI reaches `machine` in `held`, when it names a container app of it (else none).
/// `outputs` are the module's, for its `containers` output.
///
/// # Errors
///
/// `unsupported` when the state doesn't say the app's resource group or name.
pub(super) fn target(held: &tf::Shown, outputs: &std::collections::BTreeMap<String, tf::Output>, machine: &str) -> Result<Option<Target>> {
    let app_named = |name: &str| {
        held.managed.iter().filter(|r| r.kind == KIND).find_map(|r| {
            let facts = r.service.as_ref()?;
            (super::machines::machine_name(&r.address, &r.kind) == name).then_some((r, facts))
        })
    };
    let (name, container) = exec_session::split(machine, |m| app_named(m).is_some());
    let found = app_named(name);
    let Some((resource, facts)) = found else { return Ok(None) };
    let no = |why: &str| Error::Unsupported {
        what: format!("reaching `{name}`: {why}"),
    };
    let group = facts.group.clone().ok_or_else(|| no("the state doesn't say its resource group"))?;
    let app = facts.name.clone().ok_or_else(|| no("the state doesn't say its app's name"))?;
    let named = exec_session::named_container(outputs, name);
    Ok(Some(Target {
        subscription: resource.id.as_deref().and_then(subscription_of),
        group,
        app,
        container: container.or(named).map(str::to_owned),
    }))
}

impl Target {
    /// `az containerapp exec`'s arguments into the app, running `program`.
    fn exec_args(&self, program: &str) -> Vec<String> {
        let mut args: Vec<String> = ["containerapp", "exec", "--resource-group", &self.group, "--name", &self.app]
            .map(str::to_owned)
            .to_vec();
        if let Some(container) = &self.container {
            args.extend(["--container".to_owned(), container.clone()]);
        }
        if let Some(subscription) = &self.subscription {
            args.extend(["--subscription".to_owned(), subscription.clone()]);
        }
        args.extend(["--command".to_owned(), program.to_owned()]);
        args
    }
}

/// What is typed into the container's shell for `argv`: its start line, then it, encoded in
/// short lines, through `sh`, then its status, then the shell's end.
fn typed(argv: &[String]) -> String {
    let line = argv.iter().map(|w| crate::console::sh_word(w)).collect::<Vec<_>>().join(" ");
    let encoded = crate::encoding::base64(format!("{line}\n").as_bytes());
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(LINE)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect();
    // The marks are printed through `%s`, so the terminal's echo of this line holds neither.
    format!(
        "printf 'isothrum-%s\\n' start; base64 -d <<'{END_OF_INPUT}' | sh; printf '{EXIT_MARK}%s\\n' \"$?\"; exit\n{}\n{END_OF_INPUT}\n",
        lines.join("\n")
    )
}

/// What a session printed (`lines`, as the CLI prints them): the command's output, from the line
/// after its start to its status, and that status; none when it never came (the session ended
/// first).
fn read_session(lines: &[String]) -> (String, Option<i32>) {
    // The start is after the shell's prompt, on the same line, when the terminal echoed first.
    let command = lines.iter().map(|l| l.trim_end_matches('\r')).skip_while(|l| !l.ends_with(START)).skip(1);
    let mut out = Vec::new();
    for line in command {
        let status = line
            .split_once(EXIT_MARK)
            .and_then(|(before, after)| Some((before, after.trim().parse().ok()?)));
        let Some((before, code)) = status else {
            out.push(line);
            continue;
        };
        // A command whose output didn't end its line: the status is printed after it.
        out.extend(Some(before).filter(|b| !b.is_empty()));
        return (exec_session::output_of(out), Some(code));
    }
    (exec_session::output_of(out), None)
}

/// Runs `argv` in `target`'s container: what it printed and how it ended. The CLI's input is a
/// terminal of its own, the command typed into it.
///
/// # Errors
///
/// `tool_failed` when the session ended before the command did; as the Azure CLI fails to start.
pub(super) async fn exec(module: &Module<'_, '_>, target: &Target, argv: &[String]) -> Result<Ran> {
    let call = module.cx.call(super::super::CHECK_LIMIT);
    let out = call
        .run_typed::<String>("az", target.exec_args("sh"), typed(argv))
        .await
        .map_err(|e| module.error("exec", e))?;
    let session = format!("the session into container app `{}`", target.app);
    exec_session::ran(module, "az", &out, read_session(&out.stdout), &session)
}

/// The console into `target`'s container: its `sh`.
///
/// # Errors
///
/// `unsupported` for a console as a user: the CLI runs a program with no arguments, as the
/// container's own user.
pub(super) fn console(module: &Module<'_, '_>, target: &Target, user: Option<&str>) -> Result<ShellCommand> {
    if let Some(user) = user {
        return Err(Error::Unsupported {
            what: format!(
                "a console as `{user}` in container app `{}`: `az containerapp exec` runs a program with no arguments, as the container's user",
                target.app
            ),
        });
    }
    Ok(ShellCommand::new("az", target.exec_args("sh"), module.cx.project.dir.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> serde_json::Value {
        serde_json::json!({
            "address": format!("azurerm_container_app.{name}"), "mode": "managed", "type": "azurerm_container_app",
            "values": {
                "id": format!("/subscriptions/00000000-0000-0000-0000-000000000001/resourceGroups/stack/providers/Microsoft.App/containerApps/{name}"),
                "resource_group_name": "stack",
                "name": name
            }
        })
    }

    fn state() -> tf::Shown {
        tf::shown(
            &serde_json::json!({ "values": { "root_module": { "resources": [
                app("web"),
                { "address": "aws_ecs_service.svc", "mode": "managed", "type": "aws_ecs_service",
                  "values": { "cluster": "stack", "name": "svc", "enable_execute_command": true } },
                { "address": "azurerm_container_app_environment.env", "mode": "managed", "type": "azurerm_container_app_environment",
                  "values": { "id": "/subscriptions/00000000-0000-0000-0000-000000000001/resourceGroups/stack/providers/Microsoft.App/managedEnvironments/env" } }
            ] } } })
            .to_string(),
        )
        .expect("state")
    }

    fn outputs(json: serde_json::Value) -> std::collections::BTreeMap<String, tf::Output> {
        serde_json::from_value(json).expect("outputs")
    }

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn an_app_is_reached_in_its_group_and_subscription_in_the_container_named() {
        let held = state();
        let none = outputs(serde_json::json!({}));
        let t = target(&held, &none, "web").unwrap().expect("an app");
        assert_eq!(
            t.exec_args("sh"),
            [
                "containerapp",
                "exec",
                "--resource-group",
                "stack",
                "--name",
                "web",
                "--subscription",
                "00000000-0000-0000-0000-000000000001",
                "--command",
                "sh"
            ]
        );
        assert_eq!(target(&held, &none, "web/side").unwrap().expect("an app").container.as_deref(), Some("side"));
        let named = outputs(serde_json::json!({ "containers": { "value": { "web": "app" } } }));
        assert_eq!(
            target(&held, &named, "web").unwrap().expect("an app").container.as_deref(),
            Some("app"),
            "the output's"
        );
        assert_eq!(target(&held, &none, "svc").unwrap(), None, "an ECS service isn't an app");
        assert_eq!(target(&held, &none, "env").unwrap(), None, "an environment isn't a machine");
    }

    #[test]
    fn a_subscription_is_read_from_an_azure_id_only() {
        assert_eq!(subscription_of("/subscriptions/abc/resourceGroups/rg").as_deref(), Some("abc"));
        assert_eq!(subscription_of("abc"), None);
        assert_eq!(subscription_of("/subscriptions//resourceGroups/rg"), None);
    }

    #[test]
    fn a_command_is_typed_encoded_in_short_lines_between_its_marks() {
        let argv = ["sh".to_owned(), "-c".to_owned(), format!("echo '{}'; exit 3", "x".repeat(200))];
        let input = typed(&argv);
        let mut lines = input.lines();
        let first = lines.next().unwrap();
        assert_eq!(
            first,
            "printf 'isothrum-%s\\n' start; base64 -d <<'ISOTHRUM_INPUT' | sh; printf 'isothrum-exit:%s\\n' \"$?\"; exit"
        );
        assert!(!first.contains(START) && !first.contains("isothrum-exit:0"), "the echo holds no mark");
        let body: Vec<&str> = lines.by_ref().take_while(|l| *l != END_OF_INPUT).collect();
        assert!(body.len() > 1 && body.iter().all(|l| l.len() <= LINE), "{body:?}");
        let line = argv.iter().map(|w| crate::console::sh_word(w)).collect::<Vec<_>>().join(" ");
        assert_eq!(body.concat(), crate::encoding::base64(format!("{line}\n").as_bytes()));
        assert!(input.ends_with("ISOTHRUM_INPUT\n"));
    }

    #[test]
    fn a_sessions_output_is_between_the_start_and_the_status() {
        let said = lines(&[
            "INFO: Connecting to the container 'web'...",
            "Use ctrl + D to exit.",
            "INFO: Successfully connected to container: 'web'. [ Revision: 'web--abc', Replica: 'web--abc-1']",
            "printf 'isothrum-%s\\n' start; base64 -d <<'ISOTHRUM_INPUT' | sh; printf 'isothrum-exit:%s\\n' \"$?\"; exit\r",
            "ZWNobyBoaQo=\r",
            "ISOTHRUM_INPUT\r",
            "# isothrum-start\r",
            "check: PASS one\r",
            "\r",
            "isothrum-exit:0\r",
            "exit\r",
        ]);
        assert_eq!(read_session(&said), ("check: PASS one".to_owned(), Some(0)));
        let unended = lines(&["isothrum-start", "no newline at its endisothrum-exit:3"]);
        assert_eq!(read_session(&unended), ("no newline at its end".to_owned(), Some(3)));
        let dropped = lines(&["isothrum-start", "a", "ERROR: the websocket closed"]);
        assert_eq!(read_session(&dropped).1, None, "no status: the session ended first");
        let refused = lines(&["ERROR: (ContainerAppNotFound) no such app"]);
        assert_eq!(read_session(&refused), (String::new(), None));
    }
}
