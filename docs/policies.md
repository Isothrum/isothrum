# Policies

What Isothrum promises between releases, and how each promise is versioned.

## Versioning

All published crates share one version (`[workspace.package].version`) and follow
[Semantic Versioning](https://semver.org/) for what is listed under
[What is stable](#what-is-stable): a release that breaks any of it is a new major version; one
that only adds is a minor; one that only fixes is a patch. The crates' Rust API is not listed: a
change to it alone never makes a major. Every change is recorded in [CHANGELOG.md](../CHANGELOG.md), breaking ones
marked **Breaking**.

## What is stable

| Surface | Stable within a major | How it is versioned and checked |
|---|---|---|
| **Rust API** of the crates (`isothrum-runner`, `isothrum-machine`, `isothrum-client`, `isothrum-service`) | Not stable: public items, their signatures and behaviour may change in any release, a patch included. They are published so Isothrum's own programs can build on them. | Pin the exact version (`=X.Y.Z`) and read the CHANGELOG before upgrading: a change to the Rust API is marked **Rust API** there. |
| **CLI**: commands, flags, exit codes | Names, meanings and exit codes ([Exit codes](reference/exit-codes.md)). | The crate version. New commands and flags may come in a minor release. |
| **CLI output for machines**: everything `--json` prints ([`json-output.schema.json`](reference/json-output.schema.json), [The `--json` output](reference/events.md)) | What each command prints, field names and meanings, and the codes. The schema is written from the code, and a test fails when they differ. | Events: as the event schema below. The other documents (`status`, `console`, `screen`, `key`): additions in minor releases; removals and renames in a major. |
| **CLI output for people** (text without `--json`) | Not stable. | Don't parse it. |
| **JSON event schema** ([`events-v1.schema.json`](../crates/isothrum-runner/schema/events-v1.schema.json)) | Event kinds, field names and meanings. | The event's `v` (1; 0 before 3.0, whose `starting` and `stopping` are now `creating` and `destroying`). Adding an event kind, an optional field or a code keeps `v`; removing or renaming one, or changing a meaning, raises `v` and is a major release. Read the stream as [Event stream](reference/events.md#reading-the-stream) says. |
| **Status schema** ([`status.schema.json`](../crates/isothrum-runner/schema/status.schema.json)) | Field names and meanings. | Additions in minor releases; removals and renames in a major. |
| **`ErrorCode` and `WarningCode` values** (`code` in events, `last.code` in the record) | A code's string and meaning. | A code is never renamed or reused within a major. New codes may come in a minor release, so handle an unknown code as a generic failure or warning. Removing a code is a major release. |
| **`state.db`** ([State layout](reference/state.md#statedb)) | Isothrum reads every store an earlier release of the same major wrote. It reads nothing a 2.x release left in a home. | The schema's version (`schema_migrations`), migrated forward on open; a store a newer release wrote is refused (`store_version`). Going back to an earlier release after a newer one wrote the home is not supported. |
| **The rest of the home** (the run's state folder, file names, the event log) | Not an interface. | The tools' own files (Terraform state, Vagrant's state) follow those tools' rules. |

## Minimum supported Rust version (MSRV)

- The crates declare `rust-version = "1.90"`; CI checks the workspace builds with Rust 1.90.
- Development, CI and the release binaries use the toolchain pinned in `rust-toolchain.toml`
  (1.99.0), which is newer: the MSRV is what a crate's users need, the pin is what we build with.
- The MSRV is raised only when a dependency or a language feature needs it, to a Rust release at
  least six months old. Raising it is a **minor** release, never a patch, and the CHANGELOG says
  so.

## Supported releases

- The latest release of the current major receives bug and security fixes, as new patch or minor
  releases. Fixes are not backported to earlier minors: upgrade within the major.
- When a new major is released, the last release of the previous major receives fixes for
  security vulnerabilities for three months.
- How to report a vulnerability, and the response times: [SECURITY.md](../SECURITY.md).
