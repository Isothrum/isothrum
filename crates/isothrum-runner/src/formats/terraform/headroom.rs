//! Room on a Proxmox VE node for the VMs an apply would make, checked before Terraform makes any:
//! a node without the memory free for them lets Terraform make them, then its kernel kills one
//! (the largest, as its guest fills its memory) and the step fails much later, with an SSH
//! session cut or a VM found stopped. Refused at once instead, `server_full`, naming the node,
//! the VMs and the memory.
//!
//! The VMs a step makes are those its plan creates (a plan run first, its lines unsaid: the apply
//! plans again); each one's memory and node are read from the module's `*.tf` files, as bpg's
//! (`memory { dedicated }`, `node_name`) and Telmate's (`memory`, `target_node`) resources write
//! them: a number, or a variable's value where Terraform would take it (the module folder's
//! variable files, the run's `TF_VAR_<name>`, the variable's default), else the provider's
//! default memory (512 MB). A VM whose node or memory is written some other
//! way isn't counted. Each node is asked what it has free for them (`nodes/<node>/status`: the
//! memory available where Proxmox VE 9 says it, else the free); they need their guests' memory and
//! QEMU's share, [`OVERHEAD_PERCENT`] more.
//!
//! Nothing is refused for a run the server can't be asked for (no credentials, no endpoint, a
//! certificate the run doesn't pin and the system doesn't trust, `TF_CLI_ARGS` that may give the
//! variables), that doesn't answer, or whose credentials may not read a node's status: the check
//! is the runner's own, never a reason a run that would have started doesn't. Only a sign-in the
//! server refuses is said, as Terraform's would be.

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
/// the server refuses the run's sign-in (a node's status it won't show is no reason to refuse);
/// as the module's outputs fail to read, when they name its server.
pub(super) async fn check(module: &Module<'_, '_>, state: StateAt<'_>, step: &str) -> Result<()> {
    let cx = module.cx;
    if cx.host_env.sets_terraform_args() {
        tracing::debug!("`TF_CLI_ARGS` may give the module's variables: its VMs' memory isn't counted");
        return Ok(());
    }
    let values = Values::of(cx);
    let declared = declared(&cx.project.files, &|name| values.get(cx, name));
    if declared.is_empty() {
        return Ok(());
    }
    let Some((api, credentials)) = server(module, state).await? else {
        return Ok(());
    };
    let needs = made_by_plan(module, state, &declared).await?;
    if needs.is_empty() {
        return Ok(());
    }
    room_on_nodes(&api, &credentials, needs, step).await
}

/// The Proxmox VE server the run names and how to sign in to it, as [`screen`] reads them; none
/// when the run gives no credentials, no server, or a pin that isn't one (said).
///
/// # Errors
///
/// As the module's outputs fail to read, when the run's values don't name the server.
async fn server(module: &Module<'_, '_>, state: StateAt<'_>) -> Result<Option<(Api, proxmox::Credentials)>> {
    let cx = module.cx;
    let Some(credentials) = screen::credentials(cx) else {
        tracing::debug!("the run gives no Proxmox VE credentials: its node's memory isn't asked");
        return Ok(None);
    };
    let trust = match screen::trust(cx) {
        Ok(trust) => trust,
        Err(e) => {
            tracing::warn!(error = %e, "Proxmox VE's node memory isn't asked");
            return Ok(None);
        }
    };
    let endpoint = match screen::endpoint_var(cx) {
        Some(endpoint) => Some(endpoint),
        None => screen::endpoint_output(module, state).await?,
    };
    let Some(api) = endpoint.and_then(|e| Api::at(&e, trust)) else {
        tracing::info!("the run names no Proxmox VE server: its node's memory isn't asked");
        return Ok(None);
    };
    Ok(Some((api, credentials)))
}

/// What the Proxmox VE VMs the module's plan creates need, by node ([`needs`]).
///
/// # Errors
///
/// The plan's failure, as the apply's would be.
async fn made_by_plan(module: &Module<'_, '_>, state: StateAt<'_>, declared: &BTreeMap<String, Declared>) -> Result<BTreeMap<String, Need>> {
    let planned = tf::plan(&module.call(PLAN_LIMIT, &crate::formats::discard), state)
        .await
        .map_err(|e| module.error("plan", e))?;
    let made: Vec<(&str, &str)> = planned
        .iter()
        .filter(|p| screen::is_proxmox(Some(&p.kind)) && p.action == tf::Action::Create)
        .map(|p| (p.address.as_str(), p.kind.as_str()))
        .collect();
    Ok(needs(declared, &made))
}

/// Refuses step `step` when a node of `needs` hasn't the memory free for its new VMs, asked of
/// `api` once signed in. A node whose status can't be read (the credentials may not audit it, it
/// doesn't answer) isn't refused.
///
/// # Errors
///
/// `server_full`; `server_auth_failed` when the server refuses the sign-in.
async fn room_on_nodes(api: &Api, credentials: &proxmox::Credentials, needs: BTreeMap<String, Need>, step: &str) -> Result<()> {
    let signed = async {
        let client = api.client()?;
        let sign_in = client.sign_in(credentials).await?;
        Ok::<_, proxmox::Failure>((client, sign_in))
    };
    let (client, sign_in) = match signed.await {
        Ok(signed) => signed,
        Err(proxmox::Failure::Refused(status)) => return Err(screen::refused(step, api, status)),
        Err(e) => {
            tracing::warn!(error = %e, "Proxmox VE couldn't be signed in to: its node's memory isn't asked");
            return Ok(());
        }
    };
    for (node, need) in needs {
        let free = match client.node_memory(&sign_in, &node).await {
            Ok(memory) => memory.for_vms(),
            // Credentials the server took, without the right to read the node's status
            // (Sys.Audit): the module's VMs may be made all the same.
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

/// The values the module's variables take, as Terraform gives them (each place over the one
/// before): the variable's default, the run's `TF_VAR_<name>`, `terraform.tfvars`,
/// `terraform.tfvars.json`, then each `*.auto.tfvars` and `*.auto.tfvars.json` in the order of
/// their names. Read once, each a string or a number; a file that doesn't read gives none.
#[derive(Debug, Default)]
struct Values {
    /// The variables' defaults.
    defaults: BTreeMap<String, String>,
    /// What the module folder's variable files set.
    files: BTreeMap<String, String>,
}

impl Values {
    /// The values `cx`'s module reads.
    fn of(cx: &ToolCx<'_>) -> Values {
        let defaults = cx
            .project
            .variables()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| Some((v.name, super::required::scalar_json(&v.default?)?)))
            .collect();
        Values {
            defaults,
            files: super::required::set_by_files(&cx.project.dir),
        }
    }

    /// The value of variable `name`, the run's `TF_VAR_<name>` among them.
    fn get(&self, cx: &ToolCx<'_>, name: &str) -> Option<String> {
        self.files
            .get(name)
            .cloned()
            .or_else(|| cx.var(&format!("{TF_VAR_PREFIX}{name}")))
            .or_else(|| self.defaults.get(name).cloned())
    }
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
