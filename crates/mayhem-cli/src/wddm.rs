//! NVIDIA's WDDM process table reports PIDs, but Windows manages their allocations.
//! Use dedicated bytes only. Unknown or partial readings must still refuse work.
use std::collections::{BTreeMap, BTreeSet};

type Processes = BTreeMap<u32, usize>;

fn missing_usage(rows: &str, scope: &[u32]) -> Option<Processes> {
    let scope: BTreeSet<_> = scope.iter().copied().collect();
    let mut processes = Processes::new();
    for row in rows.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let (pid, usage) = row.split_once(',')?;
        let pid = pid.trim().parse::<u32>().ok()?;
        if !scope.contains(&pid) {
            continue;
        }
        // Never reinterpret a malformed number or mix TCC and WDDM accounting.
        if pid == 0 || !matches!(usage.trim(), "[N/A]" | "N/A") {
            return None;
        }
        *processes.entry(pid).or_default() += 1;
    }
    (!processes.is_empty()).then_some(processes)
}

fn dedicated_bytes(rows: &str, expected: &Processes) -> Option<u64> {
    let mut seen = BTreeSet::new();
    let mut remaining = expected.clone();
    let mut total = 0u64;
    for row in rows.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let (instance, bytes) = row.split_once(',')?;
        let (pid, adapter) = instance.strip_prefix("pid_")?.split_once("_luid_")?;
        let pid = pid.parse::<u32>().ok()?;
        let Some(count) = remaining.get_mut(&pid) else {
            continue;
        };
        if adapter.is_empty() || !seen.insert(instance) {
            return None;
        }
        let bytes = bytes.parse::<u64>().ok()?;
        total = total.checked_add(bytes)?;
        if bytes > 0 {
            *count = count.saturating_sub(1);
        }
    }
    (total > 0 && remaining.values().all(|count| *count == 0)).then_some(total)
}

#[cfg(windows)]
pub(super) async fn process_bytes(rows: &str, scope: &[u32]) -> anyhow::Result<u64> {
    use anyhow::Context;
    let targets = missing_usage(rows, scope).context("invalid NVIDIA process memory sample")?;
    // The existing helper bounds the output, kills stalled probes and caches failures.
    let output = super::provider_engine_probe_output(super::Command::new("powershell").args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        r#"$ErrorActionPreference='Stop'; Get-CimInstance -ClassName Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory -Property Name,DedicatedUsage -ErrorAction Stop | ForEach-Object { if ($_.Name -match '^pid_[0-9]+_luid_') { [Console]::WriteLine(('{0},{1}' -f $_.Name,$_.DedicatedUsage)) } }"#,
    ]))
    .await?;
    dedicated_bytes(std::str::from_utf8(&output)?, &targets)
        .context("missing or invalid Windows dedicated GPU process counters")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fallback_for_unambiguous_scoped_unavailable_values() {
        let input = "8, 24\r\n42, [N/A]\r\n72, N/A\r\n";
        assert_eq!(
            missing_usage(input, &[42, 72, 81]),
            Some(Processes::from([(42, 1), (72, 1)]))
        );
        for broken in [
            "",
            "8, [N/A]",
            "42, 15",
            "42, 1\n72, [N/A]",
            "42, bad",
            "42, [N/A]\ninvalid",
        ] {
            assert!(missing_usage(broken, &[42, 72]).is_none());
        }
    }

    #[test]
    fn sums_dedicated_bytes_over_devices_only_for_scoped_gpu_processes() {
        let targets = missing_usage("42, [N/A]\n42, [N/A]\n72, [N/A]", &[42, 72]).unwrap();
        let data = "pid_8_luid_x,999\r\npid_42_luid_a,1024\r\npid_42_luid_b,2048\r\npid_72_luid_a,4096\r\n";
        assert_eq!(dedicated_bytes(data, &targets), Some(7168));
        assert!(dedicated_bytes("pid_42_luid_a,1\npid_72_luid_b,2", &targets).is_none());
    }

    #[test]
    fn refuses_incomplete_ambiguous_and_overflowing_windows_samples() {
        let targets = Processes::from([(42, 1), (72, 1)]);
        for extra in [
            "",
            "bad",
            "pid_72_luid_a,",
            "pid_72_luid_a,0",
            "pid_72_luid_a,-1",
            "pid_72_luid_a,18446744073709551615",
            "pid_72_luid_a,1\npid_72_luid_a,1",
        ] {
            assert!(dedicated_bytes(&format!("pid_42_luid_a,1\n{extra}"), &targets).is_none());
        }
    }
}
