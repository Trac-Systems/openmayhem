//! Provider startup uses the existing encrypted wallet and protected SC-Bridge.
mod monitoring;
mod recovery;
pub(crate) mod setup;
pub(crate) mod supervisor;
use super::{cached_wallet_signing_key, resolve_wallet_keypair_path, WalletLocatorArgs};
use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use mayhem_proxy::{
    managed::{Health, Prepared},
    signing::Authority,
};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::watch;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Read live local readiness, slots and remaining monitoring allowance without stopping the controller.
    Health(monitoring::Options),
    /// Explain why a proxy is not serving and suggest safe next steps. Never spends or restarts.
    Doctor(monitoring::Options),
    /// Prepare a private setup, explicitly publish admitted declarations, or recover them.
    Setup {
        #[command(subcommand)]
        command: setup::Command,
    },
    /// Refresh or inspect proxy markets without ledger writes.
    Catalog {
        #[command(subcommand)]
        command: mayhem_proxy::cli::CatalogCommand,
    },
    /// Serve explicitly configured proxy routes and recover retained sessions.
    /// Does not register markets, pay admission or download/start an upstream model.
    Serve(ServeArgs),
    /// Install a restartable proxy controller in the existing local mayhemd.
    Add(supervisor::AddArgs),
    /// Resolve one operator monitoring probe after checking the original upstream stopped it.
    /// Stop this proxy controller first. Never resolves customer requests or refunds probe budget.
    ResolveRecoveryProbe(recovery::Args),
    /// Inspect retained monitoring probes and allowance; stop the proxy controller first.
    RecoveryStatus(recovery::StatusArgs),
    /// Recover one failed customer capacity slot after verifying its upstream stopped.
    /// Stop this controller first. Preserves uncertain billing and prevents redispatch.
    ResolveStoppedExecution(recovery::Args),
}
#[derive(Debug, Args)]
pub struct ServeArgs {
    #[arg(long, value_name = "PATH")]
    config: PathBuf,
    #[command(flatten)]
    wallet: WalletLocatorArgs,
    #[arg(long, hide = true)]
    supervised: bool,
    #[arg(long, hide = true, requires = "supervised")]
    expected_config_digest: Option<String>,
}
pub async fn run(command: Command) -> Result<()> {
    let args = match command {
        Command::Health(args) => return monitoring::inspect(args, false),
        Command::Doctor(args) => return monitoring::inspect(args, true),
        Command::Setup { command } => return setup::run(command).await,
        Command::Catalog { command } => {
            return mayhem_proxy::cli::run(mayhem_proxy::cli::Command::Catalog { command })
                .await
                .map_err(Into::into)
        }
        Command::Serve(args) => args,
        Command::Add(args) => return supervisor::add(args).await,
        Command::ResolveRecoveryProbe(args) => return recovery::resolve(args).await,
        Command::RecoveryStatus(args) => return recovery::status(args).await,
        Command::ResolveStoppedExecution(args) => return recovery::resolve_execution(args).await,
    };
    let config = args.config;
    let expected_config_digest = args
        .expected_config_digest
        .map(mayhem_proxy::attempts::Digest::new)
        .transpose()?;
    let prepared = tokio::task::spawn_blocking(move || {
        if let Some(expected) = expected_config_digest {
            Prepared::load_supervised_pinned(&config, &expected)
        } else if args.supervised {
            Prepared::load_supervised(&config)
        } else {
            Prepared::load(&config)
        }
    })
    .await
    .context("preparing proxy provider configuration")??;
    let keypair = resolve_wallet_keypair_path(&args.wallet)?;
    let key = cached_wallet_signing_key(
        &keypair,
        args.wallet.wallet_password.as_deref().unwrap_or_default(),
    )
    .await
    .context("unlocking the existing proxy provider wallet")?;
    let signer = Arc::new(Authority::from_unlocked_wallet(
        key,
        prepared.identity().clone(),
    )?);
    let provider = prepared.open(signer)?;
    let (shutdown, stop) = watch::channel(false);
    let (updates, health) = watch::channel(Health::default());
    let observer = tokio::spawn(provider.monitoring().run(health.clone()));
    let work = provider.run(stop, updates);
    tokio::pin!(work);
    let result = tokio::select! {
        value = &mut work => value.map_err(anyhow::Error::new),
        signal = stop_signal() => {
            shutdown.send_replace(true);
            let result = work.await;
            signal?;
            result.map_err(anyhow::Error::new)
        }
    };
    // Monitor failure cannot change the serving result.
    let _ = observer.await;
    // One bounded summary; never log prompts, endpoint URLs, credentials or
    // every maintenance tick. The supervisor owns restart/backoff policy.
    println!("{}", serde_json::to_string(&*health.borrow())?);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }
    #[test]
    fn all_setup_openers_accept_validated_names_and_core_home() {
        for command in ["init", "wizard", "resume", "status", "inspect"] {
            assert!(
                Cli::try_parse_from([
                    "proxy",
                    "setup",
                    command,
                    "--name",
                    "model-two",
                    "--home",
                    "/private/core"
                ])
                .is_ok(),
                "{command}"
            );
            assert!(
                Cli::try_parse_from(["proxy", "setup", command, "--name", "../escape"]).is_err(),
                "{command}"
            );
        }
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "payment-registration",
            "--name",
            "model-two",
            "--home",
            "/private/core",
            "--expected-revision",
            "2"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "list",
            "--home",
            "/private/core",
            "--after",
            "alpha",
            "--limit",
            "1"
        ])
        .is_ok());
        for limit in ["0", "65"] {
            assert!(Cli::try_parse_from(["proxy", "setup", "list", "--limit", limit]).is_err());
        }
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "resume",
            "--name",
            "alpha",
            "--directory",
            "/private/other"
        ])
        .is_err());
    }
    #[test]
    fn proxy_provider_serve_uses_existing_wallet_arguments_and_preserves_catalog() {
        let parsed = Cli::try_parse_from([
            "proxy",
            "serve",
            "--config",
            "provider.json",
            "--home",
            "/tmp/example-wallet",
        ])
        .unwrap();
        let Command::Serve(args) = parsed.command else {
            panic!("serve required")
        };
        assert_eq!(args.config, PathBuf::from("provider.json"));
        assert_eq!(args.wallet.home, Some(PathBuf::from("/tmp/example-wallet")));
        assert!(Cli::try_parse_from(["proxy", "serve"]).is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "serve",
            "--config",
            "provider.json",
            "--private-key",
            "not-a-supported-option"
        ])
        .is_err());
        assert!(matches!(
            Cli::try_parse_from(["proxy", "catalog", "status", "--config", "catalog.json"])
                .unwrap()
                .command,
            Command::Catalog { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "proxy",
                "add",
                "--config",
                "provider.json",
                "--wallet-password-file",
                "/private/reference-only"
            ])
            .unwrap()
            .command,
            Command::Add(_)
        ));
        let Command::Serve(supervised) = Cli::try_parse_from([
            "proxy",
            "serve",
            "--config",
            "provider.json",
            "--supervised",
        ])
        .unwrap()
        .command
        else {
            panic!("serve required")
        };
        assert!(supervised.supervised);
    }

    #[test]
    fn proxy_setup_commands_are_explicit_local_operations_without_wallet_arguments() {
        for args in [
            vec!["proxy", "setup", "profiles"],
            vec![
                "proxy",
                "setup",
                "discover",
                "--directory",
                "/private/setup",
                "--connection",
                "/private/connection.json",
                "--expected-revision",
                "0",
            ],
            vec![
                "proxy",
                "setup",
                "inventory",
                "--directory",
                "/private/setup",
                "--show-models",
            ],
            vec![
                "proxy",
                "setup",
                "prepare",
                "--directory",
                "/private/setup",
                "--input",
                "/private/profile.json",
            ],
            vec![
                "proxy",
                "setup",
                "prepare",
                "--directory",
                "/private/setup",
                "--input",
                "/private/profile.json",
                "--expected-revision",
                "2",
            ],
            vec!["proxy", "setup", "resume", "--directory", "/private/setup"],
            vec![
                "proxy",
                "setup",
                "create",
                "--directory",
                "/private/setup",
                "--input",
                "/private/declaration.json",
            ],
            vec![
                "proxy",
                "setup",
                "update",
                "--directory",
                "/private/setup",
                "--expected-revision",
                "1",
                "--input",
                "/private/declaration.json",
            ],
            vec![
                "proxy",
                "setup",
                "check",
                "--directory",
                "/private/setup",
                "--expected-revision",
                "2",
            ],
            vec!["proxy", "setup", "inspect", "--directory", "/private/setup"],
            vec![
                "proxy",
                "setup",
                "admission-check",
                "--directory",
                "/private/setup",
                "--expected-revision",
                "2",
                "--peer-rpc",
                "http://127.0.0.1:17800/v1",
            ],
            vec![
                "proxy",
                "setup",
                "probe",
                "--directory",
                "/private/setup",
                "--expected-revision",
                "2",
                "--plan",
                "/private/probe.json",
            ],
            vec![
                "proxy", "setup", "context", "--name", "example", "--tokens", "65536",
            ],
            vec![
                "proxy",
                "setup",
                "recover-probe",
                "--directory",
                "/private/setup",
                "--expected-revision",
                "3",
            ],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args).unwrap().command,
                Command::Setup { .. }
            ));
        }
        assert!(
            Cli::try_parse_from(["proxy", "setup", "check", "--directory", "/private/setup"])
                .is_err()
        );
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "discover",
            "--directory",
            "/private/setup",
            "--connection",
            "/private/connection.json"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "inventory",
            "--directory",
            "/private/setup",
            "--auto-refresh"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "inspect",
            "--directory",
            "/private/setup",
            "--private-key",
            "rejected"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "probe",
            "--directory",
            "/private/setup",
            "--expected-revision",
            "2"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "recover-probe",
            "--directory",
            "/private/setup"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "admission-check",
            "--directory",
            "/private/setup",
            "--peer-rpc",
            "http://127.0.0.1:17800/v1",
        ])
        .is_err());
    }
    #[test]
    fn setup_publication_signing_is_explicit_and_recovery_does_not_unlock_a_wallet() {
        for command in ["publication-plan", "recover-publication"] {
            let mut args = vec![
                "proxy",
                "setup",
                command,
                "--directory",
                "/private/setup",
                "--expected-revision",
                "2",
            ];
            if command == "recover-publication" {
                args.extend(["--peer-rpc", "http://127.0.0.1:17800/v1"]);
            }
            assert!(Cli::try_parse_from(args.clone()).is_ok());
            args.extend(["--wallet-password-file", "/private/wallet-password"]);
            assert!(Cli::try_parse_from(args).is_err());
        }
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "publish",
            "--directory",
            "/private/setup",
            "--expected-revision",
            "2",
            "--peer-rpc",
            "http://127.0.0.1:17800/v1",
            "--home",
            "/private/wallet",
            "--admission-permit",
            "/private/permit.json"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "publish",
            "--directory",
            "/private/setup",
            "--expected-revision",
            "2",
            "--peer-rpc",
            "http://127.0.0.1:17800/v1",
            "--offers-only"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "publish",
            "--directory",
            "/private/setup",
            "--expected-revision",
            "2"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "proxy",
            "setup",
            "recover-publication",
            "--directory",
            "/private/setup",
            "--expected-revision",
            "2",
            "--peer-rpc",
            "http://127.0.0.1:17800/v1",
            "--admission-permit",
            "/private/replacement.json"
        ])
        .is_err());
    }
}
async fn stop_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { r = tokio::signal::ctrl_c() => r?, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
