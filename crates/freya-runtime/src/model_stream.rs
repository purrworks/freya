//! Stable transient stream labels and bounded payloads for model streaming.
//!
//! When a model call runs inside an active `Running` [`RunId`](crate::RunId),
//! the runtime drives purr-kit's [`Provider::generate_stream`] and forwards
//! each provider [`StreamEvent`] as one or more bounded
//! [`RunStreamChunk`](crate::RunStreamChunk) values on the run's transient
//! event stream. The final [`GenerateResponse`] is still assembled by
//! `Stream::result` and returned to Lua through the same
//! [`HostLlmResponse`](crate::HostLlmResponse) shape as a non-streaming call.
//! These chunks are transient live data: they are never appended to the
//! durable `eventlog/v1` service.
//!
//! The stream label vocabulary is closed by [`ModelStreamLabel`]. Payloads
//! cross the run event boundary only as bounded [`HostValue`](crate::HostValue)
//! data; no purr-kit `StreamEvent`, `GenerateResponse` or provider handle ever
//! reaches the Lua host seam:
//!
//! | Label       | Provider event                               | Payload                                                                                   |
//! | ----------- | -------------------------------------------- | ----------------------------------------------------------------------------------------- |
//! | `start`     | `StreamEvent::Start`                         | `HostValue::Map` with optional `request_id` and `response_id` strings                     |
//! | `text`      | `StreamEvent::Text`, `Part::Text`            | `HostValue::String` fragment                                                              |
//! | `reasoning` | `StreamEvent::Reasoning`, `Part::Reasoning`  | `HostValue::String` fragment                                                              |
//! | `tool_call` | `StreamEvent::ToolCall`, `Part::ToolCall`    | `HostValue::Map` with `args` fragment and `index`, plus optional `id` and `name` strings  |
//! | `part_end`  | `StreamEvent::PartEnd`                       | `HostValue::Integer` part index                                                           |
//! | `usage`     | `StreamEvent::Usage`                         | `HostValue::Map` with `input_tokens`, `output_tokens` and optional cache/reasoning tokens |
//! | `end`       | `StreamEvent::End`                           | `HostValue::String` stop reason (`stop`, `length`, `tool_calls`, `content_filter`, `error`) |
//!
//! Content fragments are split on UTF-8 scalar boundaries so every emitted
//! string fits `ValueLimits::max_string_bytes` without losing model text.
//! Small fixed metadata strings (request/response ids, tool id/name and the
//! stop reason) are clipped to the string bound, and map entries are included
//! in priority order only while `ValueLimits::max_items` allows them, so a
//! chunk payload always respects the runtime value limits. Binary media
//! `Chunk` bytes and non-text parts such as images, audio, video, files, data
//! and tool results are not forwarded through the transient run stream because
//! `run/v1` has no opaque asset or binary payload channel and the model
//! response returned to Lua carries only text and tool calls.
//!
//! ## Dispatch rules
//!
//! A call whose [`CallContext`](crate::CallContext) names no run, names a run
//! that is no longer active, or lacks the owning instance or plugin binding
//! uses the non-streaming `Provider::generate` path and emits no run chunks.
//! When an active run is targeted but `Provider::generate_stream` fails with
//! [`ErrorKind::Unsupported`](purr_kit::ErrorKind::Unsupported) before any
//! stream opens, the runtime falls back to `Provider::generate` and emits no
//! chunks, so providers that cannot stream keep working without duplicate or
//! missing output. A non-`Unsupported` start error, a mid-stream event error
//! or a `Stream::result` error is reported through the same structured
//! provider failure path as a non-streaming call and is never used as a
//! fallback trigger.
//!
//! Cancellation of the caller context, the run or the owning app instance
//! stops forwarding chunks promptly, closes the provider stream and returns a
//! structured cancellation error. A chunk that races with run termination is
//! rejected or ignored by the run event publication path, which never appends
//! after `Cancelling` or the terminal state. Chunk publication never blocks
//! model generation: a lagging subscriber receives an explicit lag outcome
//! from its own cursor while the publisher only appends to the bounded ring.

use std::collections::BTreeMap;
use std::fmt;

use freya_lua_host::{HostValue, ValueLimits};
use purr_kit::inference::{FinishReason, StreamEvent};
use purr_kit::message::Part;

use crate::run_protocol::RunStreamChunk;

/// The closed vocabulary of model streaming chunk labels.
///
/// The spelling returned by [`ModelStreamLabel::as_str`] is the stable
/// `RunStreamChunk::stream` label emitted by runtime model streaming. These
/// labels identify transient run event chunks only; model text and tool calls
/// remain app-visible through the final `freya.llm.generate` response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelStreamLabel {
    /// The provider opened the stream with optional request and response ids.
    Start,
    /// A fragment of visible assistant text.
    Text,
    /// A fragment of model reasoning text.
    Reasoning,
    /// A fragment of a tool call's id, name or serialized arguments.
    ToolCall,
    /// One content part was closed by the provider.
    PartEnd,
    /// Interim or final token accounting reported by the provider.
    Usage,
    /// The provider reported why generation stopped.
    End,
}

impl ModelStreamLabel {
    /// Returns the stable lowercase stream label spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Text => "text",
            Self::Reasoning => "reasoning",
            Self::ToolCall => "tool_call",
            Self::PartEnd => "part_end",
            Self::Usage => "usage",
            Self::End => "end",
        }
    }
}

impl fmt::Display for ModelStreamLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Returns the stable lower-case spelling of one purr-kit stop reason.
pub(crate) fn finish_name(finish: FinishReason) -> &'static str {
    match finish {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Error => "error",
    }
}

/// Converts one provider stream event into bounded transient run chunks.
///
/// The returned chunks preserve provider event order. Content fragments may
/// produce several chunks when a string exceeds the configured runtime string
/// bound; events that carry only binary media or non-response parts produce no
/// chunks.
pub(crate) fn stream_event_chunks(
    event: &StreamEvent,
    limits: &ValueLimits,
) -> Vec<RunStreamChunk> {
    let mut chunks = Vec::new();
    match event {
        StreamEvent::Start {
            request_id,
            response_id,
        } => {
            let mut payload = BTreeMap::new();
            if let Some(request_id) = request_id {
                insert_clipped_text(&mut payload, "request_id", request_id, limits);
            }
            if let Some(response_id) = response_id {
                insert_clipped_text(&mut payload, "response_id", response_id, limits);
            }
            push_chunk(
                &mut chunks,
                ModelStreamLabel::Start,
                HostValue::Map(payload),
            );
        }
        StreamEvent::Text { text, .. } => {
            push_text_chunks(&mut chunks, ModelStreamLabel::Text, text, limits);
        }
        StreamEvent::Reasoning { text, .. } => {
            push_text_chunks(&mut chunks, ModelStreamLabel::Reasoning, text, limits);
        }
        StreamEvent::ToolCall {
            index,
            id,
            name,
            args,
        } => {
            push_tool_call_chunks(
                &mut chunks,
                *index,
                id.as_deref(),
                name.as_deref(),
                args,
                limits,
            );
        }
        StreamEvent::Part { index, part } => match part {
            Part::Text { text } => {
                push_text_chunks(&mut chunks, ModelStreamLabel::Text, text, limits);
            }
            Part::Reasoning { text, .. } => {
                push_text_chunks(&mut chunks, ModelStreamLabel::Reasoning, text, limits);
            }
            Part::ToolCall { call } => {
                push_tool_call_chunks(
                    &mut chunks,
                    *index,
                    Some(call.id.as_str()),
                    Some(call.name.as_str()),
                    call.arguments.raw(),
                    limits,
                );
            }
            _ => {}
        },
        StreamEvent::Chunk { .. } => {}
        StreamEvent::PartEnd { index } => push_chunk(
            &mut chunks,
            ModelStreamLabel::PartEnd,
            HostValue::Integer(i64::from(*index)),
        ),
        StreamEvent::Usage { usage } => {
            let mut payload = BTreeMap::new();
            insert_u64(&mut payload, "input_tokens", usage.input_tokens, limits);
            insert_u64(&mut payload, "output_tokens", usage.output_tokens, limits);
            if let Some(value) = usage.input.cache_read_tokens {
                insert_u64(&mut payload, "cache_read_tokens", value, limits);
            }
            if let Some(value) = usage.input.cache_write_tokens {
                insert_u64(&mut payload, "cache_write_tokens", value, limits);
            }
            if let Some(value) = usage.input.uncached_tokens {
                insert_u64(&mut payload, "uncached_tokens", value, limits);
            }
            if let Some(value) = usage.details.output.reasoning_tokens {
                insert_u64(&mut payload, "reasoning_tokens", value, limits);
            }
            push_chunk(
                &mut chunks,
                ModelStreamLabel::Usage,
                HostValue::Map(payload),
            );
        }
        StreamEvent::End { finish } => {
            let finish =
                clip_text(finish_name(*finish), limits.max_string_bytes).unwrap_or_default();
            push_chunk(
                &mut chunks,
                ModelStreamLabel::End,
                HostValue::String(finish),
            );
        }
    }
    chunks
}

fn push_text_chunks(
    chunks: &mut Vec<RunStreamChunk>,
    label: ModelStreamLabel,
    text: &str,
    limits: &ValueLimits,
) {
    for fragment in split_text(text, limits.max_string_bytes) {
        push_chunk(chunks, label, HostValue::String(fragment));
    }
}

fn push_tool_call_chunks(
    chunks: &mut Vec<RunStreamChunk>,
    index: u32,
    id: Option<&str>,
    name: Option<&str>,
    args: &str,
    limits: &ValueLimits,
) {
    let id = id.and_then(|value| clip_text(value, limits.max_string_bytes));
    let name = name.and_then(|value| clip_text(value, limits.max_string_bytes));
    for fragment in split_text(args, limits.max_string_bytes) {
        let mut payload = BTreeMap::new();
        insert_bounded(&mut payload, "args", HostValue::String(fragment), limits);
        insert_bounded(
            &mut payload,
            "index",
            HostValue::Integer(i64::from(index)),
            limits,
        );
        if let Some(id) = &id {
            insert_bounded(&mut payload, "id", HostValue::String(id.clone()), limits);
        }
        if let Some(name) = &name {
            insert_bounded(
                &mut payload,
                "name",
                HostValue::String(name.clone()),
                limits,
            );
        }
        push_chunk(chunks, ModelStreamLabel::ToolCall, HostValue::Map(payload));
    }
}

fn push_chunk(chunks: &mut Vec<RunStreamChunk>, label: ModelStreamLabel, payload: HostValue) {
    if let Ok(chunk) = RunStreamChunk::new(label.as_str(), payload) {
        chunks.push(chunk);
    }
}

fn insert_clipped_text(
    map: &mut BTreeMap<String, HostValue>,
    key: &str,
    value: &str,
    limits: &ValueLimits,
) {
    if let Some(value) = clip_text(value, limits.max_string_bytes) {
        insert_bounded(map, key, HostValue::String(value), limits);
    }
}

fn insert_u64(map: &mut BTreeMap<String, HostValue>, key: &str, value: u64, limits: &ValueLimits) {
    if let Ok(value) = i64::try_from(value) {
        insert_bounded(map, key, HostValue::Integer(value), limits);
    }
}

fn insert_bounded(
    map: &mut BTreeMap<String, HostValue>,
    key: &str,
    value: HostValue,
    limits: &ValueLimits,
) {
    if map.len() >= limits.max_items || key.len() > limits.max_string_bytes {
        return;
    }
    let _previous = map.insert(key.to_owned(), value);
}

/// Splits `text` into UTF-8 fragments no longer than `max_bytes`.
///
/// An empty input still yields one empty fragment so the provider event is
/// represented in order. A single scalar larger than `max_bytes` cannot be
/// represented without violating the bound and is skipped; configured runtime
/// string limits are far above the four-byte UTF-8 maximum in practice.
fn split_text(text: &str, max_bytes: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut fragments = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if character.len_utf8() > max_bytes {
            continue;
        }
        if current.len() + character.len_utf8() > max_bytes {
            fragments.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        fragments.push(current);
    }
    if fragments.is_empty() {
        fragments.push(String::new());
    }
    fragments
}

/// Returns the longest UTF-8 prefix of `text` no longer than `max_bytes`.
///
/// Returns `None` when non-empty `text` starts with a scalar larger than the
/// bound and therefore has no representable non-empty prefix.
fn clip_text(text: &str, max_bytes: usize) -> Option<String> {
    if text.len() <= max_bytes {
        return Some(text.to_owned());
    }
    let mut end = 0;
    for (index, character) in text.char_indices() {
        let next = index + character.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    if end == 0 {
        None
    } else {
        Some(text[..end].to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_kit::inference::{InputTokenUsage, OutputTokenUsage, Usage};

    fn test_limits() -> ValueLimits {
        ValueLimits::new(2, 8, 8)
    }

    fn chunk_text(chunk: &RunStreamChunk) -> &str {
        match chunk.payload() {
            HostValue::String(text) => text,
            other => panic!("expected a string payload, got {other:?}"),
        }
    }

    #[test]
    fn model_stream_labels_have_a_closed_stable_spelling() {
        let labels = [
            (ModelStreamLabel::Start, "start"),
            (ModelStreamLabel::Text, "text"),
            (ModelStreamLabel::Reasoning, "reasoning"),
            (ModelStreamLabel::ToolCall, "tool_call"),
            (ModelStreamLabel::PartEnd, "part_end"),
            (ModelStreamLabel::Usage, "usage"),
            (ModelStreamLabel::End, "end"),
        ];
        for (label, spelling) in labels {
            assert_eq!(label.as_str(), spelling);
            assert_eq!(label.to_string(), spelling);
            assert!(spelling.len() <= RunStreamChunk::MAX_STREAM_LABEL_BYTES);
        }
    }

    #[test]
    fn text_and_reasoning_split_on_utf8_boundaries_without_losing_content() {
        let limits = ValueLimits::new(2, 8, 4);
        let text = "abécd";
        let chunks = stream_event_chunks(
            &StreamEvent::Text {
                index: 0,
                text: text.to_owned(),
            },
            &limits,
        );
        let fragments: Vec<&str> = chunks.iter().map(chunk_text).collect();
        assert_eq!(fragments, vec!["abé", "cd"]);
        assert!(fragments.iter().all(|fragment| fragment.len() <= 4));
        assert_eq!(fragments.concat(), text);

        let chunks = stream_event_chunks(
            &StreamEvent::Reasoning {
                index: 1,
                text: "思考内容".to_owned(),
                signature: None,
                id: None,
                source: None,
            },
            &limits,
        );
        let fragments: Vec<&str> = chunks.iter().map(chunk_text).collect();
        assert_eq!(fragments, vec!["思", "考", "内", "容"]);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.stream() == ModelStreamLabel::Reasoning.as_str()));
    }

    #[test]
    fn tool_call_chunks_clip_metadata_and_bound_map_entries() {
        let limits = ValueLimits::new(2, 3, 4);
        let chunks = stream_event_chunks(
            &StreamEvent::ToolCall {
                index: 7,
                id: Some("call-identifier".to_owned()),
                name: Some("search".to_owned()),
                args: "{\"query\":\"rust\"}".to_owned(),
            },
            &limits,
        );
        assert!(chunks.len() > 1, "long arguments must be split");
        let mut reassembled = String::new();
        for chunk in &chunks {
            assert_eq!(chunk.stream(), ModelStreamLabel::ToolCall.as_str());
            let payload = match chunk.payload() {
                HostValue::Map(payload) => payload,
                other => panic!("expected a map payload, got {other:?}"),
            };
            assert!(payload.len() <= 3);
            for (key, value) in payload {
                assert!(key.len() <= 4);
                if let HostValue::String(text) = value {
                    assert!(text.len() <= 4);
                }
            }
            let args = match payload.get("args") {
                Some(HostValue::String(args)) => args,
                other => panic!("expected an args string, got {other:?}"),
            };
            reassembled.push_str(args);
        }
        assert_eq!(reassembled, "{\"query\":\"rust\"}");
    }

    #[test]
    fn usage_start_and_end_payloads_stay_inside_value_limits() {
        let limits = ValueLimits::new(1, 3, 5);
        let start = stream_event_chunks(
            &StreamEvent::Start {
                request_id: Some("request-long".to_owned()),
                response_id: Some("response-long".to_owned()),
            },
            &limits,
        );
        assert_eq!(start.len(), 1);
        assert_eq!(start[0].stream(), "start");
        match start[0].payload() {
            HostValue::Map(payload) => {
                assert!(payload.len() <= 3);
                for (key, value) in payload {
                    assert!(key.len() <= 5);
                    if let HostValue::String(text) = value {
                        assert!(text.len() <= 5);
                    }
                }
            }
            other => panic!("expected a map payload, got {other:?}"),
        }

        let usage = stream_event_chunks(
            &StreamEvent::Usage {
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 20,
                    input: InputTokenUsage {
                        cache_read_tokens: Some(30),
                        cache_write_tokens: Some(40),
                        uncached_tokens: Some(50),
                    },
                    details: purr_kit::inference::Details {
                        output: OutputTokenUsage {
                            reasoning_tokens: Some(60),
                            ..OutputTokenUsage::default()
                        },
                        ..purr_kit::inference::Details::default()
                    },
                    ..Usage::default()
                },
            },
            &ValueLimits::new(2, 2, 16),
        );
        assert_eq!(usage.len(), 1);
        match usage[0].payload() {
            HostValue::Map(payload) => {
                assert_eq!(payload.len(), 2);
                assert_eq!(payload.get("input_tokens"), Some(&HostValue::Integer(10)));
                assert_eq!(payload.get("output_tokens"), Some(&HostValue::Integer(20)));
            }
            other => panic!("expected a map payload, got {other:?}"),
        }

        let end = stream_event_chunks(
            &StreamEvent::End {
                finish: FinishReason::ContentFilter,
            },
            &ValueLimits::new(1, 1, 4),
        );
        assert_eq!(end.len(), 1);
        assert_eq!(end[0].stream(), "end");
        assert!(chunk_text(&end[0]).len() <= 4);
    }

    #[test]
    fn whole_parts_are_forwarded_as_their_content_labels() {
        let limits = test_limits();
        let text = stream_event_chunks(
            &StreamEvent::Part {
                index: 0,
                part: Part::Text {
                    text: "hello".to_owned(),
                },
            },
            &limits,
        );
        assert_eq!(text.len(), 1);
        assert_eq!(text[0].stream(), "text");
        assert_eq!(chunk_text(&text[0]), "hello");

        let reasoning = stream_event_chunks(
            &StreamEvent::Part {
                index: 1,
                part: Part::Reasoning {
                    text: "why".to_owned(),
                    signature: None,
                    id: None,
                    source: None,
                },
            },
            &limits,
        );
        assert_eq!(reasoning.len(), 1);
        assert_eq!(reasoning[0].stream(), "reasoning");
        assert_eq!(chunk_text(&reasoning[0]), "why");
    }

    #[test]
    fn binary_media_events_are_not_forwarded_into_run_chunks() {
        let chunks = stream_event_chunks(
            &StreamEvent::Chunk {
                index: 0,
                bytes: vec![1, 2, 3],
                template: None,
            },
            &test_limits(),
        );
        assert!(chunks.is_empty());
    }
}
