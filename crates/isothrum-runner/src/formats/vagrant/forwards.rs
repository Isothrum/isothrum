//! The ports a VM forwards from the host, where `vagrant port` can't list them: vagrant-qemu's
//! asked of its QEMU's monitor (`info usernet`), the socket vagrant-qemu records (vagrant-qemu
//! keeps no list of them of its own); Hyper-V's, which forwards none itself, read from Windows'
//! port proxy, where a project's generator relays each published port from 127.0.0.1 to the VM's address
//! (`netsh interface portproxy show v4tov4`, matched to the addresses Hyper-V gives the VM).

use std::collections::{BTreeMap, BTreeSet};

#[cfg(unix)]
use super::screen::monitor_socket;
use crate::events::WarningCode;
use crate::formats::{SeenPort, ToolCx};
use crate::port::{GuestPort, HostPort};
use crate::process::{ProcessSpec, capture};
use crate::project::platform::{Protocol, Provider};

/// The ports `machine`'s QEMU forwards from the host; none, warned (`ports_unknown`), when its
/// monitor can't say: the machine runs on, its ports unknown.
#[cfg(unix)]
pub(super) async fn of_qemu(cx: &ToolCx<'_>, machine: &str) -> Vec<SeenPort> {
    let asked = match monitor_socket(cx, machine) {
        Ok(socket) => crate::cli::qemu::host_forwards(&socket)
            .await
            .map_err(|e| format!("{} didn't answer: {e}", socket.display())),
        Err(e) => Err(e.to_string()),
    };
    match asked {
        Ok(forwards) => forwards
            .into_iter()
            .map(|f| SeenPort {
                guest: GuestPort::new(f.guest),
                host: HostPort::new(f.host),
                protocol: Some(f.protocol),
            })
            .collect(),
        Err(why) => {
            (cx.warn)(
                WarningCode::PortsUnknown,
                &format!("`{machine}`'s forwarded ports are unknown: its QEMU monitor {why}"),
            );
            Vec::new()
        }
    }
}

/// No QEMU monitor is in reach on a host without Unix sockets (vagrant-qemu doesn't run there).
#[cfg(not(unix))]
pub(super) fn of_qemu(cx: &ToolCx<'_>, machine: &str) -> impl Future<Output = Vec<SeenPort>> {
    (cx.warn)(WarningCode::PortsUnknown, &format!("`{machine}`'s forwarded ports are unknown on this host"));
    std::future::ready(Vec::new())
}

/// The ports `machines`' running Hyper-V VMs forward from the host ([`of_hyperv`]), which
/// Vagrant can't list: one read for them all.
pub(super) async fn relayed(cx: &ToolCx<'_>, machines: &mut [crate::formats::SeenMachine]) {
    let hyperv: Vec<String> = machines
        .iter()
        .filter(|m| m.state == crate::status::MachineState::Running && m.kind.as_deref() == Some(Provider::Hyperv.id()))
        .map(|m| m.name.clone())
        .collect();
    if hyperv.is_empty() {
        return;
    }
    let mut found = of_hyperv(cx, &hyperv).await;
    for m in machines {
        if let Some(ports) = found.remove(&m.name) {
            m.published = ports;
        }
    }
}

/// The ports each of `machines` (running Hyper-V VMs) forwards from the host: the port proxy's
/// relays from 127.0.0.1 to one of its addresses, by machine; TCP, the only protocol the port
/// proxy relays. One PowerShell read for them all (the port proxy needs no elevation to be read,
/// Hyper-V only what Vagrant needs). None, warned (`ports_unknown`), when it can't be read: the
/// machines run on, their ports unknown.
pub(super) async fn of_hyperv(cx: &ToolCx<'_>, machines: &[String]) -> BTreeMap<String, Vec<SeenPort>> {
    let ids: Vec<(String, String)> = match super::dot(cx).recorded() {
        Ok(records) => records
            .into_iter()
            .filter(|r| r.provider == Provider::Hyperv.id() && machines.contains(&r.machine) && is_name(&r.machine) && is_vm_id(&r.id))
            .map(|r| (r.machine, r.id))
            .collect(),
        Err(e) => return unknown(cx, machines, &format!("Vagrant's records couldn't be read: {e}")),
    };
    if ids.is_empty() {
        return BTreeMap::new();
    }
    let script = hyperv_script(&ids);
    let spec = ProcessSpec::new("powershell", ["-NoProfile", "-NonInteractive", "-Command", script.as_str()]);
    match capture(cx.processes, &spec).await {
        Ok(out) if out.success() => hyperv_relays(&out.stdout),
        Ok(out) => unknown(cx, machines, &out.stderr_tail.join(" ")),
        Err(e) => unknown(cx, machines, &e.to_string()),
    }
}

/// Warns that `machines`' forwarded ports are unknown, and why: none of them is said.
fn unknown(cx: &ToolCx<'_>, machines: &[String], why: &str) -> BTreeMap<String, Vec<SeenPort>> {
    (cx.warn)(
        WarningCode::PortsUnknown,
        &format!(
            "the forwarded ports of `{}` are unknown: Windows' port proxy {}",
            machines.join("`, `"),
            why.trim()
        ),
    );
    BTreeMap::new()
}

/// A Hyper-V VM's id as Vagrant records it (a GUID): with the machine's name ([`is_name`]), the
/// only text the script is given.
fn is_vm_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// A machine's name as the script may say it: letters, digits, `-` and `_`.
fn is_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The script that says each VM's addresses (`vm <machine> <address>`), then the port proxy's
/// relays as `netsh` lists them. `ids`' machines and ids are checked ([`is_name`], [`is_vm_id`]).
fn hyperv_script(ids: &[(String, String)]) -> String {
    let vms: Vec<String> = ids
        .iter()
        .map(|(machine, id)| {
            format!(r"(Hyper-V\Get-VM -Id '{id}').NetworkAdapters | ForEach-Object {{ $_.IPAddresses }} | ForEach-Object {{ 'vm {machine} ' + $_ }}")
        })
        .collect();
    format!(
        "$ErrorActionPreference = 'Stop'; {}; 'relays'; netsh interface portproxy show v4tov4",
        vms.join("; ")
    )
}

/// The relays of `lines` ([`hyperv_script`]'s output) from 127.0.0.1 to a VM's address, by
/// machine: its host port the relay's, its guest port the one relayed to.
fn hyperv_relays(lines: &[String]) -> BTreeMap<String, Vec<SeenPort>> {
    let mut addresses: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut relays = false;
    let mut out: BTreeMap<String, Vec<SeenPort>> = BTreeMap::new();
    for line in lines {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["relays"] => relays = true,
            ["vm", machine, address] if !relays => {
                addresses.entry((*machine).to_owned()).or_default().insert((*address).to_owned());
            }
            ["127.0.0.1", listen, to, to_port] if relays => {
                let (Ok(host), Ok(guest)) = (listen.parse::<u16>(), to_port.parse::<u16>()) else {
                    continue;
                };
                if let Some((machine, _)) = addresses.iter().find(|(_, at)| at.contains(*to)) {
                    out.entry(machine.clone()).or_default().push(SeenPort {
                        guest: GuestPort::new(guest),
                        host: HostPort::new(host),
                        protocol: Some(Protocol::Tcp),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the script prints on a Hyper-V host: web's and database's addresses (Hyper-V lists
    /// the IPv6 link-local ones too), then `netsh`'s table, a relay to web and one to a VM of
    /// another run.
    const SAID: &str = "vm web 172.24.246.216
vm web 10.20.0.31
vm web fe80::215:5dff:fe00:230c
vm database 172.24.250.217
relays

Listen on ipv4:             Connect to ipv4:

Address         Port        Address         Port
--------------- ----------  --------------- ----------
127.0.0.1       8080        172.24.246.216  80
127.0.0.1       9090        172.24.99.1     80
0.0.0.0         8081        172.24.246.216  81
";

    /// Regression: a Hyper-V VM's port bindings were never shown (Vagrant's Hyper-V provider
    /// can't list forwarded ports), so the app offered the VM's own address instead of
    /// 127.0.0.1:8080, where the project's relay takes its port 80.
    #[test]
    fn a_hyperv_vms_ports_are_the_port_proxy_relays_to_its_addresses() {
        let lines: Vec<String> = SAID.lines().map(str::to_owned).collect();
        let found = hyperv_relays(&lines);
        let web: Vec<(u16, u16)> = found
            .get("web")
            .map(|p| p.iter().map(|p| (p.host.get(), p.guest.get())).collect())
            .unwrap_or_default();
        assert_eq!(web, [(8080, 80)], "from 127.0.0.1 only, to one of its addresses");
        assert!(found.get("web").is_some_and(|p| p.iter().all(|p| p.protocol == Some(Protocol::Tcp))));
        assert!(!found.contains_key("database"), "no relay to it");
    }

    #[test]
    fn the_script_names_each_vm_by_its_checked_id() {
        assert!(is_vm_id("8f92fe42-393c-4362-a73c-a9a32e95401b"));
        assert!(!is_vm_id("8f92fe42'; Remove-Item x"));
        assert!(!is_vm_id(""));
        assert!(is_name("web") && !is_name("web'; x"));
        let script = hyperv_script(&[("web".into(), "8f92fe42-393c-4362-a73c-a9a32e95401b".into())]);
        assert!(script.contains("Get-VM -Id '8f92fe42-393c-4362-a73c-a9a32e95401b'"), "{script}");
        assert!(
            script.contains("'vm web '") && script.ends_with("netsh interface portproxy show v4tov4"),
            "{script}"
        );
    }
}
