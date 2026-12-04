//! Room on a Proxmox VE node for the VMs an apply would make, checked before Terraform makes any:
//! a node without the memory free for them lets Terraform make them, then its kernel kills one
//! (the largest, as its guest fills its memory) and the step fails much later, with an SSH
//! session cut or a VM found stopped. Refused at once instead, `server_full`, naming the node,
//! the VMs and the memory.
//!
//! The VMs a step makes are those its plan creates (a plan run first, its lines unsaid: the apply
//! plans again); each one's memory and node are read from the module's `*.tf` files, as bpg's
//! (`memory { dedicated }`, `node_name`) and Telmate's (`memory`, `target_node`) resources write
//! them: a number, or a variable the run gives (`TF_VAR_<name>`, else the variable's default),
//! else the provider's default memory (512 MB). A VM whose node or memory is written some other
//! way isn't counted. Each node is asked what it has free for them (`nodes/<node>/status`: the
//! memory available where Proxmox VE 9 says it, else the free); they need their guests' memory and
//! QEMU's share, [`OVERHEAD_PERCENT`] more.
//!
//! Nothing is refused for a run the server can't be asked for (no credentials, no endpoint, a
//! certificate the run doesn't pin and the system doesn't trust) or that doesn't answer: the
//! check is the runner's own, never a reason a run that would have started doesn't.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use super::{Module, screen};
use crate::Result;
use crate::cli::terraform::{self as tf, StateAt};
use crate::error::Error;
use crate::formats::ToolCx;
use crate::host_env::TF_VAR_PREFIX;
use crate::proxmox::{self, Api};

/// What a VM takes beyond its guest's memory, in percent of it: QEMU's own (a 4 GB guest's
/// process held 4.1 GB), and room the node keeps for itself.
pub(super) const OVERHEAD_PERCENT: u64 = 10;

/// The memory bpg's and Telmate's providers give a VM that sets none, in MB.
const PROVIDER_DEFAULT_MB: u64 = 512;

/// How long the plan may take.
const PLAN_LIMIT: Duration = Duration::from_secs(600);

/// A Proxmox VE VM the module declares: its node and guest memory, where the files say them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Declared {
    /// Its node.
    pub(super) node: Option<String>,
    /// Its guest's memory, in MB.
    pub(super) memory_mb: Option<u64>,
}

/// What VMs `made` (machine names) need on one node, in MB, against what it has free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Need {
    /// The VMs.
    pub(super) made: Vec<String>,
    /// Their guests' memory and QEMU's share.
    pub(super) needed_mb: u64,
}

/// Refuses step `step` when a Proxmox VE node hasn't the memory free for the VMs its apply would
/// make ([`Error::ServerFull`]); a module with no Proxmox VE VM, or a run whose server can't be
/// asked, goes on.
///
/// # Errors
///
/// `server_full` as above; the plan's failure as the apply's would be; `server_auth_failed` when
/// the server refuses the run's credentials.
pub(super) async fn check(module: &Module<'_, '_>, state: StateAt<'_>, step: &str) -> Result<()> {
    let cx = module.cx;
    let declared = declared(&cx.project.files, &|name| value(cx, name));
    if declared.is_empty() {
        return Ok(());
    }
    let Some(credentials) = screen::credentials(cx) else {
        tracing::debug!("the run gives no Proxmox VE credentials: its node's memory isn't asked");
        return Ok(());
    };
    let trust = match screen::trust(cx) {
        Ok(trust) => trust,
        Err(e) => {
            tracing::warn!(error = %e, "Proxmox VE's node memory isn't asked");
            return Ok(());
        }
    };
    let Some(api) = cx.var("PROXMOX_VE_ENDPOINT").or_else(|| cx.var("PM_API_URL")).and_then(|e| Api::at(&e, trust)) else {
        tracing::debug!("the run names no Proxmox VE server: its node's memory isn't asked");
        return Ok(());
    };
    let planned = tf::plan(&module.call(PLAN_LIMIT, &crate::formats::discard), state)
        .await
        .map_err(|e| module.error("plan", e))?;
    let made: Vec<(&str, &str)> = planned
        .iter()
        .filter(|p| screen::is_proxmox(Some(&p.kind)) && p.action == tf::Action::Create)
        .map(|p| (p.address.as_str(), p.kind.as_str()))
        .collect();
    for (node, need) in needs(&declared, &made) {
        let free = match free_on(&api, &credentials, &node).await {
            Ok(free) => free,
            Err(proxmox::Failure::Refused(status)) => {
                return Err(Error::ServerAuthFailed {
                    step: step.to_owned(),
                    server: Some(api.server().to_owned()),
                    reason: format!("HTTP {status}"),
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, node, "Proxmox VE's node memory couldn't be read: the apply goes on");
                continue;
            }
        };
        let free_mb = free / (1024 * 1024);
        if need.needed_mb > free_mb {
            return Err(Error::ServerFull {
                step: step.to_owned(),
                server: Some(api.server().to_owned()),
                node,
                machines: need.made,
                needed_mb: need.needed_mb,
                free_mb,
            });
        }
    }
    Ok(())
}

/// What node `node` has free for new VMs, in bytes.
async fn free_on(api: &Api, credentials: &proxmox::Credentials, node: &str) -> std::result::Result<u64, proxmox::Failure> {
    let client = api.client()?;
    let sign_in = client.sign_in(credentials).await?;
    Ok(client.node_memory(&sign_in, node).await?.for_vms())
}

/// The value the run gives variable `name`: its `TF_VAR_<name>`, else the variable's default.
fn value(cx: &ToolCx<'_>, name: &str) -> Option<String> {
    cx.var(&format!("{TF_VAR_PREFIX}{name}")).or_else(|| {
        let defaults = crate::project::variables::variables_of(&cx.project.dir).ok()?;
        let default = defaults.into_iter().find(|v| v.name == name)?.default?;
        match default {
            serde_json::Value::String(s) => Some(s),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    })
}

/// What each node's new VMs (`made`: plan addresses and their types) need, by node: those whose
/// node and memory the files say.
pub(super) fn needs(declared: &BTreeMap<String, Declared>, made: &[(&str, &str)]) -> BTreeMap<String, Need> {
    let mut needs: BTreeMap<String, Need> = BTreeMap::new();
    for &(address, kind) in made {
        let Some(Declared {
            node: Some(node),
            memory_mb: Some(memory_mb),
        }) = declared.get(resource_of(address))
        else {
            tracing::debug!(address, "a Proxmox VE VM whose node or memory the files don't say: not counted");
            continue;
        };
        let need = needs.entry(node.clone()).or_insert(Need {
            made: Vec::new(),
            needed_mb: 0,
        });
        need.made.push(super::machines::machine_name(address, kind));
        need.needed_mb += memory_mb + memory_mb * OVERHEAD_PERCENT / 100;
    }
    needs
}

/// The resource a plan address is an instance of: `type.name`, its index (`[0]`, `["a"]`) off.
fn resource_of(address: &str) -> &str {
    address.split_once('[').map_or(address, |(resource, _)| resource)
}

/// The Proxmox VE VMs the root module's `files` declare, by address (`type.name`), with their node
/// and memory as [`Declared`] reads them; a variable's value from `value`. A file that doesn't
/// read is skipped: Terraform's own plan says what is wrong with it.
pub(super) fn declared(files: &[impl AsRef<Path>], value: &dyn Fn(&str) -> Option<String>) -> BTreeMap<String, Declared> {
    let mut found = BTreeMap::new();
    for file in files.iter().map(AsRef::as_ref).filter(|f| f.extension().is_some_and(|e| e == "tf")) {
        let Ok(module) = std::fs::read_to_string(file).map_err(drop).and_then(|t| hcl::parse(&t).map_err(drop)) else {
            continue;
        };
        for block in module.blocks().filter(|b| b.identifier() == "resource") {
            let [kind, name] = block.labels() else { continue };
            let (bpg, telmate) = (kind.as_str() == "proxmox_virtual_environment_vm", kind.as_str() == "proxmox_vm_qemu");
            if !bpg && !telmate {
                continue;
            }
            let body = block.body();
            let attribute = |key: &str| body.attributes().find(|a| a.key() == key).map(hcl::Attribute::expr);
            let node = attribute(if bpg { "node_name" } else { "target_node" }).and_then(|e| text(e, value));
            let memory_mb = if bpg {
                match body.blocks().find(|b| b.identifier() == "memory") {
                    None => Some(PROVIDER_DEFAULT_MB),
                    Some(memory) => match memory.body().attributes().find(|a| a.key() == "dedicated") {
                        None => Some(PROVIDER_DEFAULT_MB),
                        Some(dedicated) => number(dedicated.expr(), value),
                    },
                }
            } else {
                attribute("memory").map_or(Some(PROVIDER_DEFAULT_MB), |e| number(e, value))
            };
            found.insert(format!("{}.{}", kind.as_str(), name.as_str()), Declared { node, memory_mb });
        }
    }
    found
}

/// `expr` as text: a string, or a variable the run gives.
fn text(expr: &hcl::Expression, value: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    match expr {
        hcl::Expression::String(s) => Some(s.clone()),
        other => variable(other).and_then(value),
    }
}

/// `expr` as a whole number: a number, or a variable the run gives one in.
fn number(expr: &hcl::Expression, value: &dyn Fn(&str) -> Option<String>) -> Option<u64> {
    match expr {
        hcl::Expression::Number(n) => n.as_u64(),
        other => variable(other).and_then(value).and_then(|v| v.trim().parse().ok()),
    }
}

/// The variable `expr` reads, when it is a plain `var.<name>`.
fn variable(expr: &hcl::Expression) -> Option<&str> {
    let hcl::Expression::Traversal(t) = expr else { return None };
    let (hcl::Expression::Variable(root), [hcl::TraversalOperator::GetAttr(name)]) = (&t.expr, t.operators.as_slice()) else {
        return None;
    };
    (root.as_str() == "var").then_some(name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODULE: &str = r#"
variable "node" { type = string }
variable "box_mb" { default = 4096 }
resource "proxmox_virtual_environment_vm" "router" {
  node_name = var.node
  memory { dedicated = 512 }
}
resource "proxmox_virtual_environment_vm" "web" {
  node_name = "pve"
  memory { dedicated = 1024 }
}
resource "proxmox_virtual_environment_vm" "worker" {
  node_name = var.node
  memory { dedicated = var.box_mb }
}
resource "proxmox_virtual_environment_vm" "bare" {
  node_name = "pve"
}
resource "proxmox_virtual_environment_vm" "elsewhere" {
  node_name = local.node
  memory { dedicated = 2048 }
}
resource "proxmox_vm_qemu" "old" {
  target_node = "pve2"
  memory = 2048
}
resource "aws_instance" "not_proxmox" {}
"#;

    fn declared_in(module: &str) -> BTreeMap<String, Declared> {
        let dir = isothrum_test_support::dir_with(&[("main.tf", module)]).unwrap();
        let values = |name: &str| match name {
            "node" => Some("pve".to_owned()),
            "box_mb" => Some("4096".to_owned()),
            _ => None,
        };
        declared(&[dir.path().join("main.tf")], &values)
    }

    #[test]
    fn each_proxmox_vm_is_read_with_its_node_and_memory_as_the_run_gives_them() {
        let d = declared_in(MODULE);
        let at = |a: &str| d.get(a).cloned().unwrap();
        let vm = |node: Option<&str>, memory_mb: Option<u64>| Declared {
            node: node.map(str::to_owned),
            memory_mb,
        };
        assert_eq!(at("proxmox_virtual_environment_vm.router"), vm(Some("pve"), Some(512)), "a variable's value");
        assert_eq!(
            at("proxmox_virtual_environment_vm.worker"),
            vm(Some("pve"), Some(4096)),
            "memory from a variable"
        );
        assert_eq!(
            at("proxmox_virtual_environment_vm.bare"),
            vm(Some("pve"), Some(PROVIDER_DEFAULT_MB)),
            "the provider's default"
        );
        assert_eq!(
            at("proxmox_virtual_environment_vm.elsewhere"),
            vm(None, Some(2048)),
            "a node written otherwise isn't read"
        );
        assert_eq!(at("proxmox_vm_qemu.old"), vm(Some("pve2"), Some(2048)), "Telmate's");
        assert!(!d.contains_key("aws_instance.not_proxmox"));
    }

    #[test]
    fn the_vms_a_plan_makes_need_their_memory_and_qemus_share_by_node() {
        let d = declared_in(MODULE);
        // A VM added to a running module: only it is made.
        let vm = "proxmox_virtual_environment_vm";
        let box_only = needs(&d, &[("proxmox_virtual_environment_vm.worker", vm)]);
        assert_eq!(
            box_only["pve"],
            Need {
                made: vec!["worker".into()],
                needed_mb: 4096 + 409
            }
        );
        // A fresh start: every VM, by node; one whose node isn't read isn't counted.
        let all = needs(
            &d,
            &[
                ("proxmox_virtual_environment_vm.router", vm),
                ("proxmox_virtual_environment_vm.web", vm),
                ("proxmox_virtual_environment_vm.elsewhere", vm),
                ("proxmox_vm_qemu.old[0]", "proxmox_vm_qemu"),
            ],
        );
        assert_eq!(all["pve"].needed_mb, 512 + 51 + 1024 + 102);
        assert_eq!(
            all["pve2"],
            Need {
                made: vec!["old[0]".into()],
                needed_mb: 2048 + 204
            }
        );
        assert_eq!(all.len(), 2);
    }
}
