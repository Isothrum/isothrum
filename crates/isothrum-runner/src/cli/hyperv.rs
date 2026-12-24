//! The Hyper-V adapter: the VMs saved to disk by their ids, through its PowerShell module, for
//! what Vagrant's provider doesn't do.

use super::{Call, CliError, argv};
use crate::process::Captured;

/// The tool.
const TOOL: &str = "powershell";

/// Saves each of the VMs `ids` that runs or is paused: its memory goes to disk and is given back
/// to the computer. One that is off, saved already or gone is left as it is.
///
/// Vagrant's `suspend` calls `Suspend-VM`, which keeps the memory and fails on a VM that is off.
pub(crate) async fn save(call: &Call<'_>, ids: &[String]) -> Result<(), CliError<String>> {
    let Some(ids) = quoted(ids) else {
        return Err(CliError::Unexpected {
            tool: TOOL,
            what: "a Hyper-V VM recorded under an id that isn't one".to_owned(),
        });
    };
    if ids.is_empty() {
        return Ok(());
    }
    let script = format!(
        "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; \
         Hyper-V\\Get-VM | Where-Object {{ @({ids}) -contains \"$($_.Id)\" -and @('Running', 'Paused') -contains \"$($_.State)\" }} \
         | ForEach-Object {{ \"Saving $($_.Name)...\"; Hyper-V\\Save-VM -VM $_ }}"
    );
    call.ok(TOOL, argv(["-NoProfile", "-NonInteractive", "-Command", &script]), Captured::reason)
        .await
        .map(drop)
}

/// `ids` as PowerShell's list of strings; none when one isn't a VM's id ([`is_vm_id`]).
fn quoted(ids: &[String]) -> Option<String> {
    let each: Option<Vec<String>> = ids.iter().map(|id| is_vm_id(id).then(|| format!("'{id}'"))).collect();
    Some(each?.join(", "))
}

/// A Hyper-V VM's id as Vagrant records it (a GUID): nothing in it needs quoting in a script.
pub(crate) fn is_vm_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing;
    use crate::process::fake::{FakeProcesses, Reply};

    const ID: &str = "8f92fe42-393c-4362-a73c-a9a32e95401b";

    #[test]
    fn an_id_is_a_guid_never_script() {
        assert!(is_vm_id(ID));
        assert!(!is_vm_id("8f92fe42'; Remove-Item x"));
        assert!(!is_vm_id(""));
    }

    #[tokio::test]
    async fn only_the_given_vms_that_run_or_are_paused_are_saved() {
        let fake = FakeProcesses::script().expect_times("powershell", 1, Reply::ok("Saving web...")).build();
        save(&testing::call(&fake), &[ID.to_owned()]).await.expect("saved");
        let made = fake.made("powershell");
        let script = made.first().and_then(|c| c.args.last()).expect("a script");
        assert!(script.contains(&format!("@('{ID}') -contains")), "{script}");
        assert!(script.contains("@('Running', 'Paused')") && script.contains("Save-VM"), "{script}");
    }

    #[tokio::test]
    async fn no_vm_makes_no_call_and_an_id_that_isnt_one_is_refused() {
        let fake = FakeProcesses::script().build();
        save(&testing::call(&fake), &[]).await.expect("nothing to save");
        let e = save(&testing::call(&fake), &["x'; y".to_owned()]).await.expect_err("not an id");
        assert!(matches!(e, CliError::Unexpected { .. }), "{e}");
        assert_eq!(fake.calls().len(), 0, "no call made");
    }
}
