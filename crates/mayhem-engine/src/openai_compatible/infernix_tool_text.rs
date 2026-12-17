//! Infernix delivers real calls on the structured channel. A spelling of
//! the XML markers in ordinary tokens can bypass its opener token. Do not
//! interpret those bytes, or let a broken call end a turn as a normal reply.
use super::{mpsc, EngineError, Result, StreamEvent, StreamTextKind, Value};
use std::collections::VecDeque;

pub(super) fn enabled(implementation: &str, body: &Value) -> bool {
    implementation == "infernix"
        && body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
        && body.get("tool_choice").and_then(Value::as_str) != Some("none")
        && body.get("response_format").is_none_or(Value::is_null)
}

pub(super) fn send_content(content: &str, events: &mpsc::Sender<StreamEvent>) -> Result<()> {
    events
        .send(StreamEvent::Text {
            kind: StreamTextKind::Content,
            text: content.to_owned(),
        })
        .map_err(|_| EngineError::Cancelled)
}

const MARKERS: [&str; 5] = [
    "<tool_call>",
    "<function=",
    "<parameter=",
    "</parameter>",
    "</function>",
];
// Only end offsets into StreamCollector.text are buffered, never another
// copy of a file. Preserve exact SSE delta boundaries for pseudo-token IDs.
const MAX_HELD_DELTAS: usize = 16_384;

#[derive(Default)]
pub(super) struct Guard {
    scanned: usize,
    sent: usize,
    ends: VecDeque<usize>,
    suspect: bool,
    code: Option<(u8, usize)>,
}

impl Guard {
    pub(super) fn push(&mut self, text: &str, events: &mpsc::Sender<StreamEvent>) -> Result<()> {
        if self.ends.len() == MAX_HELD_DELTAS {
            // A lone tag in a long explanation is not a failed call. Rescan
            // past it once. Multiple framing markers in an oversized region
            // must not be released as a successful response.
            let after = &text[self.scanned + 1..self.ends[MAX_HELD_DELTAS - 1]];
            if MARKERS.iter().any(|marker| after.contains(marker)) {
                return Err(invalid());
            }
            self.scanned += 1;
            self.suspect = false;
        }
        self.ends.push_back(text.len());
        // Revisit at most one split marker. The remainder of a suspicious
        // reply is checked once at EOF, never rescanned for each token.
        if self.suspect {
            return Ok(());
        }
        let bytes = text.as_bytes();
        while self.scanned < bytes.len() {
            let at = self.scanned;
            let byte = bytes[at];
            if matches!(byte, b'`' | b'~') {
                let mut end = at + 1;
                while end < bytes.len() && bytes[end] == byte {
                    end += 1;
                }
                if end == bytes.len() && end - at < 3 {
                    break;
                }
                let run = (end - at).min(3);
                if self.code == Some((byte, run)) {
                    self.code = None;
                } else if self.code.is_none() && (byte == b'`' || run == 3) {
                    self.code = Some((byte, run));
                }
                self.scanned = end;
                continue;
            }
            if byte == b'<' && self.code.is_none() {
                let tail = &text[at..];
                if MARKERS.iter().any(|marker| tail.starts_with(marker)) {
                    self.suspect = true;
                    break;
                }
                if MARKERS.iter().any(|marker| marker.starts_with(tail)) {
                    break;
                }
            }
            self.scanned += 1;
        }
        self.release(text, self.scanned, events)
    }

    fn release(
        &mut self,
        text: &str,
        until: usize,
        events: &mpsc::Sender<StreamEvent>,
    ) -> Result<()> {
        while let Some(end) = self.ends.front().copied().filter(|&end| end <= until) {
            send_content(&text[self.sent..end], events)?;
            self.sent = end;
            self.ends.pop_front();
        }
        Ok(())
    }

    pub(super) fn finish(mut self, text: &str, events: &mpsc::Sender<StreamEvent>) -> Result<()> {
        if self.suspect {
            let tail = text[self.scanned..].trim_end();
            if let Some(inner) = tail.strip_suffix("</tool_call>") {
                if inner.trim_end().ends_with("</function>")
                    || (inner.starts_with("<tool_call>") && inner.contains("<function="))
                {
                    return Err(invalid());
                }
            }
        }
        self.release(text, text.len(), events)
    }
}

fn invalid() -> EngineError {
    EngineError::InvalidOutput("native tool markup in assistant content".into())
}

#[cfg(test)]
mod tests {
    use super::super::{StreamCollector, StreamTextKind};
    use super::*;
    use serde_json::json;

    const ORPHAN: &str =
        "</parameter> <parameter=path> report.js </parameter> </function> </tool_call>";
    const CALL: &str = "<tool_call>\n<function=write_file>\n<parameter=path>\nreport.js\n</parameter>\n</function>\n</tool_call>";

    fn drain(rx: &mpsc::Receiver<StreamEvent>) -> Vec<String> {
        rx.try_iter()
            .map(|event| match event {
                StreamEvent::Text {
                    kind: StreamTextKind::Content,
                    text,
                } => text,
                _ => panic!("plain text must not deliver any other event"),
            })
            .collect()
    }

    #[test]
    fn only_enabled_on_infernix_with_callable_tools() {
        let mut body = json!({"tools":[{"type":"function","function":{"name":"read_file"}}]});
        assert!(enabled("infernix", &body));
        for other in ["vllm", "llama.cpp"] {
            assert!(!enabled(other, &body));
        }
        assert!(!enabled("infernix", &json!({})));
        assert!(!enabled("infernix", &json!({"tools":[]})));
        body["tool_choice"] = json!("none");
        assert!(!enabled("infernix", &body));
        body["tool_choice"] = json!("auto");
        body["response_format"] = json!({"type":"json_object"});
        assert!(!enabled("infernix", &body));
    }

    #[test]
    fn rejects_full_and_detached_frames_at_every_split_without_promoting_text() {
        for tail in [ORPHAN, CALL, "</function>\r\n</tool_call>  \n"] {
            for i in 0..=tail.len() {
                let (tx, rx) = mpsc::channel();
                let mut guard = Guard::default();
                let mut text = String::from("Inspecting results…");
                guard.push(&text, &tx).unwrap();
                assert_eq!(drain(&rx), [text.clone()]);
                for next in [&tail[..i], &tail[i..]] {
                    if !next.is_empty() {
                        text.push_str(next);
                        guard.push(&text, &tx).unwrap();
                    }
                }
                let err = guard.finish(&text, &tx).unwrap_err();
                assert!(matches!(err, EngineError::InvalidOutput(_)));
                assert!(!err.to_string().contains("report.js"));
                assert!(drain(&rx).is_empty());
            }
        }
    }

    #[test]
    fn prose_and_code_keep_each_original_event_boundary() {
        for sample in [
            "Returning the result. 2 < 3 and </param",
            "The <parameter=path> element is part of the example.",
            "Only one </tool_call>",
            "Nested <function=x> in XML is allowed.",
            "Unicode — 🐦 <div>.</div>\n",
            &format!("`{ORPHAN}`"),
            &format!("```xml\n{CALL}\n```"),
            &format!("~~~xml\n{ORPHAN}\n~~~"),
            &format!("The example is \"{CALL}\"."),
        ] {
            let (tx, rx) = mpsc::channel();
            let mut guard = Guard::default();
            let mut text = String::new();
            for c in sample.chars() {
                text.push(c);
                guard.push(&text, &tx).unwrap();
            }
            guard.finish(&text, &tx).unwrap();
            assert_eq!(
                drain(&rx),
                sample.chars().map(|c| c.to_string()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn actual_function_arguments_and_private_reasoning_are_not_scanned() {
        let (tx, rx) = mpsc::channel();
        let mut collector = StreamCollector {
            tool_text: Some(Guard::default()),
            ..Default::default()
        };
        let args = json!({"content":ORPHAN, "path":"example.txt"}).to_string();
        for delta in [
            json!({"reasoning_content":CALL}),
            json!({"content":"Writing the fixture."}),
            json!({"tool_calls":[{"id":"call_a","index":0,"function":{"name":"write_file","arguments":&args[..10]}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":&args[10..]}}]}),
        ] {
            collector
                .push(json!({"choices":[{"delta":delta}]}), &tx)
                .unwrap();
        }
        collector
            .push(
                json!({"choices":[{"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":77,"completion_tokens":37}}),
                &tx,
            )
            .unwrap();
        let out = collector.finish(&tx).unwrap();
        let envelopes: Vec<_> = rx
            .try_iter()
            .filter_map(|event| match event {
                StreamEvent::Text {
                    kind: StreamTextKind::ToolCallEnvelope,
                    text,
                } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(envelopes.len(), 1);
        assert!(out.text.ends_with(&envelopes[0]));
        let parsed: Value = serde_json::from_str(&envelopes[0]).unwrap();
        assert_eq!(parsed["tool_calls"][0]["function"]["arguments"], args);
        assert_eq!(
            (out.usage.prompt_tokens, out.usage.completion_tokens),
            (77, 37)
        );
    }

    #[test]
    fn a_single_tag_does_not_limit_the_length_of_a_normal_answer() {
        let (tx, rx) = mpsc::channel();
        let mut guard = Guard::default();
        let mut text = String::from("The closing </parameter> tag. ");
        for _ in 0..=MAX_HELD_DELTAS {
            text.push('x');
            guard.push(&text, &tx).unwrap();
        }
        guard.finish(&text, &tx).unwrap();
        assert_eq!(drain(&rx).concat(), text);
    }

    #[test]
    fn held_state_is_bounded_and_cancelled_delivery_stops() {
        let (tx, rx) = mpsc::channel();
        let mut guard = Guard::default();
        let mut text = String::from("<tool_call>\n<function=write_file>");
        for _ in 0..MAX_HELD_DELTAS {
            guard.push(&text, &tx).unwrap();
            text.push('x');
        }
        assert!(matches!(
            guard.push(&text, &tx),
            Err(EngineError::InvalidOutput(_))
        ));
        assert!(drain(&rx).is_empty());
        drop(rx);
        let mut guard = Guard::default();
        assert!(matches!(guard.push("ok", &tx), Err(EngineError::Cancelled)));
    }
}
