//! A start's `up`: how it provisions, the recoveries around Vagrant's own call, and the one
//! recovery of a name an earlier VM holds.

use super::{
    Call, CliError, Failure, PATIENCE, Provider, Provision, Rerun, Result, ToolCx, UP_CEILING, UP_IDLE, Vagrant, booting, call, datastore, dot, fetched,
    passing, progress, providers, retrying, vagrant, vagrant_error, vmnet,
};

/// How a start's `up` provisions: as Vagrant does by default on a run with no VM yet, and
/// always (`--provision`) once one is recorded, made by a start that didn't end well (killed,
/// its machine still booting, a provisioner failed). Vagrant marks a machine provisioned before
/// its provisioners run, so its default would skip the set-up that start never finished.
pub(super) fn up_provision(cx: &ToolCx<'_>) -> Result<Provision> {
    Ok(if dot(cx).recorded()?.is_empty() { Provision::Default } else { Provision::Yes })
}

impl Vagrant {
    /// `up` of `machines` (all when empty) on the provider asked for, made again while another
    /// process's lock refuses it and a second run is safe.
    /// One a passing failure cut short is made once more ([`passing::once_more`]: an Apple event
    /// on UTM, a host-only network VMware made but said it couldn't enable); one a machine still
    /// booting failed is made again once it may answer ([`booting::until_it_answers`]).
    /// The boxes it added are recorded, however it ended ([`fetched`]).
    /// Its lines say its steps ([`progress`]), done once it went through. On VMware on Windows,
    /// the private networks' host adapters are then given their address ([`vmnet`]).
    pub(super) async fn up_call(&self, cx: &ToolCx<'_>, step: &str, provision: Provision, machines: &[String]) -> std::result::Result<(), CliError<Failure>> {
        let provider = cx.provider.map(Provider::id);
        let rerun = if provision == Provision::Yes { Rerun::Repeats } else { Rerun::Converges };
        let watch = progress::Watch::new(&cx.steps);
        let sink = |stream: crate::events::Stream, line: &str| {
            watch.see(line);
            (cx.sink)(stream, line);
        };
        let mut asked = Call {
            sink: &sink,
            idle: Some(UP_IDLE),
            ..call(cx, UP_CEILING)
        };
        asked.env.extend(datastore::picked(cx).await);
        let call = &asked;
        let up = booting::until_it_answers(cx, step, move || {
            passing::once_more(cx, step, move || {
                retrying(cx.warn, step, rerun, PATIENCE, move || vagrant::up(call, provider, provision, machines))
            })
        });
        let done = fetched::recording(cx, up).await;
        if done.is_ok() {
            vmnet::address_host_adapters(cx, providers::this_host()).await;
            cx.steps.end(true);
        }
        done
    }

    /// `up` as asked, with one recovery: a name an earlier VM holds, or a record on another
    /// provider, clears what the run made ([`Vagrant::clear`]) and starts once more.
    pub(super) async fn up_recovering(&self, cx: &ToolCx<'_>, step: &str, provision: Provision, machines: &[String]) -> Result<()> {
        match self.up_call(cx, step, provision, machines).await {
            Ok(()) => Ok(()),
            Err(CliError::Failed {
                failure: Failure::AlreadyExists | Failure::OtherProvider,
                ..
            }) => {
                tracing::info!(run = %cx.run, "an earlier start's VM holds a name of the run: removing what the run made, then starting again");
                self.clear(cx).await?;
                self.up_call(cx, step, provision, machines).await.map_err(|e| vagrant_error(cx, step, e))
            }
            Err(e) => Err(vagrant_error(cx, step, e)),
        }
    }
}
