//! Receipt bounds for the native DeepSeek tokenizer and its pinned inference runtime.
use super::*;

#[derive(Debug)]
pub(super) struct Budget {
    pub prompt: u64,
    pub output_limit: u64,
    last: Mutex<Option<(u64, ReceiptUsage)>>,
}

impl Budget {
    pub(super) fn new(prompt: u64, output_limit: u64) -> Self {
        Self {
            prompt,
            output_limit,
            last: Mutex::new(None),
        }
    }

    pub(super) fn observe_signed(
        &self,
        seq: u64,
        usage: &ReceiptUsage,
    ) -> Result<(), GatewaySessionError> {
        let mut last = self.last.lock_recover("native receipt high water");
        if let Some((old_seq, old)) = last.as_ref() {
            if seq < *old_seq
                || (seq == *old_seq && old != usage)
                || old.input_tokens() != usage.input_tokens()
                || old.cached_input_tokens() != usage.cached_input_tokens()
                || old.output_tokens() > usage.output_tokens()
            {
                return Err(GatewaySessionError::new(
                    "native receipt changed previously signed usage",
                ));
            }
        }
        *last = Some((seq, usage.clone()));
        Ok(())
    }
}

pub(super) fn verified_usage(
    invocation: &GatewaySessionInvocation,
    reported: Option<&ReceiptUsage>,
    local_output: u64,
) -> Result<ReceiptUsage, GatewaySessionError> {
    let budget = invocation.native_budget.as_ref().ok_or_else(|| {
        GatewaySessionError::new(
            "native billing requires the selected provider's exact input count",
        )
    })?;
    let count = budget.prompt;
    let usage = reported.ok_or_else(|| GatewaySessionError::new("missing native usage receipt"))?;
    let voucher = &invocation.spend_voucher.body;
    let prior = &voucher.billing_prior_usage;
    if count == 0
        || count >= u64::from(invocation.served_ctx)
        || !usage.is_monotonic_from(prior)
        || (voucher.billing_prior_au_owed_cum == 0 && prior != &ReceiptUsage::default())
        || usage.units().keys().any(|unit| {
            !matches!(
                unit.as_str(),
                USAGE_INPUT_TOKEN | USAGE_CACHED_INPUT_TOKEN | USAGE_OUTPUT_TOKEN
            )
        })
    {
        return Err(GatewaySessionError::new(
            "invalid cumulative native token usage",
        ));
    }
    let required = [
        USAGE_INPUT_TOKEN,
        USAGE_CACHED_INPUT_TOKEN,
        USAGE_OUTPUT_TOKEN,
    ];
    if required.iter().any(|unit| {
        !voucher
            .locked_rate_map
            .iter()
            .any(|rate| rate.unit == *unit)
    }) {
        return Err(GatewaySessionError::new(
            "native token pricing is incomplete",
        ));
    }
    // A logical retry can resume with different context. Input was already
    // paid for once. Both original input buckets must stay exactly as signed.
    if voucher.billing_prior_au_owed_cum != 0 {
        if usage.input_tokens() != prior.input_tokens()
            || usage.cached_input_tokens() != prior.cached_input_tokens()
        {
            return Err(GatewaySessionError::new(
                "native retry rebilled prompt tokens",
            ));
        }
    } else if usage
        .input_tokens()
        .checked_add(usage.cached_input_tokens())
        != Some(count)
    {
        return Err(GatewaySessionError::new(
            "native receipt differs from the preflight tokenizer count",
        ));
    }
    if usage.output_tokens().checked_sub(prior.output_tokens()) != Some(local_output)
        || local_output > budget.output_limit
        || local_output > u64::from(invocation.served_ctx) - count
    {
        return Err(GatewaySessionError::new(
            "native completion count exceeds the measured output or session budget",
        ));
    }
    Ok(usage.clone())
}

pub(super) fn verified_attempt(
    invocation: &GatewaySessionInvocation,
    reported: &ReceiptUsage,
) -> Result<Usage, GatewaySessionError> {
    let prior_output = invocation
        .spend_voucher
        .body
        .billing_prior_usage
        .output_tokens();
    let output = reported
        .output_tokens()
        .checked_sub(prior_output)
        .ok_or_else(|| GatewaySessionError::new("native output regressed"))?;
    verified_usage(invocation, Some(reported), output)?;
    let input = invocation
        .native_budget
        .as_ref()
        .expect("verified native prompt count")
        .prompt;
    Ok(Usage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: input + output,
    })
}

pub(super) fn reasoning_attribution(
    native: bool,
    text: &str,
    attribution: &BTreeMap<String, u64>,
) -> Result<(), GatewaySessionError> {
    if !native {
        return validate_reasoning_evidence_attribution(text, attribution);
    }
    // The pinned runtime includes hidden reasoning in its sampled output count.
    // It does not expose a separately measured native reasoning counter.
    if attribution
        .get("reasoning_output_tokens")
        .copied()
        .unwrap_or(0)
        != 0
    {
        return Err(GatewaySessionError::new(
            "unmeasured native reasoning attribution",
        ));
    }
    Ok(())
}

/// The final stream frame describes this physical attempt. The signed receipt
/// accumulates paid logical attempts, including input paid only once.
pub(super) fn verify_final_delta(
    budget: &Budget,
    delta: Option<&ReceiptUsage>,
    receipt: &ReceiptUsage,
    voucher: &SpendVoucherBody,
) -> Result<(), GatewaySessionError> {
    let delta =
        delta.ok_or_else(|| GatewaySessionError::new("missing native final stream usage"))?;
    if delta
        .input_tokens()
        .checked_add(delta.cached_input_tokens())
        != Some(budget.prompt)
        || delta.units().keys().any(|k| {
            !matches!(
                k.as_str(),
                USAGE_INPUT_TOKEN | USAGE_CACHED_INPUT_TOKEN | USAGE_OUTPUT_TOKEN
            )
        })
        || delta
            .output_tokens()
            .checked_add(voucher.billing_prior_usage.output_tokens())
            != Some(receipt.output_tokens())
        || (voucher.billing_prior_au_owed_cum == 0 && delta != receipt)
    {
        return Err(GatewaySessionError::new(
            "native stream usage disagrees with the signed receipt",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_invocation;
    use super::*;

    fn native_invocation() -> GatewaySessionInvocation {
        let mut i = test_invocation();
        i.served_ctx = 262_144;
        i.spend_voucher.body.served_ctx = i.served_ctx;
        i.native_budget = Some(Arc::new(Budget::new(2409, 64)));
        i.spend_voucher.body.locked_rate_map = serde_json::from_str(include_str!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/initial-rate-map.json"
        ))
        .unwrap();
        i
    }

    #[test]
    fn deepseek_cache_hit_cost_uses_locked_rates_and_actual_tokens() {
        let i = native_invocation();
        let usage = ReceiptUsage::text_with_cached(4, 2405, 2);
        let got = verified_attempt(&i, &usage).unwrap();
        assert_eq!(
            (got.prompt_tokens, got.completion_tokens, got.total_tokens),
            (2409, 2, 2411)
        );
        assert_eq!(calculate_locked_au_owed(&i, &usage), 2_007_750_000_000);
        let fresh = ReceiptUsage::text(2409, 2);
        assert_eq!(calculate_locked_au_owed(&i, &fresh), 32_671_500_000_000);
        assert!(verified_usage(&i, None, 2).is_err());
        assert!(verified_usage(&i, Some(&usage), 3).is_err());
        assert!(verified_attempt(&i, &ReceiptUsage::text_with_cached(5, 2405, 2)).is_err());
        assert!(verified_attempt(&i, &ReceiptUsage::text(2409, 65)).is_err());
        let extra = usage.saturating_add(&ReceiptUsage::from_units([("image", 1)]));
        assert!(verified_attempt(&i, &extra).is_err());
    }

    #[test]
    fn deepseek_signed_receipt_requires_matching_final_stream_evidence() {
        let i = native_invocation();
        let budget = i.native_budget.as_ref().unwrap();
        let voucher = &i.spend_voucher.body;
        let usage = ReceiptUsage::text_with_cached(4, 2405, 2);
        verify_final_delta(budget, Some(&usage), &usage, voucher).unwrap();
        assert!(verify_final_delta(budget, None, &usage, voucher).is_err());
        assert!(
            verify_final_delta(budget, Some(&ReceiptUsage::text(2409, 2)), &usage, voucher)
                .is_err()
        );
        assert!(verify_final_delta(
            budget,
            Some(&ReceiptUsage::text_with_cached(4, 2405, 1)),
            &usage,
            voucher
        )
        .is_err());
    }

    #[test]
    fn deepseek_retry_preserves_prior_payment_and_output_is_incremental() {
        let mut i = native_invocation();
        let prior = ReceiptUsage::text_with_cached(4, 2405, 2);
        i.spend_voucher.body.billing_prior_au_owed_cum = calculate_locked_au_owed(&i, &prior);
        i.spend_voucher.body.billing_prior_usage = prior.clone();
        i.native_budget = Some(Arc::new(Budget::new(2600, 64)));
        let next = ReceiptUsage::text_with_cached(4, 2405, 5);
        let got = verified_attempt(&i, &next).unwrap();
        assert_eq!((got.prompt_tokens, got.completion_tokens), (2600, 3));
        assert_eq!(calculate_locked_au_owed(&i, &next), 2_232_750_000_000);
        assert!(verified_attempt(&i, &ReceiptUsage::text_with_cached(195, 2405, 5)).is_err());
        assert!(verified_attempt(&i, &ReceiptUsage::text_with_cached(4, 2405, 1)).is_err());
        let mut bad = i;
        bad.spend_voucher
            .body
            .locked_rate_map
            .retain(|r| r.unit != USAGE_CACHED_INPUT_TOKEN);
        assert!(verified_attempt(&bad, &next).is_err());
    }

    #[test]
    fn deepseek_receipt_replay_cannot_reclassify_cached_tokens() {
        let budget = Budget::new(2409, 64);
        let first = ReceiptUsage::text_with_cached(4, 2405, 0);
        budget.observe_signed(1, &first).unwrap();
        budget.observe_signed(1, &first).unwrap();
        assert!(budget
            .observe_signed(2, &ReceiptUsage::text(2409, 1))
            .is_err());
        let second = ReceiptUsage::text_with_cached(4, 2405, 4);
        budget.observe_signed(2, &second).unwrap();
        assert!(budget.observe_signed(2, &first).is_err());
        assert!(budget.observe_signed(3, &first).is_err());
    }
}
