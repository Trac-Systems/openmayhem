use super::*;
use mayhem_proxy::setup::{monitoring, named::Name, FlowConfig};

#[derive(Debug, Args)]
pub struct Options {
    /// Named wizard setup. Defaults to the existing default setup.
    #[arg(long,conflicts_with_all=["config","managed_config"])]
    name: Option<Name>,
    /// Private wizard.json for an explicitly configured setup.
    #[arg(long, conflicts_with = "managed_config")]
    config: Option<PathBuf>,
    /// Direct Serve configuration for a manually managed controller.
    #[arg(long)]
    managed_config: Option<PathBuf>,
    #[arg(long)]
    home: Option<PathBuf>,
    /// Emit one bounded report suitable for an agent.
    #[arg(long)]
    json: bool,
}

pub fn inspect(args: Options, doctor: bool) -> Result<()> {
    let mut reports = Vec::new();
    if let Some(path) = args.managed_config {
        let rows=monitoring::managed_reports(&crate::absolutize(path)?)
            .context("No current private snapshot for that managed config. Check the provider controller and its version.")?;
        if args.json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({"routes":rows}))?
            );
            return Ok(());
        }
        reports.extend(rows.into_iter().map(|(id, r)| (id.as_str().to_owned(), r)));
    } else {
        let name = if args.config.is_none() {
            Some(args.name.unwrap_or_default())
        } else {
            None
        };
        let path = setup::config_path(args.home.as_ref(), name.as_ref(), args.config.as_ref())?;
        let config=FlowConfig::load(&path).context("Cannot load this provider setup. Check --home and --name with mayhem provider proxy setup list.")?;
        let report = monitoring::for_setup(&config, name.as_ref())?;
        if args.json {
            println!("{}", serde_json::to_string(&report)?);
            return Ok(());
        }
        reports.push((
            name.map(|n| n.to_string())
                .unwrap_or_else(|| "proxy".into()),
            report,
        ));
    }
    for (name, r) in reports {
        println!("{name}  {} ({})", r.status, r.reason);
        println!(
            "Local heartbeat {}   Speed {}   Free slots {}",
            r.heartbeat,
            r.throughput_evidence,
            r.free_slots
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unknown".into())
        );
        if let Some(n) = r.advertised_free_slots {
            println!("Slots in current local publication {n}   Buyer routing unverified");
        }
        if let Some(ms) = r.throughput_remaining_ms {
            println!("Time left on speed evidence {ms} ms");
        }
        if let Some(b) = r.probe_budget {
            println!("Probes used {}   Initial allowance {}   Available now {}   Cost allocated {}/{} micro-USD",b.used_attempts,b.max_attempts,b.remaining_by_budget,b.allocated_cost_microusd,b.max_cost_microusd);
            if let Some(s) = b.renew_every_seconds {
                println!(
                    "Renewal enabled at most once per {s} seconds after the initial allowance."
                );
            }
            if let Some(wait) = b.retry_after_ms {
                println!("Allowance wait {wait} ms");
            }
        }
        if doctor || !r.local_ready {
            println!("{}", r.recommended_action);
            if let Some(command) = r.command {
                println!("{command}");
            }
        }
    }
    Ok(())
}
