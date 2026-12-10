//! What setup plans for each hypervisor: one KVM holds, Hyper-V's restart, VMware's utility and plugin, and those wanted but not offered.

use super::*;

#[test]
fn a_hypervisor_joined_since_logging_in_asks_for_a_new_login_and_one_that_cant_run_is_blocked() {
    let mut m = bare(HostOs::Linux, vec![status(Provider::Libvirt, true, None)]);
    m.groups_pending = vec!["libvirt".into()];
    assert_eq!(options(&m, false).hypervisors[0].get, [Action::Relogin]);
    m.groups_pending.clear();
    m.providers = vec![status(Provider::Libvirt, true, Some(Unavailable::NoKvm))];
    let o = options(&m, false);
    assert!(cant_run(&m.providers[0]));
    assert_eq!(o.hypervisors[0].get, [Action::Blocked { reason: Unavailable::NoKvm }]);
    assert!(left_alone(&o.hypervisors[0].get[0]).unwrap().fails());
    let p = plan(&m, &o, &wanted(&[SetupPath::Vm], &[]));
    assert_eq!(p.passed_over, [(Provider::Libvirt, PassedOver::CantRun { reason: Unavailable::NoKvm })]);
}

#[test]
fn virtualbox_while_kvm_holds_the_cpus_virtualization_gives_way_unless_wanted_then_kvm_shares_it() {
    let m = bare(
        HostOs::Linux,
        vec![
            status(Provider::Virtualbox, false, Some(Unavailable::KvmHoldsVirtualization)),
            status(Provider::Qemu, false, None),
        ],
    );
    let o = options(&m, false);
    assert_eq!(
        o.hypervisors[0].get,
        [
            Action::Install {
                dependency: Dependency::Virtualbox,
                interactions: vec![PKEXEC],
            },
            Action::ShareVirtualization { interactions: vec![PKEXEC] }
        ]
    );
    assert_eq!(o.hypervisor, Some(Provider::Qemu), "one that just installs comes first");
    let default = plan(&m, &o, &wanted(&[SetupPath::Vm], &[]));
    assert_eq!(default.hypervisor, Some(Provider::Qemu));
    assert_eq!(steps(&default), named(&[("qemu", "install")]));
    let named_vbox = plan(&m, &o, &wanted(&[SetupPath::Vm], &[Provider::Virtualbox]));
    assert_eq!(named_vbox.hypervisor, Some(Provider::Virtualbox));
    assert_eq!(steps(&named_vbox), named(&[("virtualbox", "install"), ("virtualbox", "share")]));
    let share = Action::ShareVirtualization { interactions: vec![PKEXEC] };
    assert!(left_alone(&share).is_none() && !share.ends_pass(), "a setup runs it");
}

#[test]
fn virtualbox_installed_while_kvm_holds_it_is_the_one_kvm_shares_with_or_a_restart_away() {
    let mut m = bare(
        HostOs::Linux,
        vec![
            status(Provider::Virtualbox, true, Some(Unavailable::KvmHoldsVirtualization)),
            status(Provider::Qemu, false, None),
        ],
    );
    let p = plan_of(&m, &wanted(&[SetupPath::Vm], &[]));
    assert_eq!(p.hypervisor, Some(Provider::Virtualbox), "installed: the one its user set up");
    assert_eq!(steps(&p), named(&[("virtualbox", "share")]));
    assert_eq!(
        serde_json::to_value(&p.steps[0].action).unwrap(),
        serde_json::json!({ "kind": "shareVirtualization", "interactions": [{ "kind": "adminPassword", "via": "pkexec" }] })
    );

    // KVM was in use: the option applies from the next restart, which ends the pass.
    m.providers[0] = status(Provider::Virtualbox, true, Some(Unavailable::KvmSharesAfterRestart));
    let restart = plan_of(&m, &wanted(&[SetupPath::Vm], &[]));
    assert_eq!(restart.hypervisor, Some(Provider::Virtualbox));
    assert_eq!(steps(&restart), named(&[("virtualbox", "blocked")]));
    assert!(restart.steps[0].action.ends_pass());
}

#[test]
fn wanted_hypervisors_not_offered_or_not_needed_are_passed_over() {
    let m = bare(HostOs::Linux, vec![status(Provider::Libvirt, false, None), status(Provider::Qemu, false, None)]);
    let p = plan_of(&m, &wanted(&[SetupPath::Vm], &[Provider::Utm, Provider::Qemu, Provider::Libvirt]));
    assert_eq!(p.hypervisor, Some(Provider::Qemu));
    assert_eq!(
        p.passed_over,
        [
            (Provider::Utm, PassedOver::NotOffered),
            (Provider::Libvirt, PassedOver::NotNeeded { chosen: Provider::Qemu }),
        ]
    );
}

#[test]
fn hyper_v_turned_on_waits_for_a_restart_and_vmware_links_out_with_what_vagrant_needs() {
    let mut vmware = status(Provider::VmwareDesktop, false, None);
    vmware.plugin = Some("vagrant-vmware-desktop".into());
    vmware.utility = Some(crate::providers::UtilityState::Missing);
    vmware.needs = needs(false, false, vmware.utility);
    let m = bare(HostOs::Windows, vec![status(Provider::Hyperv, false, None), vmware]);
    let o = options(&m, true);
    assert_eq!(o.hypervisors[0].get[0].kind(), "restart");
    assert_eq!(
        o.hypervisors[1].vagrant.iter().map(Action::kind).collect::<Vec<_>>(),
        ["install"],
        "Vagrant only: VMware's utility and plugin wait for VMware"
    );
    let p = plan(&m, &o, &wanted(&[SetupPath::Vm], &[Provider::VmwareDesktop]));
    assert_eq!(
        p.passed_over,
        [(
            Provider::VmwareDesktop,
            PassedOver::LinksOut {
                url: Some(crate::install::VMWARE_WORKSTATION_PAGE.url.to_owned())
            }
        )]
    );
}

/// A Linux machine with VMware, its Vagrant plugin wanted and its utility missing.
fn vmware_without_its_utility() -> Machine {
    let mut vmware = status(Provider::VmwareDesktop, true, None);
    vmware.plugin = Some("vagrant-vmware-desktop".into());
    vmware.utility = Some(crate::providers::UtilityState::Missing);
    vmware.needs = needs(true, false, vmware.utility);
    bare(HostOs::Linux, vec![vmware])
}

/// Regression: VMware's plugin installed without its utility breaks Vagrant for every provider
/// (studio's QEMU run). It is planned only after the utility's install, in the same plan, or not at
/// all where the utility is its user's to install.
#[test]
fn vmwares_plugin_is_planned_only_after_its_utilitys_install() {
    let vmware = |installed_by_setup: bool| {
        let mut m = vmware_without_its_utility();
        m.packages_installed = installed_by_setup;
        m
    };
    let m = vmware(true);
    let o = options(&m, false);
    assert_eq!(
        o.hypervisors[0].vagrant,
        [
            Action::Install {
                dependency: Dependency::VmwareUtility,
                interactions: vec![PKEXEC],
            },
            Action::Plugin {
                plugin: "vagrant-vmware-desktop".into()
            }
        ]
    );
    let by_hand = options(&vmware(false), false);
    assert_eq!(
        by_hand.hypervisors[0].vagrant.iter().map(Action::kind).collect::<Vec<_>>(),
        ["manual"],
        "the utility is its user's to install: no plugin before it"
    );
}

/// Regression: on Fedora (dnf) the setup offered VMware's utility, which installs through apt
/// only, and queued its plugin after it; on Linux arm64 it offered Vagrant, which HashiCorp ships
/// no build of. Both installs were refused when run. Each is its user's now, with no plugin
/// (Vagrant on Linux arm64 through dnf only, since its source build: the test below).
#[test]
fn an_install_refused_here_is_its_users_and_vmwares_plugin_waits_for_it() {
    let mut m = vmware_without_its_utility();
    m.host.packages = Some(crate::host::Packages::Linux(crate::host::LinuxPackages::Dnf));
    let o = options(&m, false);
    assert_eq!(
        o.own_installs,
        [
            Dependency::SessionManagerPlugin,
            Dependency::Azurecli,
            Dependency::Gcloud,
            Dependency::VmwareUtility
        ]
    );
    let vagrant = &o.hypervisors[0].vagrant;
    assert_eq!(vagrant.iter().map(Action::kind).collect::<Vec<_>>(), ["manual"], "{vagrant:?}");
    assert!(
        matches!(
            &vagrant[0],
            Action::Manual {
                dependency: Some(Dependency::VmwareUtility),
                url: Some(_),
                ..
            }
        ),
        "{vagrant:?}"
    );
}

/// Vagrant on Linux arm64 is built from source through apt only: on a dnf distribution it is its
/// user's, for the distribution; through apt, and on amd64 through dnf, the setup installs it.
#[test]
fn vagrant_on_linux_arm64_is_its_users_through_dnf_only() {
    let mut libvirt = status(Provider::Libvirt, true, None);
    libvirt.needs = vec![Need::Vagrant];
    let mut arm = bare(HostOs::Linux, vec![libvirt]);
    arm.host.arch = crate::host::Arch::Arm64;
    arm.host.packages = Some(crate::host::Packages::Linux(crate::host::LinuxPackages::Dnf));
    assert!(options(&arm, false).own_installs.contains(&Dependency::Vagrant));
    let on_arm = &options(&arm, false).hypervisors[0].vagrant;
    assert!(
        matches!(
            &on_arm[..],
            [Action::Manual {
                reason: ManualReason::Distribution,
                dependency: Some(Dependency::Vagrant),
                ..
            }]
        ),
        "{on_arm:?}"
    );
    for (arch, packages) in [
        (crate::host::Arch::Arm64, crate::host::LinuxPackages::Apt),
        (crate::host::Arch::Amd64, crate::host::LinuxPackages::Dnf),
    ] {
        arm.host.arch = arch;
        arm.host.packages = Some(crate::host::Packages::Linux(packages));
        assert!(!options(&arm, false).own_installs.contains(&Dependency::Vagrant), "{arch:?} {packages:?}");
        assert!(
            matches!(
                &options(&arm, false).hypervisors[0].vagrant[..],
                [Action::Install {
                    dependency: Dependency::Vagrant,
                    ..
                }]
            ),
            "{arch:?} {packages:?}"
        );
    }
}

/// Debian on arm64 (apt) with libvirt installed, and neither Vagrant nor its libvirt plugin, as
/// the machine check finds it there.
fn debian_arm64_without_vagrant() -> Machine {
    let mut libvirt = status(Provider::Libvirt, true, Some(Unavailable::VagrantMissing));
    libvirt.plugin = Some("vagrant-libvirt".into());
    libvirt.plugin_installed = false;
    libvirt.needs = needs(false, false, None);
    let mut m = bare(HostOs::Linux, vec![libvirt]);
    m.host.arch = crate::host::Arch::Arm64;
    m.host.packages = Some(crate::host::Packages::Linux(crate::host::LinuxPackages::Apt));
    m
}

/// On Debian arm64 the setup builds Vagrant from HashiCorp's source, then installs libvirt's
/// plugin through it, as on amd64 with HashiCorp's package. Before, HashiCorp shipping no Linux
/// arm64 build left Vagrant to its user there.
#[test]
fn on_debian_arm64_the_setup_builds_vagrant_then_installs_the_plugin_through_it() {
    let m = debian_arm64_without_vagrant();
    let o = options(&m, false);
    assert_eq!(o.hypervisor, Some(Provider::Libvirt));
    assert!(!o.own_installs.contains(&Dependency::Vagrant), "{:?}", o.own_installs);
    assert_eq!(
        o.hypervisors[0].vagrant,
        [
            Action::Install {
                dependency: Dependency::Vagrant,
                interactions: vec![PKEXEC],
            },
            Action::Plugin {
                plugin: "vagrant-libvirt".into()
            }
        ]
    );
    let on_arm64 = plan_of(&m, &wanted(&[SetupPath::Vm], &[]));
    assert_eq!(steps(&on_arm64), named(&[("vagrant", "install"), ("plugin:vagrant-libvirt", "plugin")]));
    let mut amd64 = m;
    amd64.host.arch = crate::host::Arch::Amd64;
    assert_eq!(steps(&plan_of(&amd64, &wanted(&[SetupPath::Vm], &[]))), steps(&on_arm64));
}

/// Regression: on Linux arm64 the plan left Vagrant to its user, then installed libvirt's plugin
/// with no Vagrant to install it (`vagrant is not available on this machine`). Where Vagrant is
/// still its user's there (a dnf distribution: its source build goes through apt only), the plan
/// says the distribution is why, and the plugin waits for the check after its user's own Vagrant.
#[test]
fn on_a_dnf_linux_arm64_vagrant_is_its_users_and_no_plugin_comes_before_it() {
    let mut m = debian_arm64_without_vagrant();
    m.host.packages = Some(crate::host::Packages::Linux(crate::host::LinuxPackages::Dnf));
    let o = options(&m, false);
    let vagrant = Action::Manual {
        interactions: Vec::new(),
        reason: ManualReason::Distribution,
        dependency: Some(Dependency::Vagrant),
        url: Some("https://developer.hashicorp.com/vagrant/install".into()),
    };
    assert_eq!(o.hypervisor, Some(Provider::Libvirt));
    assert_eq!(o.hypervisors[0].vagrant, std::slice::from_ref(&vagrant));
    assert_eq!(
        left_alone(&vagrant),
        Some(LeftAlone::Distribution {
            dependency: Some(Dependency::Vagrant)
        })
    );

    // The setup's own hypervisor, and one asked for though neither wanted is offered here.
    for asked in [&[][..], &[Provider::Hyperv, Provider::Virtualbox]] {
        let p = plan(&m, &o, &wanted(&[SetupPath::Docker, SetupPath::Vm], asked));
        let vm_steps: Vec<_> = p
            .steps
            .iter()
            .filter(|s| !s.item.starts_with("docker") && !s.item.starts_with("engine:"))
            .collect();
        let expected: Vec<(&str, &Action)> = if asked.is_empty() { vec![("vagrant", &vagrant)] } else { Vec::new() };
        assert_eq!(vm_steps.iter().map(|s| (s.item.as_str(), &s.action)).collect::<Vec<_>>(), expected, "{asked:?}");
    }
    let none_offered = plan(&m, &o, &wanted(&[SetupPath::Vm], &[Provider::Hyperv, Provider::Virtualbox]));
    assert_eq!(none_offered.hypervisor, None);
    assert_eq!(
        none_offered.passed_over,
        [(Provider::Hyperv, PassedOver::NotOffered), (Provider::Virtualbox, PassedOver::NotOffered)]
    );

    // Once its user installed a Vagrant of their own, the next check's plan installs the plugin.
    let mut theirs = m;
    theirs.providers[0].needs = needs(true, false, None);
    let after_theirs = plan_of(&theirs, &wanted(&[SetupPath::Vm], &[]));
    assert_eq!(steps(&after_theirs), named(&[("plugin:vagrant-libvirt", "plugin")]));
}

/// A tool its vendor ships no build of here is left to its user for that reason. No plan makes
/// one today (each tool a setup's plan installs has a build, or a source build, wherever it
/// plans it); an embedder's action may still say it.
#[test]
fn a_tool_without_a_build_here_is_its_users_for_that_reason() {
    let gcloud = Action::Manual {
        interactions: Vec::new(),
        reason: ManualReason::NoBuild,
        dependency: Some(Dependency::Gcloud),
        url: None,
    };
    assert_eq!(
        left_alone(&gcloud),
        Some(LeftAlone::NoBuild {
            dependency: Some(Dependency::Gcloud)
        })
    );
}

/// Vagrant on a Linux without apt or dnf is its user's for the distribution, with no plugin before
/// it either.
#[test]
fn a_vagrant_left_to_its_user_for_the_distribution_has_no_plugin_planned_before_it() {
    let mut m = debian_arm64_without_vagrant();
    m.host.arch = crate::host::Arch::Amd64;
    m.packages_installed = false;
    let vagrant = &options(&m, false).hypervisors[0].vagrant;
    assert!(
        matches!(
            &vagrant[..],
            [Action::Manual {
                reason: ManualReason::Distribution,
                dependency: Some(Dependency::Vagrant),
                ..
            }]
        ),
        "{vagrant:?}"
    );
}
