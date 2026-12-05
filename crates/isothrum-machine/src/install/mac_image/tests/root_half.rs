//! A vendor's root half run for real, on stand-ins for the programs it calls: what it checks,
//! copies or installs, and what it refuses.

use super::*;

/// The stand-ins for the programs the root half runs, installed once for every test and run
/// (macOS checks each new program on its first run): each logs its call (`program args`) to
/// `$LOG` and fails when `$REFUSE` names it. `hdiutil attach` mounts a copy of `$FIXTURE` in the
/// folder `-mountrandom` names, `pkgutil` names `$TEAM`'s Developer ID, `installer` puts
/// `VirtualBox.app` in `$APPS`, `ditto` copies; `install` is Docker's installer, which puts
/// `Docker.app` in `$APPS`; `aws` answers its version.
const STAND_INS: [(&str, &str); 9] = [
    (
        "hdiutil",
        r#"[ "$1" = attach ] || exit 0
while [ $# -gt 0 ]; do [ "$1" = -mountrandom ] && r="$2"; shift; done
mkdir "$r/mnt" && cp -R "$FIXTURE/." "$r/mnt/" && printf '/dev/disk9s1\tApple_HFS\t%s\n' "$r/mnt""#,
    ),
    ("codesign", ""),
    ("spctl", ""),
    ("xattr", ""),
    ("pkgutil", r#"echo "   1. Developer ID Installer: Someone ($TEAM)""#),
    ("installer", r#"mkdir -p "$APPS/VirtualBox.app""#),
    ("ditto", r#"cp -R "$1" "$2""#),
    ("install", r#"mkdir -p "$APPS/Docker.app""#),
    ("aws", "echo aws-cli/2.41.0"),
];

/// Where a stand-in named `name` is installed.
fn stand_in(name: &str) -> std::path::PathBuf {
    let (_, then) = STAND_INS.iter().find(|(n, _)| *n == name).unwrap();
    let body = format!("#!/bin/sh\necho \"{name} $*\" >> \"$LOG\"\nif [ \"$REFUSE\" = {name} ]; then exit 1; fi\n{then}\n");
    // Beside the test binary, under the build's target folder: kept from run to run.
    let root = std::env::current_exe().unwrap().parent().unwrap().join("isothrum-machine-stand-ins");
    isothrum_test_support::installed_executable(&root, name, &body).unwrap()
}

/// A root half's run: its folders (`fixture`, the disk image's contents; `apps`, the
/// Applications folder; `downloads`), the stand-ins first on `PATH`, `refuse` the one that fails
/// and `team` the Developer ID `pkgutil` names.
struct Rig {
    dir: tempfile::TempDir,
    refuse: &'static str,
    team: &'static str,
}

impl Rig {
    fn new(refuse: &'static str, team: &'static str) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["fixture", "apps", "downloads"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        Rig { dir, refuse, team }
    }

    fn path(&self, sub: &str) -> std::path::PathBuf {
        self.dir.path().join(sub)
    }

    /// Runs `vendor`'s root half on the download `file` (under `downloads`), for the user `ada`
    /// and the Applications folder `apps`: its exit code and error output.
    fn root_half(&self, vendor: &Vendor, file: &str) -> (Option<i32>, String) {
        let download = self.path("downloads").join(file);
        std::fs::write(&download, "the vendor's file").unwrap();
        let mut path: Vec<String> = STAND_INS
            .iter()
            .map(|(name, _)| stand_in(name).parent().unwrap().display().to_string())
            .collect();
        path.push("/usr/bin:/bin:/usr/sbin:/sbin".to_owned());
        let at = |sub: &str| self.path(sub).display().to_string();
        let out = crate::testing::sh(
            r#"sh -c "$ROOT" sh "$FILE" ada "$APPS""#,
            &[
                ("ROOT", &root_half(vendor)),
                ("FILE", &download.display().to_string()),
                ("APPS", &at("apps")),
                ("FIXTURE", &at("fixture")),
                ("LOG", &at("calls")),
                ("REFUSE", self.refuse),
                ("TEAM", self.team),
                ("PATH", &path.join(":")),
            ],
        );
        (out.status.code, String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// The programs called, in order, each with its first argument unless that is a path.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("calls"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split_whitespace().take(2).filter(|w| !w.starts_with('/')).collect::<Vec<_>>().join(" "))
            .collect()
    }
}

#[test]
fn an_app_in_a_disk_image_is_checked_copied_whole_checked_again_and_the_image_detached() {
    let rig = Rig::new("", UTM.team);
    std::fs::create_dir_all(rig.path("fixture/UTM.app/Contents")).unwrap();
    std::fs::write(rig.path("fixture/UTM.app/Contents/Info.plist"), "plist").unwrap();
    // A damaged copy from before (Finder's, cut short) is replaced.
    std::fs::create_dir_all(rig.path("apps/UTM.app/Contents")).unwrap();
    let (code, err) = rig.root_half(&UTM, "abc--UTM.dmg");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        rig.calls(),
        [
            "hdiutil attach",
            "codesign --verify",
            "spctl --assess",
            "ditto",
            "codesign --verify",
            "spctl --assess",
            "xattr -dr",
            "hdiutil detach"
        ]
    );
    assert_eq!(std::fs::read_to_string(rig.path("apps/UTM.app/Contents/Info.plist")).unwrap(), "plist");
    let left: Vec<_> = std::fs::read_dir(rig.path("apps")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["UTM.app"], "no hidden copy left behind");
    let log = std::fs::read_to_string(rig.path("calls")).unwrap();
    assert!(log.contains("-nobrowse") && log.contains("-readonly"), "{log}");
    assert!(log.contains(r#"certificate leaf[subject.OU] = "WDNLXAD4W8""#), "{log}");
}

#[test]
fn an_app_not_signed_by_its_vendor_is_never_copied_and_the_image_is_detached() {
    let rig = Rig::new("codesign", UTM.team);
    std::fs::create_dir_all(rig.path("fixture/UTM.app")).unwrap();
    let (code, err) = rig.root_half(&UTM, "abc--UTM.dmg");
    assert_eq!(code, Some(1));
    assert!(
        err.contains("isn't signed by Turing Software, LLC (WDNLXAD4W8). Nothing was installed."),
        "{err}"
    );
    assert_eq!(rig.calls(), ["hdiutil attach", "codesign --verify", "hdiutil detach"]);
    assert!(!rig.path("apps/UTM.app").exists());
}

#[test]
fn a_package_in_a_disk_image_is_checked_installed_and_its_app_checked() {
    let rig = Rig::new("", VIRTUALBOX.team);
    std::fs::write(rig.path("fixture/VirtualBox.pkg"), "pkg").unwrap();
    let (code, err) = rig.root_half(&VIRTUALBOX, "abc--VirtualBox-7.2.4-OSX.dmg");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        rig.calls(),
        [
            "hdiutil attach",
            "pkgutil --check-signature",
            "spctl --assess",
            "installer -pkg",
            "codesign --verify",
            "spctl --assess",
            "xattr -dr",
            "hdiutil detach"
        ]
    );
}

#[test]
fn a_package_downloaded_as_is_is_installed_without_a_disk_image_and_one_signed_by_another_is_not() {
    let rig = Rig::new("", VAGRANT.team);
    let (code, err) = rig.root_half(&VAGRANT, "abc--vagrant.pkg");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(rig.calls(), ["pkgutil --check-signature", "spctl --assess", "installer -pkg"]);

    let stranger = Rig::new("", "XXXXXXXXXX");
    let (refused, said) = stranger.root_half(&VAGRANT, "abc--vagrant.pkg");
    assert_eq!(refused, Some(1));
    assert!(said.contains("isn't signed by Hashicorp, Inc. (D38WU7D763)"), "{said}");
    assert_eq!(stranger.calls(), ["pkgutil --check-signature"]);
}

#[test]
fn the_aws_clis_package_is_checked_installed_then_must_answer() {
    // The stand-in `aws`, where the package would put it.
    let answering = |refuse| {
        let rig = Rig::new(refuse, AWS_CLI.team);
        let vendor = Vendor {
            answers: Some("aws --version"),
            ..AWS_CLI
        };
        let (code, err) = rig.root_half(&vendor, "AWSCLIV2.pkg");
        (code, err, rig.calls())
    };
    let (code, err, calls) = answering("");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(calls, ["pkgutil --check-signature", "spctl --assess", "installer -pkg", "aws --version"]);
    let (refused, said, _) = answering("aws");
    assert_eq!(refused, Some(1));
    assert!(said.contains("AWS CLI was installed, but `aws --version` doesn't answer."), "{said}");
    assert_eq!(AWS_CLI.answers, Some("/usr/local/aws-cli/aws --version"));
}

#[test]
fn docker_desktop_is_installed_by_its_own_installer_for_the_user_accepting_nothing() {
    let rig = Rig::new("", DOCKER.team);
    let installer = rig.path("fixture/Docker.app/Contents/MacOS/install");
    std::fs::create_dir_all(installer.parent().unwrap()).unwrap();
    // Docker's installer, which copies the app into Applications itself (a link to the stand-in,
    // which the image's copy keeps a link).
    std::os::unix::fs::symlink(stand_in("install"), &installer).unwrap();
    let (code, err) = rig.root_half(&DOCKER, "abc--Docker.dmg");
    assert_eq!(code, Some(0), "{err}");
    let log = std::fs::read_to_string(rig.path("calls")).unwrap();
    // Regression: `--accept-license` accepted Docker's agreement for its user. Docker Desktop
    // shows it at its first start instead.
    assert!(log.contains("install --user=ada\n") && !log.contains("accept"), "{log}");
    assert_eq!(
        rig.calls(),
        [
            "hdiutil attach",
            "codesign --verify",
            "spctl --assess",
            // Checked, then copied where only root writes, its quarantine mark cleared, checked
            // again, and only then its installer run (from the image, it raised Gatekeeper's
            // "'(null)' is an app downloaded from the Internet").
            "ditto",
            "xattr -dr",
            "codesign --verify",
            "install --user=ada",
            "codesign --verify",
            "spctl --assess",
            "xattr -dr",
            "hdiutil detach"
        ]
    );
    assert!(log.contains("xattr -dr com.apple.quarantine"), "{log}");
}

#[test]
fn docker_desktop_not_signed_by_docker_never_has_its_quarantine_cleared_nor_its_installer_run() {
    let rig = Rig::new("spctl", DOCKER.team);
    std::fs::create_dir_all(rig.path("fixture/Docker.app/Contents/MacOS")).unwrap();
    let (code, err) = rig.root_half(&DOCKER, "abc--Docker.dmg");
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(rig.calls(), ["hdiutil attach", "codesign --verify", "spctl --assess", "hdiutil detach"]);
}

#[test]
fn an_unknown_download_installs_nothing() {
    let rig = Rig::new("", UTM.team);
    let (code, err) = rig.root_half(&UTM, "abc--UTM.zip");
    assert_eq!(code, Some(1));
    assert!(err.contains("neither a disk image nor a package"), "{err}");
    assert_eq!(rig.calls(), Vec::<String>::new());
}
