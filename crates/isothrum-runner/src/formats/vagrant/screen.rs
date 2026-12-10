//! A Vagrant VM's screen, found where its hypervisor keeps it, by the VM's own id as Vagrant
//! records it in the run's dotfile (`machines/<machine>/<provider>/id`), never by a name another
//! copy of the project could share.
//!
//! | Provider | Graphical console | Its own app |
//! |---|---|---|
//! | VirtualBox | its remote display (RDP), `VBoxManage showvminfo` | `VBoxManage startvm --type separate` |
//! | libvirt | `virsh domdisplay` (VNC) | `virt-viewer`, else `remote-viewer` |
//! | QEMU | `info vnc` on vagrant-qemu's monitor socket | none |
//! | Hyper-V | none | `vmconnect.exe` |
//! | VMware Desktop | none | Fusion, Workstation, on the VM's `.vmx` |
//! | Parallels | none | Parallels Desktop, on the bundle `prlctl` names |
//! | UTM | none | UTM's `utm://` link, by the name `utmctl` gives |
//! | ESXi | the host API's VNC websocket (a `webmks` ticket) | its Host Client's web console, on the host the run names (`ESXI_HOSTNAME`) |
//!
//! An ESXi VM's screen is asked of the host's API, signed in with the run's `ESXI_USERNAME` and
//! `ESXI_PASSWORD` (vagrant-vmware-esxi's own). Its certificate is checked by the system's trust
//! store, or, when the run gives `ESXI_TLS_FINGERPRINT` (a self-signed certificate's SHA-256), by
//! that fingerprint alone: the password is never sent to a host that isn't verified.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::dotfile::Record;
use super::{dot, providers};
use crate::Result;
use crate::cli::virsh::Display;
use crate::cli::{prlctl, utmctl, vboxmanage, virsh};
use crate::formats::{Seen, SeenMachine, ToolCx};
use crate::graphical::native::{argument, host_name, needs_program, no_app, program};
use crate::graphical::{
    Console, ConsoleOffer, ConsoleProtocol, Endpoint, EsxiWebMks, NativeApp, NativeConsole, NativeNeed, NativeOpen, no_console, on_loopback, why_not,
};
use crate::host_env::LIBVIRT_DEFAULT_URI;
use crate::project::platform::{HostOs, Provider};
use crate::secrets::SecretValue;
use crate::tls::{Fingerprint, Trust};
use crate::tool_output::vboxmanage::Vrde;

/// How long a read of the hypervisor may take.
const READ_LIMIT: Duration = Duration::from_secs(30);

/// The connection vagrant-libvirt uses when nothing names another.
pub(super) const LIBVIRT_URI: &str = "qemu:///system";

/// What VirtualBox's remote display needs.
const VRDE_NOTE: &str = "VirtualBox's remote display needs the Oracle VM VirtualBox Extension Pack, installed before the VM boots";

/// Where VMware Workstation installs on Windows, newest layout first.
const WORKSTATION_WINDOWS: [&str; 2] = [
    r"C:\Program Files (x86)\VMware\VMware Workstation\vmware.exe",
    r"C:\Program Files\VMware\VMware Workstation\vmware.exe",
];

/// Where the macOS apps install.
const FUSION: &str = "/Applications/VMware Fusion.app";
const PARALLELS: &str = "/Applications/Parallels Desktop.app";
const UTM: &str = "/Applications/UTM.app";

/// The run variable vagrant-vmware-esxi reads its host from.
pub(super) const ESXI_HOST_VAR: &str = "ESXI_HOSTNAME";

/// The run variables vagrant-vmware-esxi reads its user and password from.
pub(super) const ESXI_USER_VAR: &str = "ESXI_USERNAME";
pub(super) const ESXI_PASSWORD_VAR: &str = "ESXI_PASSWORD";

/// The run variable that pins the ESXi host's certificate: its SHA-256 fingerprint.
pub(super) const ESXI_PIN_VAR: &str = "ESXI_TLS_FINGERPRINT";

/// The provider Vagrant names `id`.
fn provider_of(id: &str) -> Option<Provider> {
    providers::ALL.into_iter().find(|p| p.id() == id)
}

/// What Vagrant records of `machine`'s VM: on the provider asked for, else the one it was made
/// on; refused when it records none (the machine isn't up).
fn recorded(cx: &ToolCx<'_>, machine: &str) -> Result<(Provider, String)> {
    let records: Vec<Record> = dot(cx).recorded()?.into_iter().filter(|r| r.machine == machine).collect();
    let asked = cx.provider.map(Provider::id);
    let record = records
        .iter()
        .find(|r| Some(r.provider.as_str()) == asked)
        .or_else(|| records.first())
        .ok_or_else(|| no_console(machine, "Vagrant records no VM for it: it isn't up"))?;
    let provider =
        provider_of(&record.provider).ok_or_else(|| no_console(machine, format!("its provider `{}` isn't one this runner knows", record.provider)))?;
    Ok((provider, record.id.clone()))
}

/// What a status says of `machine`'s console: by the provider its VM was made on, with why it
/// can't be shown now when it runs (VirtualBox, libvirt, QEMU are asked); none for a machine not
/// made.
pub(super) async fn offer(cx: &ToolCx<'_>, machine: &SeenMachine) -> Option<ConsoleOffer> {
    let provider = provider_of(machine.kind.as_deref()?)?;
    let runs = machine.state.runs();
    let offer = match provider {
        Provider::Virtualbox => {
            let offer = ConsoleOffer::of(ConsoleProtocol::Rdp, Some(VRDE_NOTE));
            if runs {
                offer.unavailable(why_not(vrde(cx, &machine.name).await))
            } else {
                offer
            }
        }
        Provider::Libvirt | Provider::Qemu => {
            let offer = ConsoleOffer::of(ConsoleProtocol::Vnc, None);
            if runs {
                offer.unavailable(why_not(local(cx, &machine.name, provider).await))
            } else {
                offer
            }
        }
        Provider::VmwareEsxi => ConsoleOffer::of(ConsoleProtocol::Vnc, Some("through the ESXi host's API")),
        other => match app_of(other, providers::this_host()) {
            Some(app) => ConsoleOffer::none(&format!("its hypervisor gives no screen this runner reaches: open it in {}", app.name)),
            None => ConsoleOffer::none("its hypervisor gives no screen this runner reaches"),
        },
    };
    Some(offer)
}

/// Where running `machine`'s console answers, as its hypervisor says.
pub(super) async fn reach(cx: &ToolCx<'_>, machine: &str) -> Result<Console> {
    let (provider, _) = recorded(cx, machine)?;
    match provider {
        Provider::Virtualbox => Ok(Console::new(machine, ConsoleProtocol::Rdp, Endpoint::Loopback(vrde(cx, machine).await?)).with_note(Some(VRDE_NOTE))),
        Provider::Libvirt | Provider::Qemu => Ok(Console::new(
            machine,
            ConsoleProtocol::Vnc,
            Endpoint::Loopback(local(cx, machine, provider).await?),
        )),
        Provider::VmwareEsxi => esxi(cx, machine).await,
        other => Err(no_console(
            machine,
            match app_of(other, providers::this_host()) {
                Some(app) => format!("its hypervisor gives no screen this runner reaches: open it in {}", app.name),
                None => "its hypervisor gives no screen this runner reaches".to_owned(),
            },
        )),
    }
}

/// An ESXi VM's screen: the VNC websocket of a `webmks` ticket the host's API gives for it.
async fn esxi(cx: &ToolCx<'_>, machine: &str) -> Result<Console> {
    let (_, id) = recorded(cx, machine)?;
    let host = esxi_host(cx, machine)?;
    if !id.chars().all(|c| c.is_ascii_digit()) || id.is_empty() {
        return Err(no_console(machine, format!("its ESXi VM id `{}` isn't one", id.escape_debug())));
    }
    let trust = esxi_trust(cx).map_err(|reason| no_console(machine, reason))?;
    let (Some(user), Some(password)) = (cx.var(ESXI_USER_VAR), cx.var(ESXI_PASSWORD_VAR)) else {
        return Err(no_console(
            machine,
            format!("the run gives no ESXi user and password (`{ESXI_USER_VAR}`, `{ESXI_PASSWORD_VAR}`)"),
        ));
    };
    let api = crate::esxi::Api::at(&host, trust)
        .ok_or_else(|| no_console(machine, format!("its ESXi host `{}` isn't a host name or address", host.escape_debug())))?;
    let ticket = match api.screen_ticket(&user, &SecretValue::new(password), &id).await {
        Ok(ticket) => ticket,
        Err(crate::esxi::Failure::Refused) => {
            return Err(crate::error::Error::ServerAuthFailed {
                step: "console".to_owned(),
                server: Some(api.host().to_owned()),
                reason: "the host refused the user and password".to_owned(),
            });
        }
        Err(e) => return Err(no_console(machine, format!("the ESXi host's API didn't open it: {e}"))),
    };
    let port = if ticket.port == 443 { String::new() } else { format!(":{}", ticket.port) };
    let websocket = format!("wss://{}{port}/ticket/{}", api.host(), crate::encoding::percent_encoded(ticket.ticket.expose()));
    let endpoint = Endpoint::EsxiWebMks(EsxiWebMks {
        websocket: SecretValue::new(websocket),
        ticket: ticket.ticket,
        insecure: matches!(trust, Trust::Pinned(_)),
    });
    Ok(Console::new(machine, ConsoleProtocol::Vnc, endpoint).with_note(Some("through the ESXi host's API")))
}

/// How the run trusts the ESXi host's certificate: by its pinned fingerprint
/// (`ESXI_TLS_FINGERPRINT`), else by the system's trust store; why not when the pin isn't one.
pub(super) fn esxi_trust(cx: &ToolCx<'_>) -> std::result::Result<Trust, String> {
    match cx.var(ESXI_PIN_VAR) {
        None => Ok(Trust::System),
        Some(pin) => Fingerprint::parse(&pin)
            .map(|f| Trust::Pinned(Some(f)))
            .ok_or_else(|| format!("`{ESXI_PIN_VAR}` isn't a SHA-256 certificate fingerprint (64 hex digits, colons optional)")),
    }
}

/// The ESXi host the run names, checked to be one.
fn esxi_host(cx: &ToolCx<'_>, machine: &str) -> Result<String> {
    let host = cx
        .var(ESXI_HOST_VAR)
        .ok_or_else(|| no_console(machine, format!("the run names no ESXi host (`{ESXI_HOST_VAR}`)")))?;
    if !host_name(&host) {
        return Err(no_console(
            machine,
            format!("its ESXi host `{}` isn't a host name or IPv4 address", host.escape_debug()),
        ));
    }
    Ok(host)
}

/// The VNC display of a libvirt or QEMU VM.
async fn local(cx: &ToolCx<'_>, machine: &str, provider: Provider) -> Result<std::net::SocketAddr> {
    if provider == Provider::Libvirt {
        libvirt(cx, machine).await
    } else {
        qemu(cx, machine).await
    }
}

/// VirtualBox's remote display of `machine`: on, and on this computer's loopback.
async fn vrde(cx: &ToolCx<'_>, machine: &str) -> Result<std::net::SocketAddr> {
    let (_, uuid) = recorded(cx, machine)?;
    let said = vboxmanage::remote_display(&super::read(cx, READ_LIMIT), &uuid)
        .await
        .map_err(|e| no_console(machine, format!("VirtualBox didn't say how its VM is: {e}")))?;
    match said {
        Vrde::Off => Err(no_console(
            machine,
            "VirtualBox's remote display is off: it needs the Oracle VM VirtualBox Extension Pack, installed before the VM boots (then restart the VM)",
        )),
        Vrde::NotListening => Err(no_console(machine, "VirtualBox's remote display isn't listening: the VM isn't running")),
        Vrde::Unreadable(address) => Err(no_console(
            machine,
            format!("VirtualBox's remote display address `{address}` isn't an IP address"),
        )),
        Vrde::At(at) => on_loopback(machine, at),
    }
}

/// The libvirt connection the run's Vagrant uses: none when `LIBVIRT_DEFAULT_URI` names it
/// (`virsh` reads it itself), else vagrant-libvirt's default.
fn libvirt_uri(cx: &ToolCx<'_>) -> Option<&'static str> {
    cx.var(LIBVIRT_DEFAULT_URI).is_none().then_some(LIBVIRT_URI)
}

/// libvirt's VNC display of `machine`'s domain.
async fn libvirt(cx: &ToolCx<'_>, machine: &str) -> Result<std::net::SocketAddr> {
    let (_, domain) = recorded(cx, machine)?;
    let said = virsh::domdisplay(&super::read(cx, READ_LIMIT), libvirt_uri(cx), &domain)
        .await
        .map_err(|e| no_console(machine, format!("libvirt didn't say where its display is: {e}")))?;
    match said {
        Display::Vnc(at) => on_loopback(machine, at),
        Display::Other(said) => Err(no_console(
            machine,
            format!("libvirt gives it no VNC display (`virsh domdisplay` said `{said}`)"),
        )),
    }
}

/// The text of `path`; none when there is no file there.
fn read_if_there(path: &Path) -> Result<Option<String>> {
    crate::store::if_there(std::fs::read_to_string(path)).map_err(crate::error::Error::io(path, "read"))
}

/// The monitor socket of `machine`'s QEMU: the one vagrant-qemu recorded in its run folder
/// (`<dotfile>/machines/<machine>/qemu/<id>/run/options.yml`, `:monitor_socket:`), else its
/// default under Vagrant's own folder (`$VAGRANT_HOME/tmp/vagrant-qemu/<id>/qemu_socket`).
pub(super) fn monitor_socket(cx: &ToolCx<'_>, machine: &str) -> Result<PathBuf> {
    let (_, id) = recorded(cx, machine)?;
    let options = read_if_there(
        &dot(cx)
            .path
            .join("machines")
            .join(machine)
            .join("qemu")
            .join(&id)
            .join("run")
            .join("options.yml"),
    )?;
    if let Some(socket) = options.as_deref().and_then(crate::tool_output::qemu::recorded_socket) {
        return Ok(socket);
    }
    let home = cx
        .var("VAGRANT_HOME")
        .map(PathBuf::from)
        .or_else(|| cx.var("HOME").map(|h| PathBuf::from(h).join(".vagrant.d")))
        .ok_or_else(|| no_console(machine, "no Vagrant home to find its QEMU monitor in"))?;
    Ok(home.join("tmp").join("vagrant-qemu").join(id).join("qemu_socket"))
}

/// QEMU's VNC display of `machine`, asked of its monitor.
#[cfg(unix)]
async fn qemu(cx: &ToolCx<'_>, machine: &str) -> Result<std::net::SocketAddr> {
    let socket = monitor_socket(cx, machine)?;
    match crate::cli::qemu::vnc_server(&socket).await {
        Ok(Some(at)) => on_loopback(machine, at),
        Ok(None) => Err(no_console(
            machine,
            "its VM was started without a screen (its QEMU has no VNC display): restart it to get one",
        )),
        Err(e) => Err(no_console(machine, format!("its QEMU monitor didn't answer ({}): {e}", socket.display()))),
    }
}

/// QEMU's VNC display of `machine`: none on a host without Unix sockets, where vagrant-qemu's
/// monitor is out of reach.
#[cfg(not(unix))]
fn qemu(cx: &ToolCx<'_>, machine: &str) -> impl Future<Output = Result<std::net::SocketAddr>> {
    let answer = monitor_socket(cx, machine).and_then(|_| Err(no_console(machine, "vagrant-qemu's monitor is a Unix socket, which this host doesn't have")));
    std::future::ready(answer)
}

/// The app VMs of `provider` show in on `host`; none where it has none.
fn app_of(provider: Provider, host: HostOs) -> Option<NativeApp> {
    let mac = |p: &str| NativeNeed::MacApp(PathBuf::from(p));
    let (name, needs) = match provider {
        Provider::Virtualbox => ("VirtualBox", vec![needs_program("VBoxManage")]),
        Provider::Hyperv => ("Hyper-V", vec![needs_program("vmconnect.exe")]),
        Provider::Libvirt => ("virt-viewer", vec![needs_program("virt-viewer"), needs_program("remote-viewer")]),
        Provider::VmwareDesktop => match host {
            HostOs::Macos => ("VMware Fusion", vec![mac(FUSION)]),
            HostOs::Windows => ("VMware Workstation", WORKSTATION_WINDOWS.iter().map(|p| needs_program(p)).collect()),
            HostOs::Linux => ("VMware Workstation", vec![needs_program("vmware")]),
        },
        Provider::Parallels => ("Parallels Desktop", vec![mac(PARALLELS)]),
        Provider::Utm => ("UTM", vec![mac(UTM)]),
        Provider::VmwareEsxi => ("VMware ESXi", vec![NativeNeed::Browser]),
        Provider::Qemu => return None,
    };
    Some(NativeApp::new(name, needs))
}

/// The app the run's VMs show in: their provider's, as the dotfile records it (`seen`), else the
/// one asked for.
pub(super) fn app(cx: &ToolCx<'_>, seen: &Seen) -> Option<NativeApp> {
    let provider = seen.machines.iter().find_map(|m| m.kind.as_deref().and_then(provider_of)).or(cx.provider)?;
    app_of(provider, providers::this_host())
}

/// What opens running `machine` in its provider's app.
pub(super) async fn native(cx: &ToolCx<'_>, machine: &str) -> Result<NativeConsole> {
    let (provider, id) = recorded(cx, machine)?;
    let app = app_of(provider, providers::this_host()).ok_or_else(|| no_app(machine))?;
    let id = argument(machine, &id)?;
    let read = super::read(cx, READ_LIMIT);
    let ways = match provider {
        Provider::Virtualbox => vec![program("VBoxManage", ["startvm", id, "--type", "separate"])],
        Provider::Hyperv => vec![program("vmconnect.exe", ["localhost", "-G", id])],
        Provider::Libvirt => {
            let uri = cx.var(LIBVIRT_DEFAULT_URI).unwrap_or_else(|| LIBVIRT_URI.to_owned());
            let mut ways = vec![program("virt-viewer", ["--connect", argument(machine, &uri)?, id])];
            if let Ok(at) = libvirt(cx, machine).await
                && let Some(display) = crate::tool_output::virsh::vnc_display_number(at.port())
            {
                ways.push(program("remote-viewer", [format!("vnc://{}:{display}", at.ip()).as_str()]));
            }
            ways
        }
        Provider::VmwareDesktop => app
            .needs
            .iter()
            .filter_map(|need| match need {
                NativeNeed::MacApp(bundle) => Some(NativeOpen::MacApp {
                    app: bundle.clone(),
                    args: vec![id.to_owned()],
                }),
                NativeNeed::Program(p) => Some(program(p, [id])),
                NativeNeed::Browser => None,
            })
            .collect(),
        Provider::Parallels => {
            let home = prlctl::home(&read, id)
                .await
                .map_err(|e| no_console(machine, format!("Parallels didn't say where its VM is: {e}")))?;
            vec![NativeOpen::MacApp {
                app: PathBuf::from(PARALLELS),
                args: vec![argument(machine, &home)?.to_owned()],
            }]
        }
        Provider::Utm => {
            let name = utmctl::name_of(&read, id)
                .await
                .map_err(|e| no_console(machine, format!("UTM didn't list its VMs: {e}")))?
                .ok_or_else(|| no_console(machine, "UTM lists no VM with the id Vagrant records"))?;
            vec![NativeOpen::MacApp {
                app: PathBuf::from(UTM),
                args: vec![format!("utm://start?name={}", crate::encoding::percent_encoded(argument(machine, &name)?))],
            }]
        }
        Provider::VmwareEsxi => vec![NativeOpen::Url {
            url: esxi_console(cx, machine, id)?,
        }],
        Provider::Qemu => return Err(no_app(machine)),
    };
    Ok(NativeConsole::new(machine, &app, ways))
}

/// The ESXi Host Client's web console of `machine`'s VM `id`, on the host the run names: it asks
/// for the sign-in first, then shows the VM's screen.
fn esxi_console(cx: &ToolCx<'_>, machine: &str, id: &str) -> Result<String> {
    let host = esxi_host(cx, machine)?;
    if !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(no_console(machine, format!("its ESXi VM id `{}` isn't one", id.escape_debug())));
    }
    Ok(esxi_console_url(&host, id))
}

/// The Host Client at `host` on VM `id`'s console.
fn esxi_console_url(host: &str, id: &str) -> String {
    format!("https://{host}/ui/#/console/{id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_provider_has_its_own_app_or_none() {
        let name = |p: Provider, h: HostOs| app_of(p, h).map(|a| a.name);
        assert_eq!(name(Provider::Virtualbox, HostOs::Linux).as_deref(), Some("VirtualBox"));
        assert_eq!(name(Provider::VmwareDesktop, HostOs::Macos).as_deref(), Some("VMware Fusion"));
        assert_eq!(name(Provider::VmwareDesktop, HostOs::Windows).as_deref(), Some("VMware Workstation"));
        assert_eq!(name(Provider::Qemu, HostOs::Linux), None);
        assert_eq!(name(Provider::VmwareEsxi, HostOs::Windows).as_deref(), Some("VMware ESXi"));
        assert_eq!(provider_of("vmware_desktop"), Some(Provider::VmwareDesktop));
        assert_eq!(provider_of("docker"), None);
    }

    #[test]
    fn an_esxi_vm_opens_in_the_host_clients_web_console() {
        assert_eq!(esxi_console_url("172.16.1.20", "3"), "https://172.16.1.20/ui/#/console/3");
    }
}
