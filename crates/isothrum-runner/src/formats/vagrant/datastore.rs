//! The datastore an ESXi run's VMs' disks go on when the run names none (`ESXI_DATASTORE`):
//! vagrant-vmware-esxi would pick the one `esxcli` lists with the most room, the host's own
//! system volume (`OSDATA`, VMFS-L) among them, which takes no VM. The runner asks the host's API
//! instead, which lists only datastores, and gives the plugin the roomiest that holds VMs' disks
//! ([`crate::esxi::roomiest`]). When the host can't be asked, the plugin picks, as before.

use super::ToolCx;
use super::screen::{ESXI_HOST_VAR, ESXI_PASSWORD_VAR, ESXI_USER_VAR, esxi_trust};
use crate::project::platform::Provider;
use crate::secrets::SecretValue;

/// The run variable vagrant-vmware-esxi's Vagrantfiles read the datastore from.
pub(super) const VAR: &str = "ESXI_DATASTORE";

/// The datastore variable to add to a `vagrant up` of `cx`: on ESXi, when the run names none,
/// the host's roomiest datastore for VMs' disks; none otherwise, or when the host can't say.
pub(super) async fn picked(cx: &ToolCx<'_>) -> Option<(String, String)> {
    if cx.provider != Some(Provider::VmwareEsxi) || cx.var(VAR).is_some() {
        return None;
    }
    match roomiest(cx).await {
        Ok(Some(name)) => {
            tracing::info!(run = %cx.run, datastore = %name, "the run names no ESXi datastore: its VMs' disks go on the roomiest");
            Some((VAR.to_owned(), name))
        }
        Ok(None) => {
            tracing::warn!(run = %cx.run, "the ESXi host lists no datastore for VMs' disks: the plugin picks one");
            None
        }
        Err(reason) => {
            tracing::warn!(run = %cx.run, %reason, "the ESXi host's datastores couldn't be read: the plugin picks one");
            None
        }
    }
}

/// The name of the host's roomiest datastore for VMs' disks, as its API says.
async fn roomiest(cx: &ToolCx<'_>) -> Result<Option<String>, String> {
    let host = cx.var(ESXI_HOST_VAR).ok_or_else(|| format!("the run names no ESXi host (`{ESXI_HOST_VAR}`)"))?;
    let trust = esxi_trust(cx)?;
    let (Some(user), Some(password)) = (cx.var(ESXI_USER_VAR), cx.var(ESXI_PASSWORD_VAR)) else {
        return Err(format!("the run gives no ESXi user and password (`{ESXI_USER_VAR}`, `{ESXI_PASSWORD_VAR}`)"));
    };
    let api = crate::esxi::Api::at(&host, trust).ok_or_else(|| format!("the ESXi host `{}` isn't a host name or address", host.escape_debug()))?;
    let stores = api.datastores(&user, &SecretValue::new(password)).await.map_err(|e| e.to_string())?;
    Ok(crate::esxi::roomiest(&stores).map(|d| d.name.clone()))
}
