use std::collections::{HashMap, HashSet};

use crate::anthropic::types::{
    build_message_start_response, ContentDelta, InputJsonDelta, MessageDeltaBody,
    MessageDeltaUsage, ResponseContentBlock, StreamEvent, TextDelta,
};
use crate::copilot::types::{ChatCompletionChunk, StreamingToolCall};
use crate::token_counter;

/// Tracks the kind of content block currently being generated.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ContentBlockType {
    Text,
    ToolUse,
}

/// Tracks state during incremental translation of OpenAI streaming
/// responses to Anthropic format.
///
/// The state machine processes [`ChatCompletionChunk`]s one at a time via
/// [`process_chunk`](Self::process_chunk) and emits the corresponding
/// Anthropic [`StreamEvent`]s. After the upstream stream ends, call
/// [`finalize`](Self::finalize) to close any open content blocks and emit
/// the terminal `message_stop` event.
///
/// **Tool-use buffering**: Events for tool_use blocks are buffered rather
/// than emitted immediately. When a tool call completes normally (another
/// tool starts, or `finish_reason` is `"tool_calls"`/`"stop"`), the buffer
/// is flushed. If `finish_reason` is `"length"` while a tool call is open,
/// the buffer is discarded and a text block
/// `[Tool call to "X" was truncated due to output token limit]` is emitted
/// in its place, followed by `stop_reason: max_tokens`. This prevents
/// Claude Code from executing incomplete tool calls and ensures the
/// max_tokens escalation path fires.
pub struct StreamingState {
    /// Message ID from the first chunk.
    message_id: Option<String>,
    /// Model name from the first chunk.
    model: Option<String>,
    /// Current content block type being generated.
    current_block_type: Option<ContentBlockType>,
    /// Current content block index.
    current_block_index: u32,
    /// Tool call IDs by tool-call index.
    tool_call_ids: HashMap<u32, String>,
    /// Tool call names by tool-call index.
    tool_call_names: HashMap<u32, String>,
    /// Mapping from truncated (OpenAI-safe) tool names back to original
    /// Anthropic tool names. Populated by the translator when names exceed
    /// the 64-character OpenAI limit.
    name_mapping: HashMap<String, String>,
    /// Whether we've emitted the `message_start` event.
    message_started: bool,
    /// Whether the current content block is open.
    block_open: bool,
    /// Anthropic stop reason recorded by `handle_finish()`. The
    /// `message_delta` carrying it is emitted by `finalize()`, after any
    /// trailing usage-only chunks have been seen.
    stop_reason: Option<String>,
    /// Events buffered during an open tool_use block. Flushed when the
    /// block completes normally; discarded if truncated by `finish_reason`
    /// `"length"`.
    tool_use_buffer: Vec<StreamEvent>,
    /// The OpenAI tool-call index of the tool currently being streamed.
    /// Used to record which tool was truncated.
    current_openai_tool_index: Option<u32>,
    /// OpenAI tool-call indices whose tool_use blocks were discarded due
    /// to output-length truncation. Exposed to the handler so the
    /// conversation logger can exclude them.
    truncated_openai_tool_indices: HashSet<u32>,

    /// Pre-computed input token count from the Anthropic request.
    /// Injected into the `message_start` event.
    input_tokens: u32,

    /// Accumulated output text for token counting at stream end.
    output_text: String,

    /// Accumulated tool call argument JSON for token counting at stream end.
    output_tool_json: String,

    /// Offset in `output_tool_json` where the current tool's arguments begin,
    /// so a truncated tool can be discarded without losing earlier ones.
    current_tool_json_start: usize,

    /// Real input token count from the upstream API (if provided).
    upstream_input_tokens: Option<u32>,

    /// Real output token count from the upstream API (if provided).
    upstream_output_tokens: Option<u32>,

    /// Model name used in `message_start` when no upstream chunk provides one.
    fallback_model: Option<String>,
}

impl StreamingState {
    /// Create a new streaming state with an optional name mapping for
    /// truncated tool names and a pre-computed input token count.
    ///
    /// The `name_mapping` maps *truncated* names (as sent to the OpenAI API)
    /// back to the *original* Anthropic tool names. Pass an empty map when
    /// no truncation occurred.
    ///
    /// `input_tokens` is the tiktoken-estimated input token count for the
    /// original Anthropic request, emitted in the `message_start` event.
    pub fn new(name_mapping: HashMap<String, String>, input_tokens: u32) -> Self {
        Self {
            message_id: None,
            model: None,
            current_block_type: None,
            current_block_index: 0,
            tool_call_ids: HashMap::new(),
            tool_call_names: HashMap::new(),
            name_mapping,
            message_started: false,
            block_open: false,
            stop_reason: None,
            fallback_model: None,
            tool_use_buffer: Vec::new(),
            current_openai_tool_index: None,
            truncated_openai_tool_indices: HashSet::new(),
            input_tokens,
            output_text: String::new(),
            output_tool_json: String::new(),
            current_tool_json_start: 0,
            upstream_input_tokens: None,
            upstream_output_tokens: None,
        }
    }

    /// Set the model reported in `message_start` if the upstream never
    /// provides one (e.g. an empty stream).
    pub fn with_fallback_model(mut self, model: impl Into<String>) -> Self {
        self.fallback_model = Some(model.into());
        self
    }

    /// Process an OpenAI streaming chunk and return zero or more Anthropic
    /// events.
    ///
    /// The first chunk triggers a `message_start` event. Subsequent chunks
    /// produce `content_block_start`, `content_block_delta`, and
    /// `content_block_stop` events as content arrives. A chunk with a
    /// `finish_reason` closes open blocks and records the stop reason; the
    /// `message_delta` itself is emitted by [`finalize`](Self::finalize).
    pub fn process_chunk(&mut self, chunk: &ChatCompletionChunk) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        // Extract message info from the first chunk.
        if self.message_id.is_none() && !chunk.id.is_empty() {
            self.message_id = Some(chunk.id.clone());
        }
        if self.model.is_none() && !chunk.model.is_empty() {
            self.model = Some(chunk.model.clone());
        }

        // Emit message_start on the very first call.
        if !self.message_started {
            events.push(self.build_message_start());
            self.message_started = true;
        }

        for choice in &chunk.choices {
            // Handle text content deltas.
            if let Some(text) = &choice.delta.content {
                if !text.is_empty() {
                    events.extend(self.handle_text_delta(text));
                }
            }

            // Handle streaming tool call deltas.
            if let Some(tool_calls) = &choice.delta.tool_calls {
                for tc in tool_calls {
                    events.extend(self.handle_tool_call_delta(tc));
                }
            }

            // Handle finish_reason transitions.
            if let Some(reason) = &choice.finish_reason {
                events.extend(self.handle_finish(reason));
            }
        }

        // Capture upstream usage if the chunk carries it (most providers
        // omit this, but when present it takes precedence over local estimates).
        if let Some(upstream_usage) = &chunk.usage {
            self.upstream_input_tokens = Some(upstream_usage.prompt_tokens);
            self.upstream_output_tokens = Some(upstream_usage.completion_tokens);
        }

        events
    }

    /// Finalize the stream and return closing events.
    ///
    /// Closes any open content block, emits `message_delta` with the
    /// recorded stop reason (`end_turn` if no `finish_reason` was seen) and
    /// usage, and emits the terminal `message_stop`. Emitting the delta here
    /// rather than on `finish_reason` lets usage sent in a trailing chunk
    /// (OpenAI `include_usage` pattern) override the local estimate.
    ///
    /// Must be called exactly once after the upstream chunk stream ends.
    /// If no chunks were processed, a synthetic `message_start` is emitted
    /// first so the client always receives a well-formed message.
    pub fn finalize(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        if !self.message_started {
            events.push(self.build_message_start());
            self.message_started = true;
        }

        // Flush any buffered tool_use events (stream ended without explicit
        // finish — treat the tool as complete, preserving existing behavior).
        events.extend(self.flush_tool_use_buffer());

        // Close any open content block.
        if self.block_open {
            events.push(StreamEvent::ContentBlockStop {
                index: self.current_block_index,
            });
            self.block_open = false;
        }

        // The Anthropic protocol mandates message_delta before message_stop.
        // Without a finish_reason (dropped/truncated upstream) use end_turn.
        let stop_reason = self
            .stop_reason
            .take()
            .unwrap_or_else(|| "end_turn".to_string());
        events.push(StreamEvent::MessageDelta {
            delta: MessageDeltaBody {
                stop_reason: Some(stop_reason),
                stop_sequence: None,
            },
            usage: MessageDeltaUsage {
                output_tokens: self.compute_output_tokens(),
            },
        });

        // Terminal event.
        events.push(StreamEvent::MessageStop {});

        events
    }

    /// Returns the set of OpenAI tool-call indices that were truncated
    /// by `finish_reason: "length"`. The handler uses this to exclude
    /// incomplete tool calls from conversation logging.
    pub fn truncated_openai_tool_indices(&self) -> &HashSet<u32> {
        &self.truncated_openai_tool_indices
    }

    // ------------------------------------------------------------------
    // Internal helpers
    // ------------------------------------------------------------------

    /// Translate a text delta into the appropriate Anthropic events.
    ///
    /// If the current block type is not `Text`, first closes the previous
    /// block (if any) and opens a new text block. When transitioning from
    /// a tool_use block, the tool_use buffer is flushed first (the tool
    /// completed cleanly before text started).
    fn handle_text_delta(&mut self, text: &str) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        // Transition to a text block if we're not already in one.
        if self.current_block_type != Some(ContentBlockType::Text) {
            // Flush buffered tool_use events — the tool completed cleanly
            // because the model moved on to producing text.
            events.extend(self.flush_tool_use_buffer());

            // Close previous block if open.
            if self.block_open {
                events.push(StreamEvent::ContentBlockStop {
                    index: self.current_block_index,
                });
                self.current_block_index += 1;
            }

            // Start new text block.
            events.push(StreamEvent::ContentBlockStart {
                index: self.current_block_index,
                content_block: ResponseContentBlock::text(String::new()),
            });
            self.current_block_type = Some(ContentBlockType::Text);
            self.block_open = true;
        }

        // Accumulate for output token counting.
        self.output_text.push_str(text);

        // Emit the text delta.
        events.push(StreamEvent::ContentBlockDelta {
            index: self.current_block_index,
            delta: ContentDelta::Text(TextDelta {
                delta_type: "text_delta".to_string(),
                text: text.to_string(),
            }),
        });

        events
    }

    /// Translate a streaming tool call delta into Anthropic events.
    ///
    /// A new tool call (identified by the presence of a function name)
    /// closes the previous block and opens a new `tool_use` block. Argument
    /// fragments are emitted as `input_json_delta` events.
    ///
    /// All tool_use events are **buffered** rather than returned directly.
    /// When a new tool call starts, the buffer for the previous (now
    /// complete) tool is flushed. The buffer is discarded if the stream
    /// ends with `finish_reason: "length"` (truncated tool call).
    fn handle_tool_call_delta(&mut self, tc: &StreamingToolCall) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let idx = tc.index;

        // A tool call delta with a function name signals a new call.
        let is_new_call = tc.function.as_ref().and_then(|f| f.name.as_ref()).is_some();

        if is_new_call {
            // A new tool call starting means the *previous* tool call
            // (if any) is complete. Flush the buffer for it.
            events.extend(self.flush_tool_use_buffer());

            // Close previous block if open.
            if self.block_open {
                // This ContentBlockStop goes into the returned events
                // (not the buffer) because it closes the *previous* block.
                events.push(StreamEvent::ContentBlockStop {
                    index: self.current_block_index,
                });
                self.current_block_index += 1;
            }

            // Store tool call metadata.
            if let Some(id) = &tc.id {
                self.tool_call_ids.insert(idx, id.clone());
            }
            if let Some(func) = &tc.function {
                if let Some(name) = &func.name {
                    // Restore original name if it was truncated for the
                    // OpenAI 64-char limit.
                    let original_name = self
                        .name_mapping
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| name.clone());
                    self.tool_call_names.insert(idx, original_name);
                }
            }

            // Build tool_use content block — buffer it.
            let id = self
                .tool_call_ids
                .get(&idx)
                .cloned()
                .unwrap_or_else(|| format!("call_{}", idx));
            let name = self.tool_call_names.get(&idx).cloned().unwrap_or_default();

            self.tool_use_buffer.push(StreamEvent::ContentBlockStart {
                index: self.current_block_index,
                content_block: ResponseContentBlock::ToolUse {
                    block_type: "tool_use".to_string(),
                    id,
                    name,
                    input: serde_json::Value::Object(serde_json::Map::new()),
                },
            });
            self.current_block_type = Some(ContentBlockType::ToolUse);
            self.block_open = true;
            self.current_openai_tool_index = Some(idx);
            self.current_tool_json_start = self.output_tool_json.len();
        }

        // Buffer input_json_delta for argument fragments and accumulate
        // for output token counting.
        if let Some(func) = &tc.function {
            if let Some(args) = &func.arguments {
                if !args.is_empty() {
                    self.output_tool_json.push_str(args);
                    self.tool_use_buffer.push(StreamEvent::ContentBlockDelta {
                        index: self.current_block_index,
                        delta: ContentDelta::InputJson(InputJsonDelta {
                            delta_type: "input_json_delta".to_string(),
                            partial_json: args.clone(),
                        }),
                    });
                }
            }
        }

        events
    }

    /// Handle a finish_reason transition.
    ///
    /// When the finish reason is `"length"` and the current block is a
    /// tool_use, the buffered tool_use events are **discarded** (the tool
    /// call was truncated by the output token limit). A text content block
    /// with a truncation notice is emitted in place of the incomplete
    /// tool_use, followed by `stop_reason: "max_tokens"` so Claude Code's
    /// escalation/recovery path fires.
    ///
    /// For all other finish reasons (`"tool_calls"`, `"stop"`, etc.), the
    /// buffer is flushed first (tool completed normally), then the block is
    /// closed and the mapped stop reason is emitted.
    fn handle_finish(&mut self, reason: &str) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        if reason == "length" && self.current_block_type == Some(ContentBlockType::ToolUse) {
            // Retrieve the tool name before clearing the buffer (for the notice).
            let tool_name = self
                .current_openai_tool_index
                .and_then(|idx| self.tool_call_names.get(&idx))
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());

            // Truncated tool call — discard the buffered events.
            tracing::warn!(
                block_index = self.current_block_index,
                openai_tool_index = ?self.current_openai_tool_index,
                tool_name = %tool_name,
                "Dropping truncated tool_use block (finish_reason=\"length\")"
            );
            self.tool_use_buffer.clear();
            if let Some(oi_idx) = self.current_openai_tool_index {
                self.truncated_openai_tool_indices.insert(oi_idx);
            }
            // The block was never emitted to the consumer, so from its
            // perspective nothing to close. Reset block state.
            self.block_open = false;
            self.current_block_type = None;

            // Discard accumulated tool JSON — the tool call was incomplete
            // and should not contribute to output token count.
            self.output_tool_json.truncate(self.current_tool_json_start);

            // Emit a text block explaining the truncation so Claude Code
            // sees a text-only response and can fire max_tokens escalation.
            let notice = format!(
                "[Tool call to \"{}\" was truncated due to output token limit]",
                tool_name
            );

            // Accumulate the notice text for output token counting.
            self.output_text.push_str(&notice);

            events.push(StreamEvent::ContentBlockStart {
                index: self.current_block_index,
                content_block: ResponseContentBlock::text(String::new()),
            });
            events.push(StreamEvent::ContentBlockDelta {
                index: self.current_block_index,
                delta: ContentDelta::Text(TextDelta {
                    delta_type: "text_delta".to_string(),
                    text: notice,
                }),
            });
            events.push(StreamEvent::ContentBlockStop {
                index: self.current_block_index,
            });
            self.current_block_index += 1;
        } else {
            // Normal completion — flush any buffered tool_use events.
            events.extend(self.flush_tool_use_buffer());

            // Close any open content block.
            if self.block_open {
                events.push(StreamEvent::ContentBlockStop {
                    index: self.current_block_index,
                });
                self.block_open = false;
            }
        }

        // Map OpenAI finish_reason → Anthropic stop_reason.
        if reason == "content_filter" {
            tracing::warn!("Upstream content filter blocked the response; reporting stop_reason=refusal");
        }
        self.stop_reason = crate::anthropic::types::map_stop_reason(Some(reason));

        events
    }

    /// Drain the tool_use buffer and return its contents.
    fn flush_tool_use_buffer(&mut self) -> Vec<StreamEvent> {
        if self.tool_use_buffer.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut self.tool_use_buffer)
    }

    /// Build the `message_start` event using the stored message ID, model,
    /// and real input token count.
    fn build_message_start(&self) -> StreamEvent {
        let synthetic_id;
        let id = match self.message_id.as_deref() {
            Some(id) => id,
            None => {
                synthetic_id = uuid::Uuid::new_v4().simple().to_string();
                &synthetic_id
            }
        };
        StreamEvent::MessageStart {
            message: build_message_start_response(
                id,
                self.model
                    .as_deref()
                    .or(self.fallback_model.as_deref())
                    .unwrap_or("unknown"),
                self.compute_input_tokens(),
            ),
        }
    }

    /// Compute the output token count for the response.
    ///
    /// Prefers the upstream API's reported `completion_tokens` when available.
    /// Falls back to a local tiktoken estimate of the accumulated output text
    /// and tool call argument JSON.
    fn compute_output_tokens(&self) -> u32 {
        if let Some(tokens) = self.upstream_output_tokens {
            return tokens;
        }
        token_counter::count_output_tokens(&self.output_text)
            + token_counter::count_output_tokens(&self.output_tool_json)
    }

    /// Compute the input token count for the response.
    ///
    /// Prefers the upstream API's reported `prompt_tokens` when available.
    /// Falls back to the pre-computed tiktoken estimate passed at construction.
    fn compute_input_tokens(&self) -> u32 {
        self.upstream_input_tokens.unwrap_or(self.input_tokens)
    }
}
