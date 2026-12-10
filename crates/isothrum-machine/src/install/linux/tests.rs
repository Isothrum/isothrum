use super::*;
use crate::install::command_line;

/// Root steps through pkexec, with no proxy.
fn prompted() -> Root {
    Root {
        elevation: Elevation::Prompt,
        proxy: Vec::new(),
    }
}

/// `set -e` stopping at a failure before a script's last command: no root script chains with `&&`.
mod root_chains;

#[test]
fn every_tool_installs_on_apt_and_each_one_but_the_apt_only_ones_on_dnf() {
    // The Session Manager plugin is its user's, from AWS's page, on every distribution.
    for packages in [LinuxPackages::Apt, LinuxPackages::Dnf] {
        let plugin = install(
            Dependency::SessionManagerPlugin,
            Some(Packages::Linux(packages)),
            Arch::Amd64,
            None,
            &prompted(),
        );
        assert!(matches!(plugin, Err(Refusal::NoBuild { .. })), "{plugin:?}");
    }
    let installed = |d: &Dependency| d.runs_on(HostOs::Linux) && d.no_build(HostOs::Linux, Arch::Amd64).is_none();
    for dep in Dependency::ALL.into_iter().filter(installed) {
        let apt = install(dep, Some(Packages::Linux(LinuxPackages::Apt)), Arch::Amd64, Some("ada"), &prompted()).unwrap();
        assert_eq!((apt.len(), apt[0].program.as_str()), (1, "pkexec"), "{dep:?}");
        assert_eq!(apt[0].args[..3], ["env", "sh", "-c"], "{dep:?}");
        let dnf = install(dep, Some(Packages::Linux(LinuxPackages::Dnf)), Arch::Amd64, Some("ada"), &prompted());
        match dep {
            Dependency::Azurecli | Dependency::Gcloud | Dependency::VmwareUtility => assert_eq!(dnf.unwrap_err(), Refusal::AptOnly { dependency: dep }),
            _ => assert!(dnf.is_ok(), "{dep:?}"),
        }
    }
}

#[test]
fn a_hypervisors_install_brings_every_program_its_vms_need_beside_it() {
    // Regression: QEMU and libvirt installed without genisoimage (mkisofs) and virtiofsd read as
    // not installed, and their VMs failed to start. Each program on its provider's list
    // (`providers::helpers`, which its detection reads) comes with its install, apt's and dnf's.
    let mut checked = 0;
    for dep in Dependency::ALL.into_iter().filter(|d| d.runs_on(HostOs::Linux)) {
        let Some(provider) = dep.hypervisor() else { continue };
        for packages in [LinuxPackages::Apt, LinuxPackages::Dnf] {
            let steps = install(dep, Some(Packages::Linux(packages)), Arch::Amd64, Some("ada"), &prompted()).unwrap();
            let script = steps[0].args.last().unwrap();
            for helper in crate::providers::helpers(provider, HostOs::Linux) {
                let package = helper.package(packages);
                let brought = script.split(|c: char| c.is_whitespace() || c == ';').any(|w| w == package);
                assert!(brought, "{dep:?} through {packages:?} brings {package}: {script}");
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 6, "QEMU's mkisofs and virtiofsd, libvirt's virtiofsd, through apt and dnf");
}

#[test]
fn what_doesnt_run_on_linux_or_without_a_package_manager_is_refused() {
    for dep in [Dependency::Wsl, Dependency::Hyperv, Dependency::Utm] {
        let refused = Refusal::NotHere {
            dependency: dep,
            os: HostOs::Linux,
        };
        assert_eq!(
            install(dep, Some(Packages::Linux(LinuxPackages::Apt)), Arch::Amd64, None, &prompted()).unwrap_err(),
            refused
        );
        assert_eq!(
            uninstall(dep, Some(Packages::Linux(LinuxPackages::Apt)), &[], &prompted()).unwrap_err(),
            refused
        );
    }
    assert_eq!(
        install(Dependency::Docker, None, Arch::Amd64, None, &prompted()).unwrap_err(),
        Refusal::WithoutPackages {
            dependency: Dependency::Docker
        }
    );
    // The AWS CLI is a folder anywhere: removed without a package manager, when its install
    // added it.
    assert!(uninstall(Dependency::Awscli, None, &[Item::Tool(Dependency::Awscli)], &prompted()).is_ok());
    assert_eq!(
        uninstall(Dependency::Awscli, None, &[], &prompted()).unwrap_err(),
        Refusal::NothingAdded {
            dependency: Dependency::Awscli
        }
    );
}

#[test]
fn a_removal_goes_through_the_package_manager_that_installed_it() {
    let vagrant = [Item::Package("vagrant".into())];
    let removal = |packages| uninstall(Dependency::Vagrant, Some(Packages::Linux(packages)), &vagrant, &prompted()).unwrap()[0].args[3].clone();
    assert!(removal(LinuxPackages::Apt).ends_with("apt-get remove -y vagrant"));
    assert!(removal(LinuxPackages::Dnf).ends_with("dnf remove -y vagrant"));
    assert!(removal(LinuxPackages::Dnf).contains("rpm -e --test vagrant"), "what needs it stops the removal");
    // Google's package only: never a folder in the user's home, which may be their own SDK.
    let gcloud = uninstall(
        Dependency::Gcloud,
        Some(Packages::Linux(LinuxPackages::Apt)),
        &[Item::Package("google-cloud-cli".into())],
        &prompted(),
    )
    .unwrap();
    assert_eq!(gcloud.len(), 1);
}

#[test]
fn unattended_a_root_step_runs_as_is_for_root_and_through_sudo_n_for_another_account() {
    let script = || RootScript::new("true");
    let as_root = Root {
        elevation: Elevation::Unattended { root: true },
        proxy: Vec::new(),
    };
    assert_eq!(as_root.step(script()).unwrap().program, "env");
    let sudo = Root {
        elevation: Elevation::Unattended { root: false },
        proxy: Vec::new(),
    };
    let step = sudo.step(script()).unwrap();
    assert_eq!((step.program.as_str(), &step.args[..2]), ("sudo", &["-n".to_owned(), "env".to_owned()][..]));
}

#[test]
fn a_root_steps_proxy_is_read_from_a_private_file_never_its_command_line() {
    let proxy = proxy_assignments(|name| (name == "https_proxy").then(|| "http://ada:s3cret@proxy.corp:3128".to_owned()));
    assert_eq!(proxy, ["https_proxy=http://ada:s3cret@proxy.corp:3128"]);
    let root = Root {
        elevation: Elevation::Prompt,
        proxy: [proxy, vec!["https_proxy=a\nb".to_owned()]].concat(),
    };
    let step = root.step(RootScript::new("apt-get update")).unwrap();
    let line = command_line(&step);
    assert!(!line.contains("s3cret") && line.contains("while IFS= read -r v"), "{line}");
    let dir = step.private.as_ref().unwrap().path().to_path_buf();
    assert_eq!(
        std::fs::read_to_string(dir.join("proxy")).unwrap(),
        "https_proxy=http://ada:s3cret@proxy.corp:3128\n",
        "a value over two lines is left out"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(dir.join("proxy")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(crate::testing::sh_parses(&step.args[3]), "{}", step.args[3]);
    drop(step);
    assert!(!dir.exists(), "the private folder goes with the step");
}

#[cfg(unix)]
#[test]
fn only_proxy_variables_are_exported_from_the_file() {
    let dir = crate::testing::fresh_dir("proxy-read");
    let file = dir.join("proxy");
    std::fs::write(&file, "https_proxy=http://p:1\nPATH=/evil\nno_proxy=localhost\n").unwrap();
    let script = format!("{}; echo \"$https_proxy|$no_proxy|$PATH\"", read_proxy(&file));
    let out = crate::testing::sh(&script, &[("PATH", "/usr/bin:/bin")]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "http://p:1|localhost|/usr/bin:/bin");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Regression: on Linux arm64 Vagrant's install went through HashiCorp's repository, which serves
/// no arm64 Vagrant, so apt installed Debian's own 2.3.7: a run refuses it (2.4.0 or later), and it
/// adds a box's `x86_64` build on an arm64 computer. It was refused there since; it is built from
/// HashiCorp's source now, through apt (its step says so), and refused through dnf. Every other
/// tool's install is as on `x86_64`.
#[test]
fn vagrant_on_linux_arm64_is_built_from_source_through_apt() {
    let (apt, dnf) = (Some(Packages::Linux(LinuxPackages::Apt)), Some(Packages::Linux(LinuxPackages::Dnf)));
    let steps = install(Dependency::Vagrant, apt, Arch::Arm64, Some("ada"), &prompted()).unwrap();
    assert_eq!((steps.len(), steps[0].program.as_str()), (1, "pkexec"));
    assert_eq!(steps[0].args.last().unwrap(), &scripts::vagrant_source_script().into_string());
    assert_eq!(
        steps[0].note,
        Some(crate::install::Note::VagrantFromSource {
            version: scripts::VAGRANT_SOURCE_VERSION
        })
    );
    assert_eq!(
        install(Dependency::Vagrant, dnf, Arch::Arm64, Some("ada"), &prompted()).unwrap_err(),
        Refusal::AptOnly {
            dependency: Dependency::Vagrant
        }
    );
    let amd64 = install(Dependency::Vagrant, apt, Arch::Amd64, Some("ada"), &prompted()).unwrap();
    assert_eq!((amd64[0].args.last().unwrap(), amd64[0].note), (&vagrant_script().into_string(), None));
    for dep in Dependency::ALL.into_iter().filter(|d| d.runs_on(HostOs::Linux) && *d != Dependency::Vagrant) {
        assert_eq!(
            install(dep, apt, Arch::Arm64, Some("ada"), &prompted()).is_ok(),
            install(dep, apt, Arch::Amd64, Some("ada"), &prompted()).is_ok(),
            "{dep:?}"
        );
    }
}

/// A Vagrant built from source is on record as the tool itself, not a package: its removal is its
/// folder's, without a package manager too; HashiCorp's package is removed through the package
/// manager, as before.
#[test]
fn a_vagrant_built_from_source_is_removed_as_its_folder() {
    let mut host = crate::testing::linux_host(std::path::Path::new("/nonexistent/isothrum-vagrant-source"));
    host.packages = Some(Packages::Linux(LinuxPackages::Apt));
    host.arch = Arch::Arm64;
    assert_eq!(crate::install::items(Dependency::Vagrant, &host), [Item::Tool(Dependency::Vagrant)]);
    host.arch = Arch::Amd64;
    assert_eq!(crate::install::items(Dependency::Vagrant, &host), [Item::Package("vagrant".into())]);
    let tool = [Item::Tool(Dependency::Vagrant)];
    for packages in [None, Some(Packages::Linux(LinuxPackages::Apt))] {
        let removal = uninstall(Dependency::Vagrant, packages, &tool, &prompted()).unwrap();
        assert_eq!(
            removal[0].args.last().unwrap(),
            &scripts::vagrant_source_removal().into_string(),
            "{packages:?}"
        );
    }
    assert_eq!(
        uninstall(Dependency::Vagrant, Some(Packages::Linux(LinuxPackages::Apt)), &[], &prompted()).unwrap_err(),
        Refusal::NothingAdded {
            dependency: Dependency::Vagrant
        }
    );
}

/// What a setup's plan knows it would refuse before running anything is what the install
/// refuses: no plan offers an install that then fails.
#[test]
fn the_refusals_known_before_running_are_the_installs_own() {
    for arch in [Arch::Amd64, Arch::Arm64] {
        for packages in [LinuxPackages::Apt, LinuxPackages::Dnf] {
            let mut host = crate::testing::linux_host(std::path::Path::new("/nonexistent/isothrum-refusals"));
            host.arch = arch;
            host.packages = Some(Packages::Linux(packages));
            for dep in Dependency::ALL.into_iter().filter(|d| d.runs_on(HostOs::Linux)) {
                let refused = install(dep, host.packages, arch, Some("ada"), &prompted())
                    .err()
                    .filter(|r| matches!(r, Refusal::AptOnly { .. } | Refusal::NoBuild { .. }));
                assert_eq!(crate::install::refused_before_running(dep, &host), refused, "{dep:?} {arch:?} {packages:?}");
            }
        }
    }
}
