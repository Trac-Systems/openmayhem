//! Operator consent is bound to the reviewed draft and original controller.
use super::*;
use anyhow::{ensure, Context};
use mayhem_proxy::{
    attempts::Digest,
    setup::{platform_policy, FlowConfig, RunLifecycle},
};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long)]
    name: Option<Name>,
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Inspect a provider proxy serve/add configuration. Read-only, no keys or URLs printed.
    #[arg(long, value_name="PATH", conflicts_with_all=["name","config","accept"])]
    managed_config: Option<PathBuf>,
    /// Accept the displayed terms and retire only this setup's matching supervised Run.
    #[arg(long, value_name = "ACCEPTANCE_DIGEST")]
    accept: Option<String>,
    #[command(flatten)]
    wallet: WalletLocatorArgs,
}

pub async fn run(args: Args) -> Result<()> {
    if let Some(path) = args.managed_config {
        let bytes = mayhem_proxy::connector::config::private_file(&path, 4 * 1024 * 1024)?;
        let config: mayhem_proxy::managed::Config =
            serde_json::from_slice(&bytes).context("Invalid managed provider configuration")?;
        let policy = platform_policy(&config.network)?
            .context("This command is only for OpenMayhem mainnet setups.")?;
        let hash = policy.digest().map_err(anyhow::Error::msg)?;
        let mut routes = Vec::new();
        for route in config.routes {
            let current = route
                .settlement_policy
                .digest()
                .map_err(anyhow::Error::msg)?;
            routes.push(serde_json::json!({"route_id":route.id, "current_hash":current, "matches":current==hash}));
        }
        let result = serde_json::json!({"provider_pubkey": config.provider_pubkey, "platform_policy":policy,"platform_hash":hash,"routes":routes});
        println!("{}", serde_json::to_string_pretty(&result)?);
        eprintln!("Inspection only. Never edit wizard-managed files. Use the named setup for those. For an independently managed file, review the terms before updating the selected route and restarting its controller.");
        return Ok(());
    }
    let path = config_path(
        args.wallet.home.as_ref(),
        args.name.as_ref(),
        args.config.as_ref(),
    )?;
    let config = FlowConfig::load(&path)?;
    let policy = platform_policy(&config.profile.network)?
        .context("This command is only for OpenMayhem mainnet setups.")?;
    let store = Store::open(&config.directory)?;
    let draft = store.inspect()?;
    ensure!(
        draft.network == config.profile.network
            && draft.provider_pubkey == config.profile.provider_pubkey,
        "Select the original setup for this provider and network."
    );
    let plan = store.settlement_review()?;
    ensure!(
        plan.revision == draft.revision
            && plan.provider_pubkey == draft.provider_pubkey
            && plan.platform_policy == policy,
        "The setup changed. Review it again."
    );
    let Some(accept) = args.accept else {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        if plan.acceptance_digest.is_some() {
            eprintln!("Verified usage can be paid on complete, partial, refused and cancelled outcomes. No running checkpoints. Expired uncertain holds release unfinalized amounts and block retry. If you accept, repeat with --accept followed by acceptance_digest. This stops only the listed supervised controller, if present. Then use Begin Run in this same wizard.");
        } else {
            eprintln!("These terms already match. Check peer synchronization and the actual running worker configuration before announcing availability.");
        }
        return Ok(());
    };
    let digest = Digest::new(accept)?;
    ensure!(
        plan.acceptance_digest.as_ref() == Some(&digest),
        "No matching pending change. Review the current terms first."
    );
    let host = if plan.controller_to_retire.is_some() {
        let run = config
            .run
            .context("The original supervisor settings are required.")?;
        Some(super::super::supervisor::Host::new(
            home(args.wallet.home.as_ref())?,
            resolve_wallet_keypair_path(&args.wallet)?,
            run.wallet_password_file,
            plan.provider_pubkey,
        )?)
    } else {
        None
    };
    let result = store
        .accept_platform_policy(
            &digest,
            config
                .peer_rpc
                .as_deref()
                .context("Original peer RPC is required.")?,
            config.timeout_ms,
            host.as_ref().map(|h| h as &dyn RunLifecycle),
        )
        .await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    if result.published {
        eprintln!("Updated local terms. Open the same setup wizard, review Run (g) and begin Run (b). Your listing, prices and admission are unchanged.");
    } else {
        eprintln!("Updated local terms. Continue the existing setup wizard.");
    }
    Ok(())
}
