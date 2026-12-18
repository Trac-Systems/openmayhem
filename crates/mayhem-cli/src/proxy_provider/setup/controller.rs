use super::*;
use anyhow::{ensure, Context};
use mayhem_proxy::{
    attempts::Digest,
    setup::{ControllerInventory, FlowConfig},
};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long, conflicts_with = "config")]
    name: Option<Name>,
    #[arg(long, value_name = "WIZARD_PATH")]
    config: Option<PathBuf>,
    /// Private provider, market, membership revision and accepted-terms digest list.
    #[arg(long, value_name = "JSON_PATH")]
    inventory: PathBuf,
    /// Explicit additional monitoring attempts at the existing per-probe cost cap.
    #[arg(long, default_value_t = 0)]
    new_probes: u64,
    /// Save a replacement draft. Does not publish, start a model or make a payment.
    #[arg(long,value_name="ACCEPTANCE_DIGEST",requires_all=["confirm_retired","confirm_inventory"])]
    accept: Option<String>,
    /// Confirm the original controller cannot restart, its keys remain under
    /// your control and all prior upstream work has stopped.
    #[arg(long, requires = "accept")]
    confirm_retired: bool,
    /// Confirm you accounted for all buyers and all reservations since the snapshot.
    #[arg(long, requires = "accept")]
    confirm_inventory: bool,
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
    let inventory = ControllerInventory::load(&args.inventory)?;
    let accept = args.accept.map(Digest::new).transpose()?;
    ensure!(
        accept.is_none() || (args.confirm_retired && args.confirm_inventory),
        "confirm the retirement and buyer inventory"
    );
    let keypair = resolve_wallet_keypair_path(&args.wallet)?;
    let key = cached_wallet_signing_key(
        &keypair,
        args.wallet.wallet_password.as_deref().unwrap_or_default(),
    )
    .await?;
    let host = super::super::supervisor::Host::new(
        home(args.wallet.home.as_ref())?,
        keypair,
        config
            .run
            .as_ref()
            .context("Restore the original managed Run.")?
            .wallet_password_file
            .clone(),
        config.profile.provider_pubkey.clone(),
    )?;
    let review = store
        .recover_controller(
            &config,
            &inventory,
            args.new_probes,
            accept.as_ref(),
            &key,
            &host,
        )
        .await?;
    println!("{}", serde_json::to_string_pretty(&review)?);
    if accept.is_none() {
        eprintln!("Preview only. The ledger can check only known reservations. Verify every buyer, including direct buyers, and independently confirm the old controller and all upstream work have stopped. Review withheld allowance and any new cost ceiling. Then repeat with --accept <acceptance_digest> --confirm-retired --confirm-inventory.");
    } else {
        eprintln!("Replacement draft saved. No on-chain change yet. Keep the old setup and runtime archives.");
        if args.new_probes == 0 {
            eprintln!(
                "Wait {} seconds for the first renewal.",
                review
                    .proposed_budget
                    .renew_every_seconds
                    .unwrap_or_default()
            );
        }
        eprintln!("In the same setup wizard run a fresh probe (p), preview (v), verify withdraw_offer, update_membership and set_offer, then publish (u). Use o if publication is interrupted.");
        if review.review_data_handling_again {
            eprintln!("Review and sign fresh data-handling declarations (j then y).");
        }
        eprintln!("After canonical confirmation review Run (g), start (b), then check doctor and buyer visibility. Never join again or repeat checkout.");
    }
    Ok(())
}
