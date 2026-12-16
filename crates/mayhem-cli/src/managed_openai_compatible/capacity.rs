//! The signed recipe specifies engine geometry. Only signed dispatch evidence
//! can authorize independent sessions. Per-process limits may lower capacity.
use super::{ensure, sha256_bytes, Result};

pub(super) fn context_pool(context: u32, slots: u32) -> Result<u32> {
    ensure!(
        context > 0 && (1..=64).contains(&slots),
        "invalid context or slot count"
    );
    context
        .checked_mul(slots)
        .ok_or_else(|| anyhow::anyhow!("aggregate context overflows u32"))
}

/// Validate a shared scheduler against the provider's independent session budget.
/// Internal engine work may use additional scheduler lanes.
pub(super) fn scheduler(slots: u32, signed: u32, lanes: u32) -> Result<()> {
    ensure!(
        slots == signed && slots > 0 && slots <= lanes && lanes <= 64,
        "signed concurrency, recipe and scheduler capacity disagree"
    );
    Ok(())
}

/// Only the capacity fields of these strictly pinned templates may vary.
/// The digest still covers every byte, including the slot count and any
/// batch-invariance setting. A change also needs a signed catalog binding.
pub(crate) fn matches_recipe(template: &[u8], slots: u32, digest: &str) -> bool {
    if !(1..=64).contains(&slots) {
        return false;
    }
    let Ok(mut recipe) = serde_json::from_slice::<serde_json::Value>(template) else {
        return false;
    };
    if recipe["max_concurrent"].as_u64() == Some(u64::from(slots)) {
        return sha256_bytes(template) == digest;
    }
    if !recipe["max_concurrent"].is_u64() {
        return false;
    }
    recipe["max_concurrent"] = slots.into();
    if let Some(invariant) = recipe.get_mut("batch_invariant") {
        *invariant = (slots > 1).into();
    }
    let Ok(mut bytes) = serde_json::to_vec_pretty(&recipe) else {
        return false;
    };
    if template.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    sha256_bytes(&bytes) == digest
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_window_per_slot_and_overflow() {
        for slots in [1, 2, 3, 8, 64] {
            assert_eq!(context_pool(262_144, slots).unwrap(), 262_144 * slots);
        }
        for (context, slots) in [(0, 1), (1024, 0), (1, 65), (u32::MAX, 2)] {
            assert!(context_pool(context, slots).is_err());
        }
    }

    #[test]
    fn signed_capacity_is_bounded_by_the_engine() {
        for (slots, signed, lanes) in [(0, 0, 2), (3, 2, 4), (2, 2, 1), (65, 65, 65)] {
            assert!(scheduler(slots, signed, lanes).is_err());
        }
        scheduler(1, 1, 2).unwrap();
        scheduler(3, 3, 4).unwrap();
    }
}
