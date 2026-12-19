use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use serde_json::Value;
use tokio::process::Command;

const WALLET_VERSION: &str = "1.0.1";
const NESTED_WALLET_VERSION: &str = "2.1.3";
const UDX_VERSION: &str = "1.22.3";
const LOCAL_PACKAGE_PINS: &[(&str, &str, &str)] = &[
    ("trac-msb", "msb", "0.2.34"),
    ("trac-peer", "trac-peer", "0.5.4"),
];
const PATCHER_DIRECTORIES: &[&str] = &["hypercore-stallfix", "core-coupler-fix"];
const RUNTIME_CHECK_FILES: &[&str] = &[
    "hypercore-stallfix/apply.mjs",
    "core-coupler-fix/apply.mjs",
    "check-hyperdht-bogon.cjs",
];
const SOURCE_OWNED_DEPENDENCY_DIRS: &[&str] =
    &["trac/msb/node_modules", "trac/trac-peer/node_modules"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Readiness {
    pub(crate) repaired: bool,
}

pub(crate) async fn ensure_ready(intercom_dir: &Path) -> Result<Readiness> {
    let intercom_dir = canonical_directory(intercom_dir, "Intercom runtime root")?;
    let asset_root = intercom_dir
        .parent()
        .context("Intercom runtime root has no asset parent")?;
    let verifier = asset_root
        .join("scripts")
        .join("verify-intercom-dependency-topology.mjs");

    if !verifier.is_file() {
        validate_runtime_topology(&intercom_dir)?;
        return Ok(Readiness { repaired: false });
    }

    if run_verifier(&verifier, &intercom_dir)
        .await?
        .status
        .success()
    {
        validate_runtime_topology(&intercom_dir)?;
        return Ok(Readiness { repaired: false });
    }

    let lock_dir = asset_root.join(".mayhem-local").join("locks");
    fs::create_dir_all(&lock_dir).with_context(|| {
        format!(
            "creating Intercom hydration lock directory {}",
            lock_dir.display()
        )
    })?;
    let lock_path = lock_dir.join("intercom-runtime-hydration.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening Intercom hydration lock {}", lock_path.display()))?;
    lock.lock_exclusive()
        .with_context(|| format!("locking Intercom hydration at {}", lock_path.display()))?;

    let result = async {
        if run_verifier(&verifier, &intercom_dir)
            .await?
            .status
            .success()
        {
            validate_runtime_topology(&intercom_dir)?;
            return Ok(Readiness { repaired: false });
        }

        repair_source_runtime(asset_root, &intercom_dir, &verifier).await?;
        validate_runtime_topology(&intercom_dir)?;
        Ok(Readiness { repaired: true })
    }
    .await;

    let _ = FileExt::unlock(&lock);
    result
}

async fn repair_source_runtime(
    asset_root: &Path,
    intercom_dir: &Path,
    verifier: &Path,
) -> Result<()> {
    let materializer = intercom_dir
        .join("scripts")
        .join("materialize-local-dependencies.mjs");
    let patch_driver = intercom_dir
        .join("scripts")
        .join("apply-hypercore-stallfix.mjs");
    for required in [
        asset_root.join("Cargo.toml"),
        intercom_dir.join("package.json"),
        intercom_dir.join("package-lock.json"),
        intercom_dir.join(".npmrc"),
        materializer.clone(),
        patch_driver.clone(),
        verifier.to_path_buf(),
    ] {
        ensure_regular_file(&required)?;
    }

    ensure_safe_directory_if_present(&intercom_dir.join("node_modules"))?;
    remove_source_owned_dependency_trees(intercom_dir)?;

    run_checked(
        npm_program(),
        ["ci", "--omit=dev", "--install-links=true"],
        intercom_dir,
        "installing the root-authoritative Intercom dependency lock",
    )
    .await?;

    run_checked_paths(
        node_program(),
        [&materializer, intercom_dir],
        intercom_dir,
        "materializing pinned Intercom local packages",
    )
    .await?;
    run_checked_paths(
        node_program(),
        [&patch_driver, intercom_dir],
        intercom_dir,
        "running the pinned Intercom dependency checks and patchers",
    )
    .await?;

    let verified = run_verifier(verifier, intercom_dir).await?;
    if !verified.status.success() {
        bail!(
            "Intercom dependency repair completed but topology verification failed: {}",
            output_detail(&verified)
        );
    }
    Ok(())
}

fn validate_runtime_topology(intercom_dir: &Path) -> Result<()> {
    for relative in SOURCE_OWNED_DEPENDENCY_DIRS {
        let nested = intercom_dir.join(relative);
        if fs::symlink_metadata(&nested).is_ok() {
            bail!(
                "Intercom pinned source retains a generated dependency tree at {}; rerun `mayhem up` from a writable source checkout or reinstall the exact release",
                nested.display()
            );
        }
    }

    let node_modules = canonical_directory(
        &intercom_dir.join("node_modules"),
        "Intercom root node_modules",
    )?;
    let wallet_root = node_modules.join("trac-wallet");
    validate_package_version(&wallet_root, "trac-wallet", WALLET_VERSION)?;
    let wallet_entry = wallet_root.join("index.js");
    ensure_regular_file(&wallet_entry)?;
    let wallet_source = fs::read_to_string(&wallet_entry)
        .with_context(|| format!("reading {}", wallet_entry.display()))?;
    ensure!(
        wallet_source.contains("encodeBech32mSafe"),
        "Intercom root trac-wallet {WALLET_VERSION} does not expose encodeBech32mSafe"
    );
    validate_package_version(&node_modules.join("udx-native"), "udx-native", UDX_VERSION)?;

    let trac_sources = canonical_directory(&intercom_dir.join("trac"), "Intercom pinned sources")?;
    for (name, source, version) in LOCAL_PACKAGE_PINS {
        let installed = node_modules.join(name);
        validate_package_version(&installed, name, version)?;
        let nested = canonical_directory(
            &installed.join("node_modules"),
            &format!("Intercom {name} node_modules"),
        )?;
        validate_package_version(
            &nested.join("trac-wallet"),
            "trac-wallet",
            NESTED_WALLET_VERSION,
        )?;
        validate_materialized_checks(&trac_sources.join(source), &installed)?;
    }
    Ok(())
}

fn validate_package_version(root: &Path, name: &str, expected_version: &str) -> Result<()> {
    canonical_directory(root, &format!("Intercom {name} package"))?;
    let manifest_path = root.join("package.json");
    ensure_regular_file(&manifest_path)?;
    let manifest: Value = serde_json::from_slice(
        &fs::read(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?,
    )
    .with_context(|| format!("parsing {}", manifest_path.display()))?;
    ensure!(
        manifest.get("name").and_then(Value::as_str) == Some(name)
            && manifest.get("version").and_then(Value::as_str) == Some(expected_version),
        "{} must be {name} exact version {expected_version}",
        root.display()
    );
    Ok(())
}

fn validate_materialized_checks(source: &Path, installed: &Path) -> Result<()> {
    canonical_directory(source, "Intercom pinned package")?;
    let source_scripts = source.join("scripts");
    let installed_scripts = installed.join("scripts");
    for scripts in [&source_scripts, &installed_scripts] {
        canonical_directory(scripts, "Intercom package scripts")?;
        for patcher in PATCHER_DIRECTORIES {
            canonical_directory(&scripts.join(patcher), "Intercom package patcher directory")?;
        }
    }
    for relative in RUNTIME_CHECK_FILES {
        let pinned = source_scripts.join(relative);
        let materialized = installed_scripts.join(relative);
        ensure_regular_file(&pinned)?;
        ensure_regular_file(&materialized)?;
        let read =
            |file: &Path| fs::read(file).with_context(|| format!("reading {}", file.display()));
        ensure!(
            read(&pinned)? == read(&materialized)?,
            "Intercom materialized runtime file differs from pinned source: {}",
            materialized.display()
        );
    }
    Ok(())
}

fn remove_source_owned_dependency_trees(intercom_dir: &Path) -> Result<()> {
    for relative in SOURCE_OWNED_DEPENDENCY_DIRS {
        let nested = intercom_dir.join(relative);
        let Ok(metadata) = fs::symlink_metadata(&nested) else {
            continue;
        };
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "refusing to remove non-directory or linked generated dependency path {}",
            nested.display()
        );
        fs::remove_dir_all(&nested).with_context(|| {
            format!(
                "removing stale generated dependency tree {}",
                nested.display()
            )
        })?;
    }
    Ok(())
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting {label} at {}", path.display()))?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "{label} must be a real directory: {}",
        path.display()
    );
    fs::canonicalize(path).with_context(|| format!("resolving {label} at {}", path.display()))
}

fn ensure_safe_directory_if_present(path: &Path) -> Result<()> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Intercom dependency directory must be a real directory: {}",
        path.display()
    );
    Ok(())
}

fn ensure_regular_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting required Intercom file {}", path.display()))?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "required Intercom path must be a regular non-link file: {}",
        path.display()
    );
    Ok(())
}

async fn run_verifier(verifier: &Path, intercom_dir: &Path) -> Result<Output> {
    let mut command = Command::new(node_program());
    command
        .arg(verifier)
        .arg(intercom_dir)
        .current_dir(intercom_dir);
    command.output().await.with_context(|| {
        format!(
            "running Intercom dependency topology verifier {}",
            verifier.display()
        )
    })
}

async fn run_checked<const N: usize>(
    program: &str,
    args: [&str; N],
    cwd: &Path,
    action: &str,
) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .with_context(|| format!("{action}: starting {program}"))?;
    if !output.status.success() {
        bail!("{action} failed: {}", output_detail(&output));
    }
    Ok(())
}

async fn run_checked_paths<const N: usize>(
    program: &str,
    args: [&Path; N],
    cwd: &Path,
    action: &str,
) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .with_context(|| format!("{action}: starting {program}"))?;
    if !output.status.success() {
        bail!("{action} failed: {}", output_detail(&output));
    }
    Ok(())
}

fn output_detail(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    let mut chars = detail.chars();
    let shortened = chars.by_ref().take(4096).collect::<String>();
    if chars.next().is_some() {
        format!("{shortened}...")
    } else if shortened.is_empty() {
        output.status.to_string()
    } else {
        shortened
    }
}

#[cfg(windows)]
fn npm_program() -> &'static str {
    "npm.cmd"
}

#[cfg(not(windows))]
fn npm_program() -> &'static str {
    "npm"
}

fn node_program() -> &'static str {
    "node"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn write_fixture_package(root: &Path, name: &str, version: &str) {
        fs::create_dir_all(root).unwrap();
        fs::write(
            root.join("package.json"),
            format!(r#"{{"name":"{name}","version":"{version}"}}"#),
        )
        .unwrap();
    }

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "mayhem-intercom-runtime-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let intercom = root.join("intercom");
        let node_modules = intercom.join("node_modules");
        for (name, source, version) in LOCAL_PACKAGE_PINS {
            let installed = node_modules.join(name);
            write_fixture_package(&installed, name, version);
            write_fixture_package(
                &installed.join("node_modules").join("trac-wallet"),
                "trac-wallet",
                NESTED_WALLET_VERSION,
            );
            for package in [intercom.join("trac").join(source), installed] {
                for relative in RUNTIME_CHECK_FILES {
                    let file = package.join("scripts").join(relative);
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::write(file, "fixture\n").unwrap();
                }
            }
        }
        write_fixture_package(&node_modules.join("udx-native"), "udx-native", UDX_VERSION);
        write_fixture_package(
            &node_modules.join("trac-wallet"),
            "trac-wallet",
            WALLET_VERSION,
        );
        fs::write(
            node_modules.join("trac-wallet/index.js"),
            "export default class PeerWallet { static encodeBech32mSafe() {} }\n",
        )
        .unwrap();
        intercom
    }

    #[test]
    fn accepts_pinned_runtime_topology() {
        let intercom = fixture();
        validate_runtime_topology(&intercom).unwrap();
        fs::remove_dir_all(intercom.parent().unwrap()).unwrap();
    }

    #[test]
    fn rejects_stale_installed_udx() {
        let intercom = fixture();
        write_fixture_package(
            &intercom.join("node_modules/udx-native"),
            "udx-native",
            "1.22.2",
        );
        let error = validate_runtime_topology(&intercom)
            .unwrap_err()
            .to_string();
        assert!(error.contains("udx-native exact version 1.22.3"), "{error}");
        fs::remove_dir_all(intercom.parent().unwrap()).unwrap();
    }

    #[test]
    fn rejects_missing_or_stale_materialized_checks() {
        let intercom = fixture();
        let scripts = intercom.join("node_modules/trac-peer/scripts");
        let patcher = scripts.join("core-coupler-fix/apply.mjs");
        fs::remove_file(&patcher).unwrap();
        let error = validate_runtime_topology(&intercom)
            .unwrap_err()
            .to_string();
        assert!(error.contains("core-coupler-fix"), "{error}");

        fs::write(patcher, "fixture\n").unwrap();
        fs::write(scripts.join("check-hyperdht-bogon.cjs"), "stale\n").unwrap();
        let error = validate_runtime_topology(&intercom)
            .unwrap_err()
            .to_string();
        assert!(error.contains("differs from pinned source"), "{error}");
        assert!(error.contains("check-hyperdht-bogon.cjs"), "{error}");
        fs::remove_dir_all(intercom.parent().unwrap()).unwrap();
    }

    #[test]
    fn rejects_source_owned_dependency_shadow() {
        let intercom = fixture();
        fs::create_dir_all(intercom.join("trac/trac-peer/node_modules/trac-wallet")).unwrap();
        let error = validate_runtime_topology(&intercom)
            .unwrap_err()
            .to_string();
        assert!(error.contains("generated dependency tree"), "{error}");
        fs::remove_dir_all(intercom.parent().unwrap()).unwrap();
    }

    #[test]
    fn removes_only_real_source_owned_dependency_directories() {
        let intercom = fixture();
        let nested = intercom.join("trac/msb/node_modules/trac-wallet");
        fs::create_dir_all(&nested).unwrap();
        remove_source_owned_dependency_trees(&intercom).unwrap();
        assert!(!intercom.join("trac/msb/node_modules").exists());
        assert!(intercom.join("node_modules/trac-wallet").is_dir());
        fs::remove_dir_all(intercom.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_source_owned_dependency_path() {
        use std::os::unix::fs::symlink;

        let intercom = fixture();
        let outside = intercom.parent().unwrap().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(intercom.join("trac/trac-peer")).unwrap();
        symlink(&outside, intercom.join("trac/trac-peer/node_modules")).unwrap();
        let error = remove_source_owned_dependency_trees(&intercom)
            .unwrap_err()
            .to_string();
        assert!(error.contains("refusing to remove"), "{error}");
        assert!(outside.is_dir());
        fs::remove_dir_all(intercom.parent().unwrap()).unwrap();
    }
}
