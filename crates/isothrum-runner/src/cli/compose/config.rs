//! `docker compose config --format json`, read: the ports each service publishes, the service
//! whose network namespace each joins and the images a start pulls or builds, parsed once at the boundary into typed fields (unknown
//! fields skipped), and the override that pins those Docker would give an ephemeral host port.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{Failure, Project, TOOL};
use crate::cli::{Call, CliError, argv};
use crate::project::platform::Protocol;

/// What this adapter reads of the config.
#[derive(Debug, Deserialize)]
struct ComposeConfig {
    services: BTreeMap<String, Service>,
}

/// A service of the config: its published ports, its network mode, its image and whether it is
/// built.
#[derive(Debug, Default, Deserialize)]
struct Service {
    #[serde(default)]
    ports: Vec<PortEntry>,
    /// `service:<name>` for one that joins another's network namespace.
    network_mode: Option<String>,
    /// The image it runs.
    image: Option<String>,
    /// How it is built, for one that is (its image is then built, not pulled).
    build: Option<serde::de::IgnoredAny>,
    /// Its labels ([`JOB_LABEL`] among them).
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

/// `isothrum.job: "true"` marks a one-shot service no running service waits for (a set-up job):
/// Compose's `up --wait` fails when such a one-shot exits, even with 0, so a start starts it
/// after the rest is up, then waits for it to end with `wait`. A project's own convention for
/// Isothrum, as any project's file may carry it.
pub(crate) const JOB_LABEL: &str = "isothrum.job";

/// The services a start starts, split by [`JOB_LABEL`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Started {
    /// Those started and waited for first (the jobs they need start with them).
    pub(crate) rest: Vec<String>,
    /// The jobs started after them, then waited for.
    pub(crate) jobs: Vec<String>,
}

/// The services `config` (what `config --format json` printed) starts, split by [`JOB_LABEL`].
pub(crate) fn started_of(config: &str) -> Result<Started, String> {
    let read: ComposeConfig = serde_json::from_str(config).map_err(|e| format!("not the config Compose prints: {e}"))?;
    let (jobs, rest): (Vec<_>, Vec<_>) = read
        .services
        .into_iter()
        .partition(|(_, svc)| svc.labels.get(JOB_LABEL).is_some_and(|v| v == "true"));
    Ok(Started {
        rest: rest.into_iter().map(|(n, _)| n).collect(),
        jobs: jobs.into_iter().map(|(n, _)| n).collect(),
    })
}

/// The services `project` starts, split by [`JOB_LABEL`].
pub(crate) async fn started(call: &Call<'_>, project: &Project<'_>) -> Result<Started, CliError<Failure>> {
    let out = call.ok(TOOL, project.args(argv(["config", "--format", "json"])), Failure::of).await?;
    started_of(&out.stdout.join("\n")).map_err(|what| CliError::Unexpected { tool: TOOL, what })
}

/// A published port as the config writes it (numbers, or strings holding them).
#[derive(Debug, Deserialize)]
struct PortEntry {
    target: Option<PortNumber>,
    protocol: Option<String>,
    host_ip: Option<String>,
    published: Option<PortNumber>,
}

/// A port number the config writes as a number or as a string.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PortNumber {
    Number(u64),
    Text(String),
}

impl PortNumber {
    fn as_u16(&self) -> Option<u16> {
        let n = match self {
            PortNumber::Number(n) => *n,
            PortNumber::Text(s) => s.parse().ok()?,
        };
        u16::try_from(n).ok().filter(|n| *n > 0)
    }
}

/// One port a service publishes: its container port, protocol, host address, and host port
/// (`None`: ephemeral, Docker picks one each time the container starts).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, Deserialize)]
pub(crate) struct ConfigPort {
    pub(crate) service: String,
    pub(crate) target: u16,
    pub(crate) protocol: Protocol,
    pub(crate) host_ip: Option<String>,
    pub(crate) published: Option<u16>,
}

/// The ports `config` (what `config --format json` printed) publishes, or why it can't be read:
/// not the JSON Compose prints, or a port with no target or another protocol than tcp and udp
/// (the whole config is then unreadable: no half pinning).
pub(crate) fn ports_of(config: &str) -> Result<Vec<ConfigPort>, String> {
    let read: ComposeConfig = serde_json::from_str(config).map_err(|e| format!("not the config Compose prints: {e}"))?;
    let mut out = Vec::new();
    for (service, svc) in read.services {
        for p in svc.ports {
            let protocol = match p.protocol.as_deref().unwrap_or("tcp") {
                "tcp" => Protocol::Tcp,
                "udp" => Protocol::Udp,
                other => return Err(format!("a port of `{service}` has the protocol `{other}`, neither tcp nor udp")),
            };
            out.push(ConfigPort {
                target: p
                    .target
                    .as_ref()
                    .and_then(PortNumber::as_u16)
                    .ok_or_else(|| format!("a port of `{service}` has no target"))?,
                protocol,
                host_ip: p.host_ip.filter(|i| !i.is_empty()),
                published: p.published.as_ref().and_then(PortNumber::as_u16),
                service: service.clone(),
            });
        }
    }
    Ok(out)
}

/// The ports `project` publishes, as `config --format json` says: of the services it starts, or
/// of `services` alone when given (a service under a profile is in it when named).
pub(crate) async fn ports(call: &Call<'_>, project: &Project<'_>, services: &[String]) -> Result<Vec<ConfigPort>, CliError<Failure>> {
    let mut args = argv(["config", "--format", "json"]);
    args.extend(services.iter().cloned());
    let out = call.ok(TOOL, project.args(args), Failure::of).await?;
    ports_of(&out.stdout.join("\n")).map_err(|what| CliError::Unexpected { tool: TOOL, what })
}

/// The images `config` (what `config --format json` printed) has a start of project `project`
/// pull or build: each service's image, a built one with no image named as Compose names it
/// (`<project>-<service>`), each once.
pub(crate) fn images_of(config: &str, project: &str) -> Result<Vec<String>, String> {
    let read: ComposeConfig = serde_json::from_str(config).map_err(|e| format!("not the config Compose prints: {e}"))?;
    let images: std::collections::BTreeSet<String> = read
        .services
        .into_iter()
        .filter_map(|(service, svc)| match svc.image.filter(|i| !i.is_empty()) {
            Some(image) => Some(image),
            None => svc.build.is_some().then(|| format!("{project}-{service}")),
        })
        .collect();
    Ok(images.into_iter().collect())
}

/// The images a start of `project` pulls or builds ([`images_of`]): of the services it starts, or
/// of `services` alone when given (a service under a profile is in it when named).
pub(crate) async fn images(call: &Call<'_>, project: &Project<'_>, services: &[String]) -> Result<Vec<String>, CliError<Failure>> {
    let mut args = argv(["config", "--format", "json"]);
    args.extend(services.iter().cloned());
    let out = call.ok(TOOL, project.args(args), Failure::of).await?;
    images_of(&out.stdout.join("\n"), project.name).map_err(|what| CliError::Unexpected { tool: TOOL, what })
}

/// Each service that joins another's network namespace (`network_mode: service:<host>`), with
/// that host, as `config` (what `config --format json` printed) says.
pub(crate) fn namespace_hosts_of(config: &str) -> Result<BTreeMap<String, String>, String> {
    let read: ComposeConfig = serde_json::from_str(config).map_err(|e| format!("not the config Compose prints: {e}"))?;
    Ok(read
        .services
        .into_iter()
        .filter_map(|(service, svc)| Some((service, svc.network_mode?.strip_prefix("service:")?.to_owned())))
        .collect())
}

/// Each service `project` starts that joins another's network namespace, with that host.
pub(crate) async fn namespace_hosts(call: &Call<'_>, project: &Project<'_>) -> Result<BTreeMap<String, String>, CliError<Failure>> {
    let out = call.ok(TOOL, project.args(argv(["config", "--format", "json"])), Failure::of).await?;
    namespace_hosts_of(&out.stdout.join("\n")).map_err(|what| CliError::Unexpected { tool: TOOL, what })
}

/// The override that pins `ports`' ephemeral ones to `pinned` (each one's host port, by its
/// place in `ports`): each service with one gets its whole `ports` list again (`!override`, or
/// Compose would add the entries). `None` when no port is ephemeral.
pub(crate) fn pins_override(ports: &[ConfigPort], host_of: impl Fn(&ConfigPort) -> Option<u16>) -> Option<String> {
    let mut services: Vec<&str> = Vec::new();
    for p in ports.iter().filter(|p| p.published.is_none()) {
        if !services.contains(&p.service.as_str()) {
            services.push(&p.service);
        }
    }
    if services.is_empty() {
        return None;
    }
    let mut lines = vec![
        "# Written by the Isothrum runner: the run's host ports, kept until it is brought down.".to_owned(),
        "services:".to_owned(),
    ];
    for service in services {
        lines.push(format!("  {}:", yaml_str(service)));
        lines.push("    ports: !override".to_owned());
        for p in ports.iter().filter(|p| p.service == service) {
            let Some(host) = p.published.or_else(|| host_of(p)) else { continue };
            // An IPv6 address goes in brackets, or its colons read as the port separators.
            let ip = p
                .host_ip
                .as_deref()
                .map(|i| if i.contains(':') { format!("[{i}]:") } else { format!("{i}:") })
                .unwrap_or_default();
            let protocol = crate::encoding::wire_name(&p.protocol);
            lines.push(format!("      - {}", yaml_str(&format!("{ip}{host}:{}/{protocol}", p.target))));
        }
    }
    Some(lines.join("\n") + "\n")
}

/// A double-quoted YAML scalar: JSON's quoting, every non-ASCII character escaped too (YAML reads
/// NEL, LS and PS as line breaks).
fn yaml_str(s: &str) -> String {
    let mut out = String::new();
    for c in serde_json::Value::from(s).to_string().chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.extend(format!("\\u{unit:04x}").chars());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Docker Compose 5.6 printed of a service publishing `"80"`, `"127.0.0.1::443"`,
    /// `"8080:8080"` and `"[::1]::53/udp"`.
    const CONFIG: &str = include_str!("../../tool_output/fixtures/compose/5.6-config-ports.json");

    #[test]
    fn the_configs_ports_are_read_with_their_address_and_protocol_and_ephemeral_ones_have_no_host_port() {
        let ports = ports_of(CONFIG).expect("read");
        let read: Vec<(u16, Protocol, Option<&str>, Option<u16>)> = ports.iter().map(|p| (p.target, p.protocol, p.host_ip.as_deref(), p.published)).collect();
        assert_eq!(
            read,
            [
                (80, Protocol::Tcp, None, None),
                (443, Protocol::Tcp, Some("127.0.0.1"), None),
                (8080, Protocol::Tcp, None, Some(8080)),
                (53, Protocol::Udp, Some("::1"), None)
            ]
        );
    }

    #[test]
    fn the_override_pins_each_ephemeral_port_and_writes_the_services_other_ports_again() {
        let ports = ports_of(CONFIG).expect("read");
        let pinned = pins_override(&ports, |p| Some(41000 + p.target)).expect("an override");
        assert_eq!(
            pinned,
            "# Written by the Isothrum runner: the run's host ports, kept until it is brought down.\nservices:\n  \"web\":\n    ports: !override\n      - \"41080:80/tcp\"\n      - \"127.0.0.1:41443:443/tcp\"\n      - \"8080:8080/tcp\"\n      - \"[::1]:41053:53/udp\"\n"
        );
        let fixed: Vec<ConfigPort> = ports.into_iter().filter(|p| p.published.is_some()).collect();
        assert_eq!(pins_override(&fixed, |_| None), None, "nothing ephemeral, nothing to override");
    }

    #[test]
    fn a_port_with_no_target_or_another_protocol_than_tcp_and_udp_makes_the_config_unreadable() {
        for (config, why) in [
            (r#"{"services": {"web": {"ports": [{"published": "80"}]}}}"#, "a port of `web` has no target"),
            // Regression: a protocol other than `udp` read as TCP, and its port was pinned as one.
            (
                r#"{"services": {"web": {"ports": [{"target": 9, "protocol": "sctp"}]}}}"#,
                "a port of `web` has the protocol `sctp`, neither tcp nor udp",
            ),
        ] {
            let read = ports_of(config);
            assert!(read.as_ref().is_err_and(|e| e.starts_with(why)), "{config}: {read:?}");
        }
    }

    #[test]
    fn a_service_joining_the_network_namespace_of_another_is_read_with_its_host_and_no_other_mode_is() {
        let config = r#"{"services": {"web": {}, "routes": {"network_mode": "service:web"}, "tools": {"network_mode": "host"}, "old": {"network_mode": "container:abc"}}}"#;
        let hosts = namespace_hosts_of(config).expect("read");
        assert_eq!(hosts.into_iter().collect::<Vec<_>>(), [("routes".to_owned(), "web".to_owned())]);
    }

    #[test]
    fn the_jobs_a_project_labels_start_after_the_rest_and_nothing_else_is_one() {
        let config = r#"{"services": {"web": {"labels": {"com.example.tier": "front"}}, "db": {},
            "seed": {"labels": {"isothrum.job": "true"}}, "migrate": {"labels": {"isothrum.job": "false"}}}}"#;
        assert_eq!(
            started_of(config).expect("read"),
            Started {
                rest: vec!["db".to_owned(), "migrate".to_owned(), "web".to_owned()],
                jobs: vec!["seed".to_owned()],
            }
        );
        assert_eq!(started_of(r#"{"services": {"web": {}}}"#).expect("read").jobs, Vec::<String>::new());
    }

    #[test]
    fn a_start_pulls_or_builds_the_image_of_each_service_once() {
        let config = r#"{"services": {"web": {"image": "nginx:1.27"}, "api": {"image": "app:dev", "build": {"context": "."}},
            "worker": {"image": "nginx:1.27"}, "db": {"image": "postgres:17"}, "seed": {"build": {"context": "seed"}}, "tools": {}}}"#;
        assert_eq!(
            images_of(config, "stack").expect("read"),
            ["app:dev", "nginx:1.27", "postgres:17", "stack-seed"]
        );
    }

    /// A config that can't be read is an error, never a project with no port (which would let
    /// every port through the free-ports check), and says why. Regression: serde's error was
    /// dropped, and the step's failure said only that the config couldn't be read.
    #[test]
    fn a_config_that_cant_be_read_says_why() {
        for (config, why) in [("not json", "expected ident"), ("{\"services\": 3}", "invalid type: integer `3`")] {
            let refused = ports_of(config).expect_err(config);
            assert!(
                refused.starts_with("not the config Compose prints: ") && refused.contains(why),
                "{config}: {refused}"
            );
        }
    }
}
