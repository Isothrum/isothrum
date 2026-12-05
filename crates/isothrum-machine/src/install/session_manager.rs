//! The AWS CLI's Session Manager plugin, which ECS Exec runs through: where a setup gets it on
//! each OS.

use super::mac_image::{Direct, Payload, Source, Vendor};
use super::{NoBuild, Runs, ToolRow};
use crate::host::{ALL_OSES, Arch, HostOs};

/// AWS's install page for the Session Manager plugin: its packages for each Linux.
const PAGE: &str = "https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html";

/// The Session Manager plugin's row: everywhere, winget's on Windows, AWS's page on Linux.
pub(super) const ROW: ToolRow = ToolRow {
    runs: Runs::On(&ALL_OSES),
    probe: Some(("session-manager-plugin", &["--version"])),
    mac_app: None,
    winget: Some("Amazon.SessionManagerPlugin"),
    own_url: Some(PAGE),
    no_build: NO_BUILD,
};

/// AWS ships the Session Manager plugin for Linux as packages of its own site, unsigned for
/// apt: a setup doesn't install them, its user does, from [`PAGE`].
const NO_BUILD: &[NoBuild] = &[
    NoBuild {
        os: HostOs::Linux,
        arch: Arch::Amd64,
        why: LINUX,
    },
    NoBuild {
        os: HostOs::Linux,
        arch: Arch::Arm64,
        why: LINUX,
    },
];

/// Why a setup doesn't install the Session Manager plugin on Linux.
pub(super) const LINUX: &str = "AWS ships it for Linux as a .deb or .rpm from its own site, outside any repository: install it from AWS's page";

/// The AWS CLI's Session Manager plugin, from Amazon's own package (Homebrew's cask is that
/// package), one per CPU.
pub(super) const PACKAGE: Vendor = Vendor {
    source: Source::Cask("session-manager-plugin"),
    direct: Some(Direct::PerCpu {
        amd64: "https://s3.amazonaws.com/session-manager-downloads/plugin/latest/mac/session-manager-plugin.pkg",
        arm64: "https://s3.amazonaws.com/session-manager-downloads/plugin/latest/mac_arm64/session-manager-plugin.pkg",
    }),
    name: "Session Manager plugin",
    signer: "AMZN Mobile LLC",
    team: "94KV3E626L",
    payload: Payload::Pkg(None),
    agreement: None,
    answers: Some("/usr/local/bin/session-manager-plugin --version"),
    link: Some("/usr/local/sessionmanagerplugin/bin/session-manager-plugin"),
};

/// The removal of the Session Manager plugin AWS's package installs: its folder, its link onto
/// `PATH` (only one pointing into it), and the package's record.
pub(super) const MAC_REMOVAL: &str = "l=/usr/local/bin/session-manager-plugin; case \"$(readlink \"$l\")\" in /usr/local/sessionmanagerplugin/*) rm -f \"$l\" ;; esac; rm -rf /usr/local/sessionmanagerplugin && (pkgutil --forget session-manager-plugin || true)";
