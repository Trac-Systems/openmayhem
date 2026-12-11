use serde_json::Value;

use super::{backend_error, Result, UsageCounters};

/// Request-local accounting for llama.cpp b13151-f7c9e791e.
pub(super) struct StreamUsage {
    max_output: u32,
    progress: Option<PromptProgress>,
    timings: Option<Timings>,
    latest: Option<UsageCounters>,
    pub(super) final_usage: Option<UsageCounters>,
}

#[derive(Clone, Copy)]
struct PromptProgress {
    total: u32,
    cached: u32,
    processed: u32,
}

#[derive(Clone, Copy)]
struct Timings {
    cached: u32,
    fresh: u32,
    generated: u32,
}

impl StreamUsage {
    pub(super) fn new(max_output: u32) -> Self {
        Self {
            max_output,
            progress: None,
            timings: None,
            latest: None,
            final_usage: None,
        }
    }

    pub(super) fn observe(&mut self, frame: &Value) -> Result<Option<(UsageCounters, bool)>> {
        let progress = frame
            .get("prompt_progress")
            .map(parse_progress)
            .transpose()?;
        let timings = frame.get("timings").map(parse_timings).transpose()?;
        let usage = frame
            .get("usage")
            .filter(|value| !value.is_null())
            .map(parse_final)
            .transpose()?;

        if self.final_usage.is_some()
            && (progress.is_some() || timings.is_some() || usage.is_some())
        {
            return Err(backend_error("DeepSeek sent counters after final usage"));
        }
        if let Some(progress) = progress {
            if self.progress.is_some_and(|prior| {
                progress.total != prior.total
                    || progress.cached != prior.cached
                    || progress.processed < prior.processed
            }) {
                return Err(backend_error(
                    "DeepSeek prompt progress changed or regressed",
                ));
            }
            self.progress = Some(progress);
        }
        if let Some(timings) = timings {
            if timings.generated > self.max_output
                || self.timings.is_some_and(|prior| {
                    timings.cached != prior.cached
                        || timings.fresh < prior.fresh
                        || timings.generated < prior.generated
                })
            {
                return Err(backend_error(
                    "DeepSeek timings exceeded the budget or regressed",
                ));
            }
            self.timings = Some(timings);
        }
        if let (Some(progress), Some(timings)) = (self.progress, self.timings) {
            let evaluated = timings.prompt_tokens()?;
            if timings.cached != progress.cached
                || evaluated > progress.total
                || (timings.generated > 0 && evaluated != progress.total)
                || (frame.get("prompt_progress").is_some() && evaluated > progress.processed)
            {
                return Err(backend_error(
                    "DeepSeek prompt progress contradicts timings",
                ));
            }
        }

        if let Some(usage) = usage {
            if usage.completion_tokens > self.max_output
                || self.progress.is_some_and(|progress| {
                    progress.total != usage.prompt_tokens
                        || Some(progress.cached) != usage.cached_prompt_tokens
                })
                || self.timings.is_some_and(|prior| {
                    Some(prior.cached) != usage.cached_prompt_tokens
                        || prior.fresh > usage.prompt_tokens - prior.cached
                        || prior.generated > usage.completion_tokens
                })
            {
                return Err(backend_error(
                    "DeepSeek final usage contradicts earlier counters or exceeds the budget",
                ));
            }
            if let Some(timings) = timings {
                if timings.prompt_tokens()? != usage.prompt_tokens
                    || timings.generated != usage.completion_tokens
                {
                    return Err(backend_error(
                        "DeepSeek final usage contradicts final timings",
                    ));
                }
            }
            self.final_usage = Some(usage);
            return Ok(Some((usage, true)));
        }

        let (Some(progress), Some(timings)) = (self.progress, self.timings) else {
            return Ok(None);
        };
        // The progress cursor covers queued tokens. The timing counters report evaluated
        // tokens and must account for the whole prompt before the split becomes billable.
        if progress.processed != progress.total || timings.prompt_tokens()? != progress.total {
            return Ok(None);
        }
        let usage = counters(progress.total, progress.cached, timings.generated)?;
        if self.latest == Some(usage) {
            return Ok(None);
        }
        self.latest = Some(usage);
        Ok(Some((usage, false)))
    }
}

impl Timings {
    fn prompt_tokens(self) -> Result<u32> {
        self.cached
            .checked_add(self.fresh)
            .ok_or_else(|| backend_error("DeepSeek prompt timing counters overflowed"))
    }
}

fn counter(value: &Value, path: &str) -> Result<u32> {
    value
        .pointer(path)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| backend_error(format!("invalid DeepSeek usage counter {path}")))
}

fn parse_progress(value: &Value) -> Result<PromptProgress> {
    let total = counter(value, "/total")?;
    let cached = counter(value, "/cache")?;
    let processed = counter(value, "/processed")?;
    if total == 0 || cached > processed || processed > total {
        return Err(backend_error(
            "DeepSeek prompt progress counts are inconsistent",
        ));
    }
    Ok(PromptProgress {
        total,
        cached,
        processed,
    })
}

fn parse_timings(value: &Value) -> Result<Timings> {
    let timings = Timings {
        cached: counter(value, "/cache_n")?,
        fresh: counter(value, "/prompt_n")?,
        generated: counter(value, "/predicted_n")?,
    };
    timings.prompt_tokens()?;
    Ok(timings)
}

fn parse_final(value: &Value) -> Result<UsageCounters> {
    let usage = counters(
        counter(value, "/prompt_tokens")?,
        counter(value, "/prompt_tokens_details/cached_tokens")?,
        counter(value, "/completion_tokens")?,
    )?;
    if counter(value, "/total_tokens")? != usage.total_tokens {
        return Err(backend_error(
            "DeepSeek final total tokens do not reconcile",
        ));
    }
    Ok(usage)
}

fn counters(prompt: u32, cached: u32, generated: u32) -> Result<UsageCounters> {
    if prompt == 0 || cached > prompt {
        return Err(backend_error(
            "DeepSeek usage has an invalid prompt token split",
        ));
    }
    Ok(UsageCounters {
        total_tokens: prompt
            .checked_add(generated)
            .ok_or_else(|| backend_error("DeepSeek total usage counters overflowed"))?,
        cached_prompt_tokens: Some(cached),
        ..UsageCounters::new(prompt, generated)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn progress(total: u32, cached: u32, processed: u32, evaluated: u32) -> Value {
        json!({
            "prompt_progress":{"total":total,"cache":cached,"processed":processed},
            "timings":{"cache_n":cached,"prompt_n":evaluated,"predicted_n":0},
        })
    }

    fn timings(cached: u32, fresh: u32, output: u32) -> Value {
        json!({"timings":{"cache_n":cached,"prompt_n":fresh,"predicted_n":output}})
    }

    fn final_usage(prompt: u32, cached: u32, output: u32) -> Value {
        json!({
            "usage":{
                "prompt_tokens":prompt,"completion_tokens":output,"total_tokens":prompt+output,
                "prompt_tokens_details":{"cached_tokens":cached},
            },
        })
    }

    #[test]
    fn deepseek_progress_without_complete_prefill_cannot_attest_usage() {
        let mut usage = StreamUsage::new(32);
        assert_eq!(usage.observe(&progress(2409, 2405, 2405, 0)).unwrap(), None);
        assert_eq!(usage.observe(&progress(2409, 2405, 2409, 2)).unwrap(), None);
        assert_eq!(usage.observe(&json!({"usage":null})).unwrap(), None);
        assert_eq!(usage.latest, None);

        let mut usage = StreamUsage::new(32);
        assert_eq!(usage.observe(&timings(2405, 4, 17)).unwrap(), None);
        let expected = counters(2409, 2405, 20).unwrap();
        assert_eq!(
            usage.observe(&final_usage(2409, 2405, 20)).unwrap(),
            Some((expected, true))
        );
    }

    #[test]
    fn deepseek_rejects_contradictory_and_regressing_counters() {
        for frame in [
            progress(2409, 2406, 2409, 3),
            progress(2410, 2405, 2410, 5),
            progress(2409, 2405, 2408, 3),
            timings(2406, 3, 10),
            timings(2405, 3, 10),
            timings(2405, 5, 10),
            timings(2405, 4, 8),
            timings(2405, 4, 33),
            final_usage(2409, 2406, 10),
            final_usage(2410, 2405, 10),
            final_usage(2409, 2405, 8),
            final_usage(2409, 2405, 33),
        ] {
            let mut usage = StreamUsage::new(32);
            assert!(usage
                .observe(&progress(2409, 2405, 2409, 4))
                .unwrap()
                .is_some());
            assert!(usage.observe(&timings(2405, 4, 9)).unwrap().is_some());
            assert_eq!(usage.observe(&json!({"usage":null})).unwrap(), None);
            assert!(usage.observe(&frame).is_err(), "accepted {frame}");
            assert_eq!(usage.latest.unwrap().completion_tokens, 9);
            assert_eq!(usage.final_usage, None);
        }
    }

    #[test]
    fn deepseek_rejects_invalid_exact_counters() {
        let mut disagree = final_usage(2409, 2405, 13);
        disagree["timings"] = timings(2405, 4, 12)["timings"].clone();
        let mut wrong_sum = final_usage(2409, 2405, 13);
        wrong_sum["usage"]["total_tokens"] = json!(2409);
        for frame in [
            progress(2409, 2405, 2404, 0),
            progress(2409, 2405, 2410, 4),
            progress(2409, 2405, 2409, 5),
            final_usage(2409, 2410, 13),
            final_usage(0, 0, 0),
            json!({"usage":{"prompt_tokens":2409,"completion_tokens":0,"total_tokens":2409}}),
            json!({"timings":{"cache_n":1,"prompt_n":4294967295u64,"predicted_n":0}}),
            json!({"timings":{"cache_n":2405,"prompt_n":4,"predicted_n":-1}}),
            json!({"timings":{"cache_n":2405,"prompt_n":4,"predicted_n":1.5}}),
            json!({"timings":{"cache_n":2405,"prompt_n":4,"predicted_n":"1"}}),
            disagree,
            wrong_sum,
        ] {
            assert!(
                StreamUsage::new(32).observe(&frame).is_err(),
                "accepted {frame}"
            );
        }
    }
}
