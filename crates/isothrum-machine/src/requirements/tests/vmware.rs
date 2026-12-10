//! VMware: its hypervisor and the OVF tool, fetched by hand from Broadcom; its utility and its
//! Vagrant plugin, each planned after what it needs.

use super::*;

#[tokio::test(start_paused = true)]
async fn vmware_and_the_ovf_tool_are_downloads_by_hand_from_broadcom_on_each_os_they_run_on() {
    use crate::install::{BROADCOM_DOWNLOADS, Interaction, OVFTOOL_PAGE, VMWARE_FUSION_PAGE, VMWARE_WORKSTATION_PAGE};
    let root = tempfile::tempdir().unwrap();
    for os in crate::host::ALL_OSES {
        let host = Host {
            os,
            ..crate::testing::linux_host(root.path())
        };
        let (cx, _fake) = on(host, |_| Reply::missing());
        // VMware Workstation Pro (Windows, Linux), VMware Fusion Pro (macOS): Broadcom's portal.
        let vmware = plan(
            &cx,
            Requirement::Hypervisor {
                provider: Provider::VmwareDesktop,
            },
            &Asking::default(),
        );
        let page = if os == HostOs::Macos { VMWARE_FUSION_PAGE } else { VMWARE_WORKSTATION_PAGE };
        assert!(matches!(vmware, Plan::ByHand { page: Some(p) } if p == page), "{os:?}: {vmware:?}");
        let ovftool = plan(&cx, Requirement::Ovftool, &Asking::default());
        assert!(matches!(ovftool, Plan::ByHand { page: Some(OVFTOOL_PAGE) }), "{os:?}: {ovftool:?}");
    }
    assert_eq!(BROADCOM_DOWNLOADS.name, "Broadcom");
    assert!(
        [BROADCOM_DOWNLOADS, VMWARE_FUSION_PAGE, VMWARE_WORKSTATION_PAGE]
            .iter()
            .all(|p| p.url.starts_with("https://support.broadcom.com/group/ecx/"))
    );
    assert!(VMWARE_FUSION_PAGE.url.contains("VMware%20Fusion") && VMWARE_WORKSTATION_PAGE.url.contains("VMware%20Workstation%20Pro"));
    assert_eq!(OVFTOOL_PAGE.url, OVFTOOL_URL);
    assert_eq!(
        OVFTOOL_PAGE.download(),
        Interaction::DownloadByHand {
            vendor: "Broadcom",
            url: OVFTOOL_URL
        }
    );
}

#[tokio::test(start_paused = true)]
async fn the_ovf_tool_is_found_on_the_path_given_else_fetched_by_hand() {
    let root = tempfile::tempdir().unwrap();
    let (cx, _fake) = on(apt_host(root.path()), |_| Reply::missing());
    let missing = needs(&cx, &[Requirement::Ovftool], &Asking::default()).await;
    assert!(missing[0].missing());
    assert!(
        matches!(missing[0].plan, Some(Plan::ByHand { page: Some(p) }) if p.url == OVFTOOL_URL),
        "{missing:?}"
    );

    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("ovftool"), "#!/bin/sh\n").unwrap();
    let path = std::env::join_paths([&bin]).unwrap();
    let asking = Asking {
        path: Some(&path),
        ..Asking::default()
    };
    let found = needs(&cx, &[Requirement::Ovftool], &asking).await;
    assert_eq!(found[0].present, Some(true), "{found:?}");
    assert!(found[0].plan.is_none());
}

/// Regression: VMware's utility was planned as an install on a computer without VMware, so a run
/// that installs what it needs ran it first: its Windows installer exits 1603 ("requires a valid
/// installation of VMware Workstation"), and on Linux its service never answers. It comes after
/// VMware, which its user gets from its vendor.
#[tokio::test(start_paused = true)]
async fn vmwares_utility_comes_after_vmware_which_its_user_gets_first() {
    let (found, _fake) = vagrant_needs(Provider::VmwareDesktop).await;
    let utility = found.iter().find(|n| n.requirement == tool(Dependency::VmwareUtility)).unwrap();
    assert!(utility.missing(), "{utility:?}");
    assert!(
        matches!(
            utility.plan,
            Some(Plan::After {
                requirement: Requirement::Hypervisor {
                    provider: Provider::VmwareDesktop
                }
            })
        ),
        "{utility:?}"
    );
    let vmware = found
        .iter()
        .find(|n| {
            n.requirement
                == Requirement::Hypervisor {
                    provider: Provider::VmwareDesktop,
                }
        })
        .unwrap();
    assert!(matches!(vmware.plan, Some(Plan::ByHand { .. })), "VMware from its vendor first: {vmware:?}");
    // Its plugin too: without VMware's utility it breaks Vagrant for every provider.
    assert!(
        plugin_comes_after(
            &found,
            Requirement::Hypervisor {
                provider: Provider::VmwareDesktop
            }
        ),
        "{found:?}"
    );
    assert_eq!(Dependency::VmwareUtility.serves(), Some(Provider::VmwareDesktop));
    assert!(Dependency::ALL.iter().all(|d| *d == Dependency::VmwareUtility || d.serves().is_none()));
}

/// Regression: VMware's plugin, installed without its utility (studio, which has no VMware), broke
/// every Vagrant command, QEMU's `vagrant status` too. With VMware here it waits for the utility;
/// another provider's plugin waits for nothing.
#[tokio::test(start_paused = true)]
async fn vmwares_plugin_comes_after_its_utility_and_no_other_plugin_waits() {
    let root = tempfile::tempdir().unwrap();
    let (cx, _fake) = on(apt_host(root.path()), |call| {
        let line = call.line();
        if line == "vagrant --version" {
            Reply::ok("Vagrant 2.4.9")
        } else if line == "vagrant plugin list --machine-readable" {
            Reply::ok("")
        } else if line.starts_with("vmrun") {
            Reply::ok("vmrun version 1.17.0 build-24995812")
        } else {
            Reply::missing()
        }
    });
    let found = needs(&cx, &Uses::vagrant(Provider::VmwareDesktop).requirements(), &Asking::default()).await;
    assert!(
        plugin_comes_after(
            &found,
            Requirement::Tool {
                dependency: Dependency::VmwareUtility
            }
        ),
        "{found:?}"
    );
    let utility = found.iter().find(|n| n.requirement == tool(Dependency::VmwareUtility)).unwrap();
    assert!(
        matches!(utility.plan, Some(Plan::Install(_))),
        "VMware is here: its utility installs: {utility:?}"
    );
    let libvirt = needs(&cx, &[Requirement::VagrantPlugin { provider: Provider::Libvirt }], &Asking::default()).await;
    assert!(matches!(libvirt[0].plan, Some(Plan::Install(_))), "{libvirt:?}");
}
