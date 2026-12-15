//! The approval is for an absolute cap on one existing setup, never a refill.
use super::*;
use anyhow::{ensure, Context};
use mayhem_proxy::{
    attempts::Digest,
    setup::{FlowConfig, RunTemplate},
};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long)]
    name: Option<Name>,
    #[arg(long, value_name = "WIZARD_PATH")]
    config: Option<PathBuf>,
    /// Show retained usage. Stop only this provider controller first.
    #[arg(long, conflicts_with_all=["max_attempts","max_cost_microusd","accept"])]
    usage: bool,
    /// Proposed total including previously used attempts.
    #[arg(long)]
    max_attempts: Option<u64>,
    /// Proposed cumulative cost ceiling in millionths of a US dollar.
    #[arg(long)]
    max_cost_microusd: Option<u64>,
    /// Accept the exact preview and retire its matching idle controller.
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
    let draft = store.inspect()?;
    ensure!(
        draft.network == config.profile.network
            && draft.provider_pubkey == config.profile.provider_pubkey,
        "Use the original setup for this provider and network."
    );
    let review = store.probe_budget_review(args.max_attempts, args.max_cost_microusd)?;
    ensure!(
        review.revision == draft.revision && review.provider_pubkey == draft.provider_pubkey,
        "Setup changed. Inspect it again."
    );
    if args.usage {
        let run = store
            .inspect_run()?
            .context("A retained Run is required.")?;
        ensure!(
            run.for_current_configuration && run.plan.launch.child_name == review.controller,
            "Run changed. Inspect it again."
        );
        let file = config.directory.join(format!(
            "wizard-managed-{}.json",
            run.plan.config_digest.as_str()
        ));
        let prepared = mayhem_proxy::managed::Prepared::load_supervised_pinned(
            &file,
            &run.plan.config_digest,
        )?;
        let rows=super::super::recovery::read_status(prepared,&args.wallet).await
            .context("Stop only this proxy controller before checking the existing capacity store. Keep the model, peer and original wallet intact.")?;
        ensure!(
            rows.len() == 1,
            "Expected the wizard's single monitoring group."
        );
        let used = rows[0]
            .budget
            .as_ref()
            .context("Missing retained monitoring budget.")?;
        let limit = &review.current;
        let remaining = limit.max_attempts.saturating_sub(used.used_attempts).min(
            limit
                .max_cost_microusd
                .saturating_sub(used.allocated_cost_microusd)
                .checked_div(limit.per_attempt_cost_microusd)
                .unwrap_or(u64::MAX),
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "used_attempts":used.used_attempts,"allocated_cost_microusd":used.allocated_cost_microusd,
                "remaining_by_budget":remaining,"current":limit,"outstanding_probe":rows[0].probe.is_some(),
                "recovery_probes_enabled":review.recovery_probes_enabled
            }))?
        );
        return Ok(());
    }
    let Some(accept) = args.accept else {
        println!("{}", serde_json::to_string_pretty(&review)?);
        if review.acceptance_digest.is_some() {
            eprintln!("These are lifetime limits, including consumed attempts and cost. When the listed controller is idle, repeat with --accept and the acceptance_digest to retire that controller and save the limits. Then review and start the replacement in the same wizard.");
        } else {
            eprintln!("Configured limits only. For consumed and remaining attempts use --usage with this controller stopped. To review an increase pass --max-attempts TOTAL and, if needed, --max-cost-microusd TOTAL.");
        }
        return Ok(());
    };
    let digest = Digest::new(accept)?;
    ensure!(
        review.acceptance_digest.as_ref() == Some(&digest),
        "Review the exact proposed limits again before accepting."
    );
    let run = config
        .run
        .context("The original supervisor settings are required.")?;
    let host = super::super::supervisor::Host::new(
        home(args.wallet.home.as_ref())?,
        resolve_wallet_keypair_path(&args.wallet)?,
        run.wallet_password_file,
        review.provider_pubkey,
    )?;
    store
        .accept_probe_budget(
            &digest,
            args.max_attempts,
            args.max_cost_microusd,
            RunTemplate::load(&run.template)?,
            ProbePlan::load(
                config
                    .probe_plan
                    .as_deref()
                    .context("The original probe plan is required.")?,
            )?,
            config
                .peer_rpc
                .as_deref()
                .context("The original peer RPC is required.")?,
            &host,
        )
        .await?;
    println!("Monitoring limits saved. Existing usage and pending work remain. In the same setup wizard review Run (g), then Begin Run (b) and confirm. No new admission or publication is required.");
    Ok(())
}
