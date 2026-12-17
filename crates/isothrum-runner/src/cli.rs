//! The adapters: one per external CLI, each owning the tool's invocation (its arguments, the C
//! locale for its messages via the process layer, its time limit) and turning what it prints
//! (text, JSON, exit codes, localized or versioned wordings) into typed values. A driver runs a
//! project's lifecycle by calling adapters; it never parses a tool's text nor walks untyped JSON,
//! and the shared core never names a tool.
//!
//! Every adapter fails with a [`CliError`]: the tool missing, too old, past its limit, printing
//! what can't be read, or failing with its own typed `Failure` (a refusal a driver acts on, with
//! `Other` last). Each wording an adapter knows is backed by a fixture of a named tool version
//! (`tool_output/fixtures/<tool>/<version>-<case>`); no test runs a live tool.

pub(crate) mod compose;
pub(crate) mod docker;
mod installed;
pub(crate) mod listener;
pub(crate) mod prlctl;
pub(crate) mod qemu;
pub(crate) mod terraform;
pub(crate) mod utmctl;
pub(crate) mod vagrant;
pub(crate) mod vboxmanage;
pub(crate) mod virsh;

use std::fmt::Display;
use std::path::PathBuf;
use std::time::Duration;

use crate::events::Stream;
use crate::process::{Captured, ProcessError, ProcessRunner, ProcessSpec, capture_echoing};

/// What a driver hands an adapter for one call: how to start processes, where, with which
/// variables (the run's values, its key, the operation), for how long, and where each line goes as
/// it comes (the operation's step output).
pub(crate) struct Call<'a> {
    /// Starts the tool.
    pub(crate) runner: &'a dyn ProcessRunner,
    /// The folder it runs in (the project's).
    pub(crate) cwd: Option<PathBuf>,
    /// Variables added to its environment.
    pub(crate) env: Vec<(String, String)>,
    /// How long it may run before it is ended: with `idle`, its ceiling.
    pub(crate) limit: Duration,
    /// How long it may go without progress before it is ended ([`CliError::NoProgress`]), when it
    /// is watched for it: progress is a line it prints that isn't blank and isn't one of the last
    /// distinct lines it printed ([`Progress`]). A long set-up that keeps printing runs on, to
    /// `limit`.
    pub(crate) idle: Option<Duration>,
    /// Each line it prints, as it prints it.
    pub(crate) sink: &'a (dyn Fn(Stream, &str) + Send + Sync),
    /// Where an app installs a tool that isn't on `PATH` ([`installed`]).
    pub(crate) host_env: &'a crate::host_env::HostEnv,
}

/// Why an adapter's call didn't give its value.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError<F: Display> {
    /// The tool isn't installed or isn't on PATH.
    #[error("`{tool}` isn't installed or isn't on PATH")]
    Missing {
        /// The tool.
        tool: &'static str,
    },
    /// The tool is older than the adapter drives.
    #[error("`{tool}` is {found}, older than the {min} this runner drives")]
    TooOld {
        /// The tool.
        tool: &'static str,
        /// The version it says.
        found: String,
        /// The oldest version the adapter takes.
        min: String,
    },
    /// It ran past the call's limit, and was ended.
    #[error("`{tool}` was still running after {limit_s}s, and was stopped")]
    TimedOut {
        /// The tool.
        tool: &'static str,
        /// The call's limit, in seconds.
        limit_s: u64,
        /// The last line it printed, kept ([`crate::error::kept_line`]); none when it printed none.
        last_line: Option<String>,
    },
    /// It printed nothing for the call's stall limit ([`Call::ok_watched`]: a download that
    /// stopped moving), and was ended.
    #[error("`{tool}` printed nothing for {after_s}s and was stopped")]
    Stalled {
        /// The tool.
        tool: &'static str,
        /// The stall limit, in seconds.
        after_s: u64,
        /// The last line it printed, kept; none when it printed none.
        last_line: Option<String>,
    },
    /// It printed no new line for the call's `idle` (its progress stopped), and was ended.
    #[error("`{tool}` showed no progress for {after_s}s and was stopped")]
    NoProgress {
        /// The tool.
        tool: &'static str,
        /// The call's `idle`, in seconds.
        after_s: u64,
        /// The last line it printed, kept; none when it printed none.
        last_line: Option<String>,
    },
    /// It printed what the adapter can't read: never read as empty or absent.
    #[error("`{tool}` printed what can't be read: {what}")]
    Unexpected {
        /// The tool.
        tool: &'static str,
        /// What couldn't be read, and why.
        what: String,
    },
    /// It couldn't start for another reason than being missing.
    #[error("`{tool}` couldn't start: {why}")]
    Spawn {
        /// The tool.
        tool: &'static str,
        /// Why.
        why: String,
    },
    /// It ran and failed, as the adapter reads its failure.
    #[error("`{tool}` failed: {failure}")]
    Failed {
        /// The tool.
        tool: &'static str,
        /// Its failure.
        failure: F,
    },
}

impl Call<'_> {
    /// Runs `tool` with `args` to its end within the call's limit, each line to the sink: what it
    /// printed, whatever its exit (see [`Call::ok`]).
    pub(crate) async fn run<F: Display>(&self, tool: &'static str, args: Vec<String>) -> Result<Captured, CliError<F>> {
        self.run_spec(tool, self.spec(tool, args)).await
    }

    /// [`Call::run`], its input a pipe kept open until it exits ([`ProcessSpec::held_stdin`]): for
    /// a tool that ends what it does when its input ends.
    pub(crate) async fn run_held<F: Display>(&self, tool: &'static str, args: Vec<String>) -> Result<Captured, CliError<F>> {
        let mut spec = self.spec(tool, args);
        spec.held_stdin = true;
        self.run_spec(tool, spec).await
    }

    /// [`Call::run`], its input a terminal of its own with `input` typed into it, kept open until
    /// it exits ([`ProcessSpec::terminal_input`]): for a tool that reads its input from a
    /// terminal only.
    pub(crate) async fn run_typed<F: Display>(&self, tool: &'static str, args: Vec<String>, input: String) -> Result<Captured, CliError<F>> {
        let mut spec = self.spec(tool, args);
        spec.terminal_input = Some(input);
        self.run_spec(tool, spec).await
    }

    /// Runs `spec` (of `tool`) to its end within the call's limit, each line to the sink.
    async fn run_spec<F: Display>(&self, tool: &'static str, spec: ProcessSpec) -> Result<Captured, CliError<F>> {
        match self.run_once(tool, &spec).await {
            // Not on PATH: where its app installs it ([`installed`]: UTM, Parallels, VMware, VirtualBox).
            Err(CliError::Missing { .. }) => match installed::find(tool, self.host_env) {
                installed::Installed::At(path) => {
                    let mut at = spec;
                    at.program = path.display().to_string();
                    self.run_once(tool, &at).await
                }
                installed::Installed::AppWithout(why) => Err(CliError::Spawn { tool, why }),
                installed::Installed::Nothing => Err(CliError::Missing { tool }),
            },
            other => other,
        }
    }

    /// Runs `spec` once, as [`Call::run_spec`] does: watched for progress when the call has an
    /// `idle`.
    async fn run_once<F: Display>(&self, tool: &'static str, spec: &ProcessSpec) -> Result<Captured, CliError<F>> {
        self.run_watched(tool, spec, self.idle.map_or(Watch::Limit, Watch::Progress)).await
    }

    /// [`Call::run_once`], also ended once it is stuck as `watch` reads it.
    async fn run_watched<F: Display>(&self, tool: &'static str, spec: &ProcessSpec, watch: Watch) -> Result<Captured, CliError<F>> {
        let last = std::sync::Mutex::new(Seen {
            line: None,
            moved: tokio::time::Instant::now(),
            progress: Progress::default(),
        });
        let lock = || last.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let kept = || lock().line.clone();
        let mut echo = |stream: Stream, line: &str| {
            if !line.trim().is_empty() {
                let mut seen = lock();
                seen.line = Some(crate::error::kept_line(line.trim_end()));
                // A download's any line moves it; a set-up's only a line it didn't just print.
                if matches!(watch, Watch::Silence(_)) || seen.progress.is_new(line.trim()) {
                    seen.moved = tokio::time::Instant::now();
                }
            }
            (self.sink)(stream, line);
        };
        let stuck = async {
            let (Watch::Silence(after) | Watch::Progress(after)) = watch else {
                return std::future::pending().await;
            };
            loop {
                let due = lock().moved + after;
                if tokio::time::Instant::now() >= due {
                    return after;
                }
                tokio::time::sleep_until(due).await;
            }
        };
        let ran = tokio::select! {
            ran = tokio::time::timeout(self.limit, capture_echoing(self.runner, spec, &mut echo)) => ran,
            after = stuck => {
                let (after_s, last_line) = (after.as_secs(), kept());
                return Err(if matches!(watch, Watch::Progress(_)) {
                    CliError::NoProgress { tool, after_s, last_line }
                } else {
                    CliError::Stalled { tool, after_s, last_line }
                });
            }
        };
        match ran {
            Err(_) => Err(CliError::TimedOut {
                tool,
                limit_s: self.limit.as_secs(),
                last_line: kept(),
            }),
            Ok(Err(ProcessError::Missing { .. })) => Err(CliError::Missing { tool }),
            Ok(Err(e)) => Err(CliError::Spawn { tool, why: e.to_string() }),
            Ok(Ok(out)) => Ok(out),
        }
    }

    /// [`Call::ok`], the tool ended as [`CliError::Stalled`] once it printed nothing for `stall`
    /// (a download whose progress stopped). Not on `PATH`, it isn't looked for elsewhere: the
    /// tools watched so are on it.
    pub(crate) async fn ok_watched<F: Display>(
        &self,
        tool: &'static str,
        args: Vec<String>,
        stall: Duration,
        failure_of: impl FnOnce(&Captured) -> F,
    ) -> Result<Captured, CliError<F>> {
        let out = self.run_watched(tool, &self.spec(tool, args), Watch::Silence(stall)).await?;
        if out.success() {
            Ok(out)
        } else {
            Err(CliError::Failed {
                tool,
                failure: failure_of(&out),
            })
        }
    }

    /// [`Call::run`], failing unless the tool exited 0: its failure read by `failure_of`.
    pub(crate) async fn ok<F: Display>(&self, tool: &'static str, args: Vec<String>, failure_of: impl FnOnce(&Captured) -> F) -> Result<Captured, CliError<F>> {
        let out = self.run(tool, args).await?;
        if out.success() {
            Ok(out)
        } else {
            Err(CliError::Failed {
                tool,
                failure: failure_of(&out),
            })
        }
    }
}

/// How a call is watched for being stuck, besides its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watch {
    /// Not watched: only its limit ends it.
    Limit,
    /// Ended as [`CliError::Stalled`] once it printed nothing for this long (a download: its
    /// progress is any line).
    Silence(Duration),
    /// Ended as [`CliError::NoProgress`] once it printed no new line for this long ([`Progress`]).
    Progress(Duration),
}

/// What a watched call printed last, and when it last moved.
struct Seen {
    /// Its last line that isn't blank, kept.
    line: Option<String>,
    /// When it last made progress (its start, until it does).
    moved: tokio::time::Instant,
    /// The lines it printed last.
    progress: Progress,
}

/// The last distinct lines a call printed: a line among them is no progress (a tool waiting in a
/// loop that prints the same `Waiting for machine to boot` makes none).
#[derive(Debug, Default)]
struct Progress {
    /// The last distinct lines, oldest first.
    recent: std::collections::VecDeque<String>,
}

impl Progress {
    /// How many distinct lines are remembered.
    const KEPT: usize = 8;

    /// Whether `line` (not blank) is progress: not one of the last distinct lines. Remembered.
    fn is_new(&mut self, line: &str) -> bool {
        if self.recent.iter().any(|l| l == line) {
            return false;
        }
        if self.recent.len() == Self::KEPT {
            self.recent.pop_front();
        }
        self.recent.push_back(line.to_owned());
        true
    }
}

impl Call<'_> {
    /// The spec of `tool` with `args` in the call's folder with its variables, for the embedder to
    /// run (a console): nothing is started.
    pub(crate) fn spec(&self, tool: &str, args: Vec<String>) -> ProcessSpec {
        let mut spec = ProcessSpec::new(tool, args);
        spec.cwd.clone_from(&self.cwd);
        spec.env.clone_from(&self.env);
        spec
    }
}

/// The version `out` printed, read ([`crate::tool_output::version_found`]); `None` when it prints
/// none the runner reads (the tool is used, its minimum unchecked: the driver warns), `TooOld`
/// when it is older than `min`.
pub(crate) fn version<F: Display>(tool: &'static str, said: &str, min: Option<&str>) -> Result<Option<crate::project::platform::Version>, CliError<F>> {
    let Some(found) = crate::tool_output::version_found(said) else {
        tracing::warn!(tool, said = said.trim(), "no version the runner reads: the tool is used, its minimum unchecked");
        return Ok(None);
    };
    if let Some(min) = min.and_then(crate::project::platform::Version::parse)
        && found < min
    {
        return Err(CliError::TooOld {
            tool,
            found: found.to_string(),
            min: min.to_string(),
        });
    }
    Ok(Some(found))
}

/// Whether any line `out` printed, in lower case, holds any of `wordings` (lower case).
pub(crate) fn said_any(out: &Captured, wordings: &[&str]) -> bool {
    out.stdout.iter().chain(&out.stderr_tail).any(|l| {
        let l = l.to_lowercase();
        wordings.iter().any(|w| l.contains(w))
    })
}

/// A removal `out` of `tool` that succeeded, or that failed saying (`gone`) the object was
/// gone already: either is done. Any other failure, with what the tool said.
pub(crate) fn done_or_gone(tool: &'static str, out: &Captured, gone: &[&str]) -> Result<(), CliError<String>> {
    if out.success() || said_any(out, gone) {
        return Ok(());
    }
    Err(CliError::Failed { tool, failure: out.reason() })
}

/// A VM removed by `tool`: `stop` run first (a VM already stopped is fine), then `delete`, which
/// is done when it succeeds or says (`gone`) the VM was gone already ([`done_or_gone`]).
pub(crate) async fn stop_then_delete(
    call: &Call<'_>,
    tool: &'static str,
    stop: Vec<String>,
    delete: Vec<String>,
    gone: &[&str],
) -> Result<(), CliError<String>> {
    drop(call.run::<String>(tool, stop).await?);
    let out = call.run::<String>(tool, delete).await?;
    done_or_gone(tool, &out, gone)
}

/// `args` as owned strings.
pub(crate) fn argv<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.map(str::to_owned).to_vec()
}

#[cfg(test)]
pub(crate) mod testing {
    //! A [`Call`] over scripted processes, for the adapters' tests.

    use std::time::Duration;

    use super::Call;
    use crate::process::fake::FakeProcesses;

    /// Discards a line.
    pub(crate) fn quiet(_: crate::events::Stream, _: &str) {}

    /// A call through `fake`, in no folder, with a minute's limit.
    pub(crate) fn call(fake: &FakeProcesses) -> Call<'_> {
        Call {
            runner: fake,
            cwd: None,
            env: Vec::new(),
            limit: Duration::from_secs(60),
            idle: None,
            sink: &quiet,
            host_env: &crate::host_env::EMPTY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::fake::{FakeProcesses, Reply};

    #[tokio::test]
    async fn a_missing_tool_and_a_failure_are_told_apart() {
        let fake = FakeProcesses::script()
            .expect("docker version", Reply::missing())
            .expect("vagrant status", Reply::fail(1, "boom"))
            .build();
        let call = testing::call(&fake);
        let missing = call.run::<String>("docker", argv(["version"])).await.unwrap_err();
        assert!(matches!(missing, CliError::Missing { tool: "docker" }), "{missing}");
        let failed = call.ok("vagrant", argv(["status"]), Captured::reason).await.unwrap_err();
        assert!(
            matches!(&failed, CliError::Failed { tool: "vagrant", failure } if failure == "boom (exited with code 1)"),
            "{failed}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_past_its_limit_is_ended_as_timed_out_keeping_its_last_line() {
        let slow = Reply::ok("Waiting for machine to boot\nnever printed").paced(Duration::from_secs(40));
        let fake = FakeProcesses::script().expect("vagrant up", slow).build();
        let e = testing::call(&fake).run::<String>("vagrant", argv(["up"])).await.unwrap_err();
        assert!(
            matches!(&e, CliError::TimedOut { tool: "vagrant", limit_s: 60, last_line: Some(l) } if l == "Waiting for machine to boot"),
            "{e:?}"
        );
    }

    /// A call watched for progress (`idle`) runs past its idle for as long as it prints new lines,
    /// to its end: a set-up longer than an hour that keeps going.
    #[tokio::test(start_paused = true)]
    async fn a_watched_tool_printing_new_lines_runs_past_its_idle() {
        let lines: Vec<String> = (1..=10).map(|n| format!("TASK [step {n}]")).collect();
        let busy = Reply::ok(&lines.join("\n")).paced(Duration::from_secs(40));
        let fake = FakeProcesses::script().expect("vagrant up", busy).build();
        let call = Call {
            idle: Some(Duration::from_secs(60)),
            limit: Duration::from_secs(600),
            ..testing::call(&fake)
        };
        let started = tokio::time::Instant::now();
        call.ok::<String>("vagrant", argv(["up"]), |_| String::new()).await.expect("it ends on its own");
        assert!(started.elapsed() >= Duration::from_secs(400), "{:?}", started.elapsed());
    }

    /// A watched call that only prints again what it just printed makes no progress: it is ended
    /// as such once its idle is up, keeping its last line.
    #[tokio::test(start_paused = true)]
    async fn a_watched_tool_repeating_itself_is_ended_as_making_no_progress() {
        let waiting = vec!["Waiting for machine to boot"; 20].join("\n");
        let fake = FakeProcesses::script()
            .expect("vagrant up", Reply::ok(&waiting).paced(Duration::from_secs(40)))
            .build();
        let call = Call {
            idle: Some(Duration::from_secs(60)),
            limit: Duration::from_secs(3600),
            ..testing::call(&fake)
        };
        let e = call.run::<String>("vagrant", argv(["up"])).await.unwrap_err();
        assert!(
            matches!(&e, CliError::NoProgress { tool: "vagrant", after_s: 60, last_line: Some(l) } if l == "Waiting for machine to boot"),
            "{e:?}"
        );
    }

    /// A watched call still making progress stops at its limit, its ceiling.
    #[tokio::test(start_paused = true)]
    async fn a_watched_tool_still_making_progress_stops_at_its_ceiling() {
        let lines: Vec<String> = (1..=20).map(|n| format!("TASK [step {n}]")).collect();
        let fake = FakeProcesses::script()
            .expect("vagrant up", Reply::ok(&lines.join("\n")).paced(Duration::from_secs(40)))
            .build();
        let call = Call {
            idle: Some(Duration::from_secs(60)),
            limit: Duration::from_secs(300),
            ..testing::call(&fake)
        };
        let e = call.run::<String>("vagrant", argv(["up"])).await.unwrap_err();
        assert!(
            matches!(
                &e,
                CliError::TimedOut {
                    tool: "vagrant",
                    limit_s: 300,
                    ..
                }
            ),
            "{e:?}"
        );
    }

    /// A line is progress unless it is one of the last distinct lines printed.
    #[test]
    fn progress_is_a_line_not_among_the_last_distinct_ones() {
        let mut p = Progress::default();
        assert!(p.is_new("a"));
        assert!(!p.is_new("a"), "the same line again");
        assert!(p.is_new("b"));
        assert!(!p.is_new("a"), "a line printed among the last ones");
        for n in 0..Progress::KEPT {
            assert!(p.is_new(&n.to_string()));
        }
        assert!(p.is_new("a"), "a line printed long ago is progress again");
    }
}
