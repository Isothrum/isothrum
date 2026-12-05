use super::*;

#[cfg(unix)]
mod root_half;

const BREW: &str = "/opt/homebrew/bin/brew";

/// The step's user half and root half.
fn halves(step: &Step) -> (&str, &str) {
    let [c, user, zero, root] = step.args.as_slice() else {
        panic!("{:?}", step.args)
    };
    assert_eq!((step.program.as_str(), c.as_str(), zero.as_str()), ("sh", "-c", "sh"));
    (user, root)
}

#[test]
fn every_vendor_install_is_one_step_whose_halves_parse_and_names_the_agreement_its_app_shows() {
    for (dep, vendor) in [
        (Dependency::Docker, DOCKER),
        (Dependency::Vagrant, VAGRANT),
        (Dependency::Virtualbox, VIRTUALBOX),
        (Dependency::Utm, UTM),
        (Dependency::Awscli, AWS_CLI),
    ] {
        for elevation in [Elevation::Prompt, Elevation::Unattended { root: false }, Elevation::Unattended { root: true }] {
            let step = install(Some(BREW), dep, &vendor, Arch::Arm64, elevation).unwrap();
            let (user, root) = halves(&step);
            assert!(crate::testing::sh_parses(user), "not valid sh: {user}");
            assert!(crate::testing::sh_parses(root), "not valid sh: {root}");
            match vendor.source {
                Source::Cask(cask) => assert!(user.contains(&format!("fetch --cask {cask}")), "{user}"),
                Source::Url(url) => assert!(
                    user.contains(&format!("u='{url}'")) && user.contains(r#"curl -fsSL --proto '=https' --tlsv1.2 "$u""#) && !user.contains(BREW),
                    "{user}"
                ),
            }
            assert!(root.contains(&format!("({})", vendor.team)), "{root}");
            let opens = |script: &str| script.lines().any(|l| l.trim_start().starts_with("open "));
            assert!(!opens(user) && !opens(root), "no window is opened for its user to finish");
            assert_eq!(
                step.note,
                Some(Note::InstallingFromVendor {
                    dependency: dep,
                    agreement: vendor.agreement
                })
            );
        }
    }
    // Only Docker Desktop has an agreement, which it shows at its first start for its user to
    // accept there: its install says so, and accepts nothing.
    assert_eq!(DOCKER.agreement, Some(DOCKER_AGREEMENT));
    assert!([VAGRANT, VIRTUALBOX, UTM, AWS_CLI].iter().all(|v| v.agreement.is_none()));
    let docker = install(Some(BREW), Dependency::Docker, &DOCKER, Arch::Arm64, Elevation::Prompt).unwrap();
    let (user, root) = halves(&docker);
    assert!(
        user.contains("Docker Desktop shows the Docker Subscription Service Agreement (https://www.docker.com/legal/docker-subscription-service-agreement/) when it first starts: accept it there to use it."),
        "{user}"
    );
    assert!(!user.contains("--accept") && !root.contains("--accept"), "{user}\n{root}");
}

#[test]
fn each_elevation_runs_the_root_half_its_way_the_file_handed_over_as_an_argument() {
    let user = |elevation| {
        let step = install(Some(BREW), Dependency::Utm, &UTM, Arch::Arm64, elevation).unwrap();
        halves(&step).0.to_owned()
    };
    let prompt = user(Elevation::Prompt);
    assert!(
        prompt.contains("with administrator privileges") && prompt.contains("quoted form of (item 2 of argv)"),
        "{prompt}"
    );
    assert!(prompt.contains(r#""$1" "$f" "$(id -un)""#), "{prompt}");
    // macOS's prompt says what installs and why, not "osascript wants to make changes".
    assert!(prompt.contains("with prompt (item 5 of argv) with administrator privileges"), "{prompt}");
    assert!(
        prompt.contains(&format!("/Applications '{}'", admin_prompt("install UTM", "copy it into Applications"))),
        "{prompt}"
    );
    assert!(user(Elevation::Unattended { root: false }).contains(r#"sudo -n /bin/sh -c "$1" sh "$f" "$(id -un)" /Applications"#));
    let root = user(Elevation::Unattended { root: true });
    assert!(root.contains(r#"/bin/sh -c "$1" sh "$f""#) && !root.contains("sudo") && !root.contains("osascript"));
}

#[test]
fn a_cask_without_homebrew_comes_from_its_vendor_for_this_cpu_and_the_aws_clis_package_from_amazon() {
    let without = Vendor { direct: None, ..VAGRANT };
    assert_eq!(
        install(None, Dependency::Vagrant, &without, Arch::Arm64, Elevation::Prompt).unwrap_err(),
        super::super::Refusal::NoHomebrew
    );
    let user_of = |dep, vendor: &Vendor, arch| {
        let step = install(None, dep, vendor, arch, Elevation::Prompt).unwrap();
        let (user, root) = halves(&step);
        assert!(crate::testing::sh_parses(user), "not valid sh: {user}");
        assert!(!user.contains("brew"), "{user}");
        assert!(root.contains(&format!("({})", vendor.team)), "its signature is checked: {root}");
        user.to_owned()
    };
    let docker_intel = user_of(Dependency::Docker, &DOCKER, Arch::Amd64);
    assert!(
        docker_intel.contains("u='https://desktop.docker.com/mac/main/amd64/Docker.dmg'"),
        "{docker_intel}"
    );
    let docker = user_of(Dependency::Docker, &DOCKER, Arch::Arm64);
    assert!(docker.contains("u='https://desktop.docker.com/mac/main/arm64/Docker.dmg'"), "{docker}");
    let vagrant = user_of(Dependency::Vagrant, &VAGRANT, Arch::Amd64);
    assert!(
        vagrant.contains("checkpoint-api.hashicorp.com/v1/check/vagrant") && vagrant.contains("vagrant_${v}_darwin_amd64.dmg"),
        "{vagrant}"
    );
    let virtualbox_intel = user_of(Dependency::Virtualbox, &VIRTUALBOX, Arch::Amd64);
    assert!(
        virtualbox_intel.contains("LATEST.TXT") && virtualbox_intel.contains("-OSX\\.dmg"),
        "{virtualbox_intel}"
    );
    let virtualbox = user_of(Dependency::Virtualbox, &VIRTUALBOX, Arch::Arm64);
    assert!(virtualbox.contains("-macOSArm64\\.dmg"), "{virtualbox}");
    let utm = user_of(Dependency::Utm, &UTM, Arch::Amd64);
    assert!(utm.contains("u='https://github.com/utmapp/UTM/releases/latest/download/UTM.dmg'"), "{utm}");
    let aws = install(None, Dependency::Awscli, &AWS_CLI, Arch::Arm64, Elevation::Prompt).unwrap();
    let (user, root) = halves(&aws);
    assert!(
        user.contains("u='https://awscli.amazonaws.com/AWSCLIV2.pkg'") && user.contains(r#"f="$w/${u##*/}""#),
        "{user}"
    );
    assert!(root.contains("Developer ID Installer: .*(94KV3E626L)"), "Amazon's team, pinned: {root}");
}

#[cfg(unix)]
#[test]
fn a_failed_cask_fetch_updates_homebrew_and_retries_once() {
    // A Homebrew whose fetch always fails (an old one crashing on the cask data).
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let brew = dir.path().join("brew");
    crate::testing::write_executable(&brew, format!("#!/bin/sh\necho \"$1\" >> '{}'\n[ \"$1\" = update ]\n", log.display()));
    let step = install(brew.to_str(), Dependency::Vagrant, &VAGRANT, Arch::Arm64, Elevation::Prompt).unwrap();
    let out = crate::testing::sh(&step.args[1], &[]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "fetch\nupdate\nfetch\n");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Run 'brew update' in Terminal"));
}

#[tokio::test(start_paused = true)]
async fn a_copy_under_way_or_damaged_is_not_an_installed_app() {
    use isothrum_runner::fake::{FakeProcesses, Reply};
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Docker.app");
    let at = app.display().to_string();
    let cx = |fake: FakeProcesses| Context::new(std::sync::Arc::new(fake), crate::testing::linux_host(dir.path()));
    // Not there: nothing is asked.
    assert!(!complete(&cx(FakeProcesses::script().build()), &app).await);
    std::fs::create_dir(&app).unwrap();
    // Finder's copy, cut short: its resumable-copy marks; its signature isn't even asked.
    let partial = FakeProcesses::script()
        .expect(
            &format!("xattr {at}"),
            Reply::ok("com.apple.quarantine\ncom.apple.metadata:kMDItemResumableCopy\ncom.apple.finder.copy.source.checksum#N"),
        )
        .build();
    assert!(!complete(&cx(partial), &app).await);
    // No marks, but a signature that doesn't verify: damaged.
    let damaged = FakeProcesses::script()
        .expect(&format!("xattr {at}"), Reply::ok("com.apple.quarantine"))
        .expect(
            &format!("codesign --verify --strict {at}"),
            Reply::fail(1, "a sealed resource is missing or invalid"),
        )
        .build();
    assert!(!complete(&cx(damaged), &app).await);
    let whole = FakeProcesses::script()
        .expect(&format!("xattr {at}"), Reply::ok(""))
        .expect(&format!("codesign --verify --strict {at}"), Reply::ok(""))
        .build();
    assert!(complete(&cx(whole), &app).await);
}

#[test]
fn macos_prompt_names_what_installs_why_and_the_app_that_asks() {
    assert_eq!(
        prompt_of(None, "install Docker Desktop", "copy it into Applications"),
        "Install Docker Desktop: macOS needs your password to copy it into Applications."
    );
    assert_eq!(
        prompt_of(Some("Example App"), "install Docker Desktop", "copy it into Applications"),
        "Example App wants to install Docker Desktop: macOS needs your password to copy it into Applications."
    );
    // A package's install, and a quote in the app's name, reach the prompt whole as one argument.
    let vagrant = install(Some(BREW), Dependency::Vagrant, &VAGRANT, Arch::Arm64, Elevation::Prompt).unwrap();
    let user = halves(&vagrant).0.to_owned();
    assert!(user.contains("macOS needs your password to install it."), "{user}");
    assert!(crate::testing::sh_parses(&as_administrator(
        Elevation::Prompt,
        "x",
        "Bob's app wants to: ok.",
        &["\"$f\""]
    )));
}

#[test]
fn virtualboxs_image_for_a_removal_without_homebrew_is_oracles_for_this_cpu() {
    for (arch, file) in [(Arch::Amd64, "OSX"), (Arch::Arm64, "macOSArm64")] {
        let script = virtualbox_download(arch, "/tmp/x/VirtualBox.dmg");
        assert!(crate::testing::sh_parses(&script), "{script}");
        assert!(
            script.contains(&format!("-{file}\\.dmg")) && script.ends_with(r#""$u" -o '/tmp/x/VirtualBox.dmg'"#),
            "{script}"
        );
    }
}
