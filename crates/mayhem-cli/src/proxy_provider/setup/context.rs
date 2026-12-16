//! Prepare a reviewed local change. The wizard separately authorizes probe,
//! provider signatures and installation of the replacement controller.
use super::*;
use anyhow::{ensure, Context};
use mayhem_proxy::{
    attempts::Digest,
    setup::{monitoring, FlowConfig},
};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long, conflicts_with = "config")]
    name: Option<Name>,
    #[arg(long, value_name = "WIZARD_PATH")]
    config: Option<PathBuf>,
    /// Tested total input plus output tokens. Use the original count to cancel an unsigned change.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    tokens: u32,
    /// Retire the matching idle Run and save this reviewed draft. Does not publish.
    #[arg(long, value_name = "ACCEPTANCE_DIGEST")]
    accept: Option<String>,
    #[command(flatten)]
    wallet: WalletLocatorArgs,
}

pub async fn run(args: Args) -> Result<()> {
    let path = config_path(
        args.wallet.home.as_ref(),
        args.name.as_ref(),
        args.config.as_ref(),
    )?;
    let config = FlowConfig::load(&path)?;
    let store = Store::open(&config.directory)?;
    let accept = args.accept.map(Digest::new).transpose()?;
    let host = if accept.is_some() && store.inspect_run()?.is_some() {
        let run = config
            .run
            .as_ref()
            .context("Use the original supervisor settings.")?;
        let report = monitoring::for_setup(&config, args.name.as_ref())?;
        let existing = store.inspect()?;
        let slots = existing.membership.max_concurrency;
        ensure!(args.tokens == existing.membership.served_context || !report.probe_budget.as_ref().is_some_and(|b|
            b.remaining_by_budget == 0 && b.retry_after_ms.is_none()),
            "Review the monitoring allowance with setup probe-budget before retiring the current Run. A fresh probe is required.");
        ensure!(
            !report
                .probe_budget
                .as_ref()
                .is_some_and(|b| b.outstanding_probe)
                && !report.free_slots.is_some_and(|n| n < slots),
            "The provider appears occupied. Wait for an idle handoff before accepting."
        );
        Some(super::super::supervisor::Host::new(
            home(args.wallet.home.as_ref())?,
            resolve_wallet_keypair_path(&args.wallet)?,
            run.wallet_password_file.clone(),
            config.profile.provider_pubkey.clone(),
        )?)
    } else {
        None
    };
    let review = store
        .change_context(
            &config,
            args.tokens,
            accept.as_ref(),
            host.as_ref()
                .map(|h| h as &dyn mayhem_proxy::setup::RunLifecycle),
        )
        .await?;
    println!("{}", serde_json::to_string_pretty(&review)?);
    if accept.is_none() {
        eprintln!("Preview only. Confirm the shared input + output limit on the upstream. At an idle handoff repeat with --accept <acceptance_digest>. This retires only the listed controller and saves a local draft. No admission, payout or pricing change.");
    } else if review.publication.is_none() {
        eprintln!("Unsigned change cancelled. Check probe status and review and start the original Run in the same wizard.");
    } else {
        eprintln!("Draft saved. In the same setup wizard use p for one probe, v to check withdraw_offer, update_membership and set_offer, and u to publish. If interrupted after submission use o. Once confirmed, use g then b to start the new Run. Do not join again or pay another fee.");
        if review.review_data_handling_again {
            eprintln!("Review and sign fresh data-handling declarations (j then y) for the new membership before starting the Run.");
        }
    }
    Ok(())
}
