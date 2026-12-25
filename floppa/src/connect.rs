//! Connecting, over the same actor the app runs.
//!
//! This used to be a straight line: build a tunnel, set routes, set DNS, wait for a signal, undo.
//! It worked, and it had no answer to anything going wrong afterwards — a tunnel that stopped
//! passing traffic stayed "connected" until somebody noticed, and a teardown that half-failed
//! left the machine holding a route to a tunnel that no longer existed.
//!
//! The app already had all of that: a protocol ladder, a reconnect budget, silence detection, a
//! rollback journal that survives the process dying. Running the same actor here means it applies
//! to the CLI too, and it means the actor gets exercised on a desktop by every integration test
//! run rather than only by hand on a phone.

use anyhow::{Result, bail};
use tokio::sync::watch;

use floppa_vpn_core::actor::handle::IntentRequest;
use floppa_vpn_core::actor::types::{CycleOutcome, TunnelState};

/// Keep this process, and with it the tunnel, until a signal or until the actor gives up.
pub async fn hold(
    handle: &floppa_vpn_core::actor::handle::TunnelHandle,
    accepted: floppa_vpn_core::actor::types::IntentAccepted,
) -> Result<()> {
    eprintln!("Connecting; Ctrl+C cancels, including while waiting for a network...");
    let outcome = tokio::select! {
        result = handle.await_cycle(accepted.epoch) => result.map_err(anyhow::Error::msg)?,
        _ = tokio::signal::ctrl_c() => { return take_down(handle).await; }
    };
    match outcome {
        CycleOutcome::Connected { protocol, .. } => {
            report(&handle.snapshot());
            // The integration harness waits for this exact line on stdout. Everything else the
            // CLI says goes to stderr.
            println!("READY");
            eprintln!("Connected over {protocol}. Press Ctrl+C to disconnect.");
        }
        other => bail!("could not connect: {}", describe(&other)),
    }

    // From here the actor is on its own: if the tunnel dies it reconnects, and if the far side
    // goes quiet it says so. Nothing here has to watch it — but a run that gives up for good
    // should end rather than sit at a prompt claiming to be connected.
    let signal = watch_until_stopped(handle.states()).await?;
    eprintln!("\n{signal}, disconnecting...");

    take_down(handle).await
}

async fn take_down(handle: &floppa_vpn_core::actor::handle::TunnelHandle) -> Result<()> {
    let down = handle
        .set_intent(IntentRequest::Down)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Awaited, not fired and forgotten: the routes and the DNS come back here, and a process that
    // exited first would leave them.
    let _ = handle.await_cycle(down.epoch).await;
    handle.await_quiescent().await;
    eprintln!("Disconnected.");
    Ok(())
}

fn report(state: &TunnelState) {
    if let Some(summary) = state.configs.summaries.first() {
        eprintln!("VPN IP: {}", summary.address);
        eprintln!("Endpoint: {}", summary.server_endpoint);
    }
}

/// A finished cycle, in the words a person at a terminal needs. Shared with [`crate::client`],
/// which asks the service for the same outcomes and owes the same explanation.
pub fn describe(outcome: &CycleOutcome) -> String {
    match outcome {
        CycleOutcome::Exhausted { failures } => match failures.last() {
            Some(last) => format!("{} failed: {}", last.protocol, last.error),
            None => "no protocol was even tried".to_string(),
        },
        CycleOutcome::LostGaveUp { protocol, passes } => {
            format!("the {protocol} tunnel kept dropping; gave up after {passes} passes")
        }
        CycleOutcome::UnwindFailed => "a teardown could not be confirmed".to_string(),
        CycleOutcome::Cancelled => "cancelled".to_string(),
        CycleOutcome::Down => "the tunnel was asked to go down".to_string(),
        CycleOutcome::Connected { .. } => "connected".to_string(),
    }
}

/// Wait for a shutdown signal, or for the actor to give up on the tunnel for good.
async fn watch_until_stopped(mut states: watch::Receiver<TunnelState>) -> Result<String> {
    use floppa_vpn_core::actor::types::Phase;
    #[cfg(unix)]
    let unix_shutdown = async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok::<_, std::io::Error>(tokio::select! {
            _ = terminate.recv() => "SIGTERM received",
            _ = hangup.recv() => "SIGHUP received",
        })
    };
    #[cfg(not(unix))]
    let unix_shutdown = std::future::pending::<Result<&str, std::io::Error>>();
    tokio::pin!(unix_shutdown);

    loop {
        tokio::select! {
            r = tokio::signal::ctrl_c() => { r?; return Ok("SIGINT received".into()) }
            reason = &mut unix_shutdown => return Ok(reason?.into()),
            changed = states.changed() => {
                if changed.is_err() {
                    bail!("the tunnel actor stopped");
                }
                // Reconnecting is not stopping: only a settled Disconnected is, and it means the
                // actor has run out of ways to keep this tunnel up.
                if matches!(states.borrow_and_update().phase, Phase::Disconnected | Phase::Failed | Phase::NeedsAttention) {
                    return Ok("the tunnel could not be kept up".into());
                }
            }
        }
    }
}
