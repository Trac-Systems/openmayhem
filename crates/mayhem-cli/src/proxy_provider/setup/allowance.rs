//! The approval binds one existing setup's monitoring limits and cadence.
use super::*;
use anyhow::{ensure, Context};
use mayhem_proxy::{
    attempts::Digest,
    capacity::probes::Budget,
    setup::{FlowConfig, ProbeBudgetReview, RunTemplate},
};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long)]
    name: Option<Name>,
    #[arg(long, value_name = "WIZARD_PATH")]
    config: Option<PathBuf>,
    /// Show retained usage. Stop only this provider controller first.
    #[arg(long, conflicts_with_all = ["max_attempts", "max_cost_microusd", "renew_every_seconds", "accept"])]
    usage: bool,
    /// Proposed initial attempt limit, including previously used attempts.
    #[arg(long)]
    max_attempts: Option<u64>,
    /// Proposed cumulative cost ceiling in millionths of a US dollar.
    #[arg(long)]
    max_cost_microusd: Option<u64>,
    /// Seconds between automatic monitoring attempts once the initial allowance is used. Use 0 to disable renewal.
    #[arg(long, value_name = "N", value_parser = parse_renew_every_seconds)]
    renew_every_seconds: Option<u64>,
    /// Accept the exact preview and retire its matching idle controller.
    #[arg(long, value_name = "ACCEPTANCE_DIGEST")]
    accept: Option<String>,
    #[command(flatten)]
    wallet: WalletLocatorArgs,
}

pub(super) fn parse_renew_every_seconds(value: &str) -> std::result::Result<u64, &'static str> {
    match value.parse() {
        Ok(seconds @ (0 | 15..=86_400)) => Ok(seconds),
        _ => Err("enter 0 to disable renewal or an interval from 15 to 86400 seconds"),
    }
}

pub(super) fn budget_warnings(budget: &Budget) -> [String; 2] {
    let mut attempts = match budget.renew_every_seconds {
        Some(seconds) => format!(
            "After the initial allowance of {} attempts is used, at most one automatic monitoring attempt is available every {seconds} seconds, measured from the last reservation. Waiting longer still makes only one attempt available.",
            budget.max_attempts,
        ),
        None => format!(
            "The lifetime allowance is {} attempts, including previously used attempts. Monitoring stops when the attempt or cost allowance is exhausted.",
            budget.max_attempts,
        ),
    };
    if budget.renew_every_seconds.is_none() {
        let grants = budget.max_attempts.min(
            budget
                .max_cost_microusd
                .checked_div(budget.per_attempt_cost_microusd)
                .unwrap_or(u64::MAX),
        );
        attempts.push_str(&format!(" At one check per minute, a fresh grant covers up to {grants} checks (about {grants} minutes). Setup also consumes attempts. An idle offer can lose all slots when evidence expires."));
    } else if budget.renew_every_seconds.is_some_and(|s| s > 30) {
        attempts.push_str(" A longer interval may leave gaps in 60-second evidence. Use 30 seconds for a quiet self-hosted endpoint.");
    }
    let cost = if budget.per_attempt_cost_microusd == 0 {
        "A zero cost estimate is appropriate only for a no-charge upstream. Metered upstreams can bill for each monitoring request.".into()
    } else {
        format!(
            "A metered upstream bills independently. Each probe reserves the approved estimate of {} micro-USD against the absolute {} micro-USD cap, including previously allocated cost. Monitoring stops when the remaining cap cannot cover one attempt, even with renewal enabled.",
            budget.per_attempt_cost_microusd, budget.max_cost_microusd,
        )
    };
    [attempts, cost]
}

#[derive(serde::Serialize)]
struct Preview<'a> {
    #[serde(flatten)]
    review: &'a ProbeBudgetReview,
    warnings: [String; 2],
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
    let review = store.probe_budget_review_with_renewal(
        args.max_attempts,
        args.max_cost_microusd,
        args.renew_every_seconds,
    )?;
    ensure!(
        review.revision == draft.revision && review.provider_pubkey == draft.provider_pubkey,
        "Setup changed. Inspect it again."
    );
    if args.usage {
        let run = store
            .inspect_run()?
            .context("A retained Run is required.")?;
        ensure!(
            run.for_current_configuration
                && run.plan.launch.child_name == review.controller
                && run.plan.probe_budget == review.current,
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
        let mut budget = rows[0]
            .budget
            .clone()
            .context("Missing retained monitoring budget.")?;
        let limit = &review.current;
        budget.policy = limit.clone();
        let now_ms = mayhem_proxy::supervisor::unix_ms();
        let remaining_cost_microusd = limit
            .max_cost_microusd
            .saturating_sub(budget.allocated_cost_microusd)
            .saturating_sub(budget.recovery_hold.as_ref().map_or(0, |h| h.cost_microusd));
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "used_attempts": budget.used_attempts,
                "allocated_cost_microusd": budget.allocated_cost_microusd,
                "remaining_by_budget": budget.remaining_at(now_ms),
                "current": limit,
                "outstanding_probe": rows[0].probe.is_some(),
                "recovery_probes_enabled": review.recovery_probes_enabled,
                "retry_after_ms": budget.retry_after_ms(now_ms),
                "remaining_cost_microusd": remaining_cost_microusd,
                "recovery_hold": budget.recovery_hold,
            }))?
        );
        return Ok(());
    }
    let Some(accept) = args.accept else {
        let preview = Preview {
            warnings: budget_warnings(&review.proposed),
            review: &review,
        };
        println!("{}", serde_json::to_string_pretty(&preview)?);
        if review.acceptance_digest.is_some() {
            eprintln!("When the listed controller is idle, repeat the same flags with --accept and the acceptance_digest to retire that controller and save the policy. Then review and start the replacement in the same wizard.");
        } else {
            eprintln!("Use mayhem provider proxy doctor on the same setup for live usage. Use --usage only with the controller stopped. To review a change, pass --max-attempts TOTAL, --max-cost-microusd TOTAL, or --renew-every-seconds N. For 60-second evidence, 30 seconds is the recommended renewal interval.");
        }
        return Ok(());
    };
    let digest = Digest::new(accept)?;
    ensure!(
        review.acceptance_digest.as_ref() == Some(&digest),
        "Review the exact proposed monitoring policy again before accepting."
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
        .accept_probe_budget_with_renewal(
            &digest,
            args.max_attempts,
            args.max_cost_microusd,
            args.renew_every_seconds,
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
    println!("Monitoring policy saved. Existing usage and pending work carry forward. In the same setup wizard, review Run (g), then Begin Run (b) and confirm.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn renewal_flag_preserves_omission_and_explicit_disable() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(["probe-budget"].into_iter().chain(extra.iter().copied()))
        };
        assert_eq!(parse(&[]).unwrap().args.renew_every_seconds, None);
        for value in ["0", "15", "30", "86400"] {
            let parsed = parse(&["--renew-every-seconds", value]).unwrap();
            assert_eq!(parsed.args.renew_every_seconds, value.parse::<u64>().ok());
        }
        for value in ["1", "14", "86401", "forever"] {
            assert!(parse(&["--renew-every-seconds", value]).is_err());
        }
        assert!(parse(&["--usage", "--renew-every-seconds", "0"]).is_err());
    }
}
