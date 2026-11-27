//! Agentic tool-calling loop.
//!
//! Replaces the single-shot "decide and act" pattern with a multi-step loop:
//! 1. Build context (system prompt + conversation + tool definitions)
//! 2. Call LLM with function-calling format
//! 3. If LLM returns tool calls, execute them
//! 4. Feed results back to LLM
//! 5. Loop until LLM returns final text or max iterations reached

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::generation_telemetry::{
    GenerationMetricSample, GenerationObserver, GenerationOutcome, ProviderToken,
    TokenNoveltyTracker,
};
use crate::http_client::build_llm_http_client;

use super::safety;
use super::{ToolCall, ToolContext, ToolDef, ToolOutput, ToolRegistry};

/// Configuration for the agentic loop
#[derive(Debug, Clone)]
pub struct AgenticConfig {
    /// Maximum iterations before stopping. `None` means unlimited.
    pub max_iterations: Option<usize>,
    /// LLM API URL
    pub api_url: String,
    /// LLM model name
    pub model: String,
    /// Optional API key
    pub api_key: Option<String>,
    /// Temperature for LLM calls
    pub temperature: f32,
    /// Max tokens per LLM response
    pub max_tokens: u32,
    /// Shared generation counter used to cancel in-flight loops.
    /// If current value differs from `start_generation`, loop exits early.
    pub cancel_generation: Option<Arc<AtomicU64>>,
    /// Generation snapshot captured at loop start.
    pub start_generation: u64,
    /// Observability lane for each model request made by this loop.
    pub generation_observer: Option<GenerationObserver>,
}

impl Default for AgenticConfig {
    fn default() -> Self {
        Self {
            max_iterations: Some(10),
            api_url: "http://localhost:11434/v1".to_string(),
            model: "llama3.2".to_string(),
            api_key: None,
            temperature: 0.7,
            max_tokens: 4096,
            cancel_generation: None,
            start_generation: 0,
            generation_observer: None,
        }
    }
}

/// A message in the conversation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<LlmToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Tool call as returned by the LLM (OpenAI format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: LlmFunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmFunctionCall {
    pub name: String,
    pub arguments: String, // JSON string
}

/// Why an agentic loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgenticTermination {
    /// The model produced a terminal response with no further tool calls.
    Completed,
    /// The operator advanced the cancellation generation.
    Cancelled,
    /// The configured tool-calling iteration budget was exhausted.
    IterationLimit,
    /// Repeated identical tool work was stopped, regardless of iteration budget.
    RepetitionLimit,
}

/// The outcome of running the agentic loop
#[derive(Debug, Clone)]
pub struct AgenticResult {
    /// Final text response from the LLM (if any)
    pub response: Option<String>,
    /// Extracted private reasoning blocks (from <think>/<thinking> tags)
    pub thinking_blocks: Vec<String>,
    /// All tool calls that were made during the loop
    pub tool_calls_made: Vec<ToolCallRecord>,
    /// Number of iterations used
    pub iterations: usize,
    /// The explicit reason the loop stopped.
    pub termination: AgenticTermination,
    /// Whether the loop hit the iteration limit
    ///
    /// Retained for compatibility; prefer matching on `termination`.
    pub hit_limit: bool,
}

/// Record of a tool call made during the loop
#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub output: ToolOutput,
}

/// Per-token-ish metrics emitted while streaming assistant text.
///
/// When the provider exposes true token logprobs we forward them directly.
/// Otherwise `text` is derived from a lightweight local tokenizer over the
/// streamed text deltas so the UI still gets a novelty trace.
pub type StreamingTokenMetric = GenerationMetricSample;

/// Incremental streaming update pushed to the caller.
#[derive(Debug, Clone)]
pub struct StreamingUpdate {
    pub content: String,
    pub done: bool,
    pub token_metrics: Vec<StreamingTokenMetric>,
}

fn approx_entropy_from_top_logprobs(value: Option<&serde_json::Value>) -> Option<f32> {
    let mut logprobs = Vec::new();
    for entry in value?.as_array()? {
        let Some(logprob) = entry.get("logprob").and_then(|item| item.as_f64()) else {
            continue;
        };
        logprobs.push(logprob as f32);
    }

    if logprobs.len() < 2 {
        return None;
    }

    let max_logprob = logprobs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut weights = Vec::with_capacity(logprobs.len());
    let mut normalizer = 0.0f32;
    for logprob in logprobs {
        let weight = (logprob - max_logprob).exp();
        normalizer += weight;
        weights.push(weight);
    }
    if normalizer <= 0.0 {
        return None;
    }

    let entropy = weights
        .into_iter()
        .map(|weight| {
            let probability = weight / normalizer;
            -probability * probability.ln()
        })
        .sum::<f32>();
    Some(entropy)
}

fn parse_logprob_tokens(choice: &serde_json::Value) -> Vec<ProviderToken> {
    choice
        .get("logprobs")
        .and_then(|logprobs| logprobs.get("content"))
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let text = item.get("token").and_then(|value| value.as_str())?.trim();
                    if text.is_empty() {
                        return None;
                    }
                    Some(ProviderToken {
                        text: text.to_string(),
                        logprob: item
                            .get("logprob")
                            .and_then(|value| value.as_f64())
                            .map(|value| value as f32),
                        entropy: approx_entropy_from_top_logprobs(item.get("top_logprobs")),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn logprob_request_unsupported(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    (lower.contains("logprobs") || lower.contains("top_logprobs"))
        && (lower.contains("unsupported")
            || lower.contains("not supported")
            || lower.contains("unknown")
            || lower.contains("invalid")
            || lower.contains("unexpected")
            || lower.contains("extra inputs"))
}

fn select_verified_response(message: Message) -> Result<Message> {
    let has_tool_calls = message
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    let visible = message
        .content
        .as_deref()
        .map(|text| split_visible_and_thinking(text).0)
        .unwrap_or_default();
    let has_visible_text = !visible.is_empty();
    if !has_tool_calls {
        if visible.eq_ignore_ascii_case("thinking:") {
            anyhow::bail!("The model returned only a thinking label, not an answer.");
        }
        let unparsed_tool_call = visible.starts_with("<tool_call>")
            || visible.starts_with("<function=")
            || (!visible.contains("```")
                && visible.contains("<tool_call>")
                && visible.contains("<function="));
        if unparsed_tool_call {
            anyhow::bail!("The provider returned an unparsed tool call instead of structured tool_calls. Check its tool-capable chat template.");
        }
    }
    if has_tool_calls || has_visible_text {
        return Ok(message);
    }

    anyhow::bail!(
        "LLM returned no visible text or tool calls in either streaming or non-streaming mode"
    )
}

fn emit_message_as_stream_update(callback: Option<&dyn Fn(&StreamingUpdate)>, message: &Message) {
    let Some(callback) = callback else {
        return;
    };
    let Some(content) = message
        .content
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    else {
        return;
    };
    let mut tracker = TokenNoveltyTracker::default();
    let mut token_metrics = tracker.ingest_text_fragment(content);
    token_metrics.extend(tracker.finish_pending());
    callback(&StreamingUpdate {
        content: content.to_string(),
        done: true,
        token_metrics,
    });
}

/// The agentic loop executor
pub struct AgenticLoop {
    config: AgenticConfig,
    registry: Arc<ToolRegistry>,
    client: reqwest::Client,
    logprobs_supported: AtomicBool,
}

/// Compare both intent and result: repeated reads that return changing data are
/// progress, while repeated errors/approval requests and identical writes are not.
/// JSON values canonicalize object key order, independent of provider call IDs.
fn repeated_tool_work(records: &[ToolCallRecord]) -> bool {
    let Some(latest) = records.last() else {
        return false;
    };
    let same = |a: &ToolCallRecord, b: &ToolCallRecord| {
        a.tool_name == b.tool_name
            && a.arguments == b.arguments
            && a.output.to_llm_string() == b.output.to_llm_string()
    };
    // Query echoes are not new evidence. Otherwise an empty memory store can
    // sustain hundreds of differently worded searches with unlimited turns.
    let empty_memory = |record: &ToolCallRecord| {
        record.tool_name == "search_memory"
            && matches!(&record.output,
            ToolOutput::Json(value) if value["status"] == "ok" && value["match_count"] == 0 && value["matches"].as_array().is_some_and(Vec::is_empty))
    };
    if records.len() >= 4 && records[records.len() - 4..].iter().all(empty_memory) {
        return true;
    }
    // Catch A/A/A and cycles such as A/B/A/B/A/B, but don't accumulate
    // unchanged checks across intervening meaningful work.
    (1..=8).any(|period| {
        let Some(start) = records.len().checked_sub(period * 3) else {
            return false;
        };
        let tail = &records[start..];
        same(latest, &tail[period - 1])
            && (period..tail.len()).all(|i| same(&tail[i], &tail[i % period]))
    })
}

impl AgenticLoop {
    pub fn new(config: AgenticConfig, registry: Arc<ToolRegistry>) -> Self {
        let client = build_llm_http_client(&config.api_url, &config.model);
        Self {
            config,
            registry,
            client,
            logprobs_supported: AtomicBool::new(true),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.config
            .cancel_generation
            .as_ref()
            .map(|generation| generation.load(Ordering::SeqCst) != self.config.start_generation)
            .unwrap_or(false)
    }

    fn cancelled_result(
        &self,
        iterations: usize,
        tool_calls_made: Vec<ToolCallRecord>,
    ) -> AgenticResult {
        AgenticResult {
            response: Some("Stopped current turn at operator request.".to_string()),
            thinking_blocks: Vec::new(),
            tool_calls_made,
            iterations,
            termination: AgenticTermination::Cancelled,
            hit_limit: false,
        }
    }

    fn cancelled_message(&self) -> Message {
        Message {
            role: "assistant".to_string(),
            content: Some("Stopped current turn at operator request.".to_string()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    /// Run the agentic loop with the given system prompt and user message.
    ///
    /// The loop will continue until the LLM produces a final text response
    /// (no tool calls) or the maximum iteration count is reached.
    pub async fn run(
        &self,
        system_prompt: &str,
        user_message: &str,
        tool_ctx: &ToolContext,
    ) -> Result<AgenticResult> {
        self.run_with_history_internal(system_prompt, vec![], user_message, tool_ctx, None, None)
            .await
    }

    /// Run the agentic loop with existing conversation history.
    pub async fn run_with_history(
        &self,
        system_prompt: &str,
        history: Vec<Message>,
        user_message: &str,
        tool_ctx: &ToolContext,
    ) -> Result<AgenticResult> {
        self.run_with_history_internal(system_prompt, history, user_message, tool_ctx, None, None)
            .await
    }

    /// Run the agentic loop with existing conversation history and text streaming callback.
    pub async fn run_with_history_streaming(
        &self,
        system_prompt: &str,
        history: Vec<Message>,
        user_message: &str,
        tool_ctx: &ToolContext,
        on_text_stream: &dyn Fn(&StreamingUpdate),
    ) -> Result<AgenticResult> {
        self.run_with_history_streaming_and_tool_events(
            system_prompt,
            history,
            user_message,
            tool_ctx,
            on_text_stream,
            None,
        )
        .await
    }

    /// Run the agentic loop with existing conversation history while streaming text and tool events.
    pub async fn run_with_history_streaming_and_tool_events(
        &self,
        system_prompt: &str,
        history: Vec<Message>,
        user_message: &str,
        tool_ctx: &ToolContext,
        on_text_stream: &dyn Fn(&StreamingUpdate),
        on_tool_event: Option<&dyn Fn(&ToolCallRecord)>,
    ) -> Result<AgenticResult> {
        self.run_with_history_internal(
            system_prompt,
            history,
            user_message,
            tool_ctx,
            Some(on_text_stream),
            on_tool_event,
        )
        .await
    }

    async fn run_with_history_internal(
        &self,
        system_prompt: &str,
        history: Vec<Message>,
        user_message: &str,
        tool_ctx: &ToolContext,
        on_text_stream: Option<&dyn Fn(&StreamingUpdate)>,
        on_tool_event: Option<&dyn Fn(&ToolCallRecord)>,
    ) -> Result<AgenticResult> {
        // Build initial messages
        let mut messages = vec![Message {
            role: "system".to_string(),
            content: Some(system_prompt.to_string()),
            tool_calls: None,
            tool_call_id: None,
        }];

        // Add history
        messages.extend(history);

        // Add current user message
        messages.push(Message {
            role: "user".to_string(),
            content: Some(user_message.to_string()),
            tool_calls: None,
            tool_call_id: None,
        });

        // Get tool definitions
        let tool_defs = self.registry.tool_definitions_for_context(tool_ctx).await;

        let mut tool_calls_made = Vec::new();
        let mut iterations = 0;
        let mut finalizing_handoff = false;
        let mut stopping_repetition = false;

        loop {
            if self.is_cancelled() {
                tracing::info!("Agentic loop cancelled by operator request");
                return Ok(self.cancelled_result(iterations, tool_calls_made));
            }
            iterations += 1;

            if let Some(max_iterations) = self.config.max_iterations {
                if iterations > max_iterations && !finalizing_handoff && !stopping_repetition {
                    tracing::warn!("Agentic loop hit iteration limit ({})", max_iterations);
                    return Ok(AgenticResult {
                        response: Some(format!(
                            "[Reached maximum of {} tool-calling iterations]",
                            max_iterations
                        )),
                        thinking_blocks: Vec::new(),
                        tool_calls_made,
                        iterations: iterations - 1,
                        termination: AgenticTermination::IterationLimit,
                        hit_limit: true,
                    });
                }
            }

            // Call LLM
            tracing::debug!("Agentic loop iteration {} — calling LLM", iterations);
            if let Some(callback) = on_text_stream {
                callback(&StreamingUpdate {
                    content: String::new(),
                    done: false,
                    token_metrics: Vec::new(),
                });
            }
            let finalizing = finalizing_handoff || stopping_repetition;
            let answer = self
                .call_llm_with_tools_enabled(&messages, &tool_defs, on_text_stream, !finalizing)
                .await;
            // Never retry a completed side effect because its final reply failed.
            let llm_response = match answer {
                Ok(message) => message,
                Err(error) if finalizing && !self.is_cancelled() => {
                    tracing::warn!("Final tool-free reply failed: {error:#}");
                    Message {
                        role: "assistant".into(),
                        content: Some(if stopping_repetition {
                            "I stopped because repeated tool calls produced no new evidence or progress. Please send a follow-up to continue."
                        } else {
                            "The session handoff was saved, but I couldn't generate the final reply. Please send a follow-up to continue."
                        }.into()),
                        tool_calls: None,
                        tool_call_id: None,
                    }
                }
                Err(error) => return Err(error.context("LLM call failed in agentic loop")),
            };
            // Streaming/non-streaming request helpers use a synthetic assistant
            // message to unwind promptly on cancellation. Re-check the generation
            // here so that message cannot be classified as normal completion.
            if self.is_cancelled() {
                tracing::info!("Agentic loop cancelled during LLM execution");
                return Ok(self.cancelled_result(iterations, tool_calls_made));
            }

            if finalizing {
                let ignored_tool_choice = llm_response
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty());
                let (visible, thinking_blocks) = llm_response
                    .content
                    .as_deref()
                    .map(split_visible_and_thinking)
                    .unwrap_or_default();
                return Ok(AgenticResult {
                    response: Some(if ignored_tool_choice || visible.is_empty() {
                        "I stopped repeated tool work. Please send a follow-up to continue.".into()
                    } else {
                        visible
                    }),
                    thinking_blocks,
                    tool_calls_made,
                    iterations,
                    termination: if stopping_repetition || ignored_tool_choice {
                        AgenticTermination::RepetitionLimit
                    } else {
                        AgenticTermination::Completed
                    },
                    hit_limit: false,
                });
            }

            // Check if LLM returned tool calls
            if let Some(ref tool_calls) = llm_response.tool_calls {
                if !tool_calls.is_empty() {
                    tracing::debug!("LLM requested {} tool call(s)", tool_calls.len());

                    // Add assistant message with tool calls to history
                    messages.push(llm_response.clone());

                    // Execute each tool call
                    for tc in tool_calls {
                        if self.is_cancelled() {
                            tracing::info!("Agentic loop cancelled before tool execution");
                            return Ok(self.cancelled_result(iterations, tool_calls_made));
                        }
                        let arguments: serde_json::Value = match serde_json::from_str(
                            &tc.function.arguments,
                        ) {
                            Ok(val) => val,
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to parse tool arguments for '{}' as JSON: {}",
                                    tc.function.name,
                                    e
                                );
                                let output = ToolOutput::Error(format!(
                                    "Invalid JSON arguments for tool '{}': {}. Provide a valid JSON object.",
                                    tc.function.name, e
                                ));
                                let record = ToolCallRecord {
                                    tool_name: tc.function.name.clone(),
                                    arguments: serde_json::Value::String(
                                        tc.function.arguments.clone(),
                                    ),
                                    output: output.clone(),
                                };
                                if let Some(callback) = on_tool_event {
                                    callback(&record);
                                }
                                tool_calls_made.push(record);
                                stopping_repetition |= repeated_tool_work(&tool_calls_made);
                                messages.push(Message {
                                    role: "tool".to_string(),
                                    content: Some(output.to_llm_string()),
                                    tool_calls: None,
                                    tool_call_id: Some(tc.id.clone()),
                                });
                                continue;
                            }
                        };

                        // A handoff is one write per pass, even if the provider
                        // returns duplicate calls in the same assistant message.
                        if stopping_repetition
                            || (tc.function.name == "write_session_handoff" && finalizing_handoff)
                        {
                            messages.push(Message {
                                role: "tool".into(),
                                content: Some(if stopping_repetition {
                                    "Repeated tool work stopped; remaining calls skipped. Reply to the operator now."
                                } else {
                                    "Handoff already saved; duplicate write skipped. Reply to the operator now."
                                }.into()),
                                tool_calls: None,
                                tool_call_id: Some(tc.id.clone()),
                            });
                            continue;
                        }

                        // Validate input
                        match safety::validate_input(&arguments) {
                            safety::SafetyVerdict::Block(reason) => {
                                let output = ToolOutput::Error(format!(
                                    "Input validation failed: {}",
                                    reason
                                ));
                                tool_calls_made.push(ToolCallRecord {
                                    tool_name: tc.function.name.clone(),
                                    arguments: arguments.clone(),
                                    output: output.clone(),
                                });
                                stopping_repetition |= repeated_tool_work(&tool_calls_made);
                                messages.push(Message {
                                    role: "tool".to_string(),
                                    content: Some(output.to_llm_string()),
                                    tool_calls: None,
                                    tool_call_id: Some(tc.id.clone()),
                                });
                                continue;
                            }
                            safety::SafetyVerdict::Warn(reason) => {
                                tracing::warn!(
                                    "Safety warning for {}: {}",
                                    tc.function.name,
                                    reason
                                );
                            }
                            safety::SafetyVerdict::Allow => {}
                        }

                        // Execute tool
                        let call = ToolCall {
                            name: tc.function.name.clone(),
                            arguments: arguments.clone(),
                        };

                        let result = self.registry.execute_call(&call, tool_ctx).await;

                        // Run output through safety pipeline (also redacting blocked outputs in event records)
                        let mut blocked_reason: Option<String> = None;
                        let safe_output = match &result.output {
                            ToolOutput::Text(text) => {
                                match safety::check_output(&tc.function.name, text) {
                                    Ok(sanitized) => sanitized,
                                    Err(reason) => {
                                        blocked_reason = Some(reason.clone());
                                        format!("[BLOCKED] {}", reason)
                                    }
                                }
                            }
                            ToolOutput::Json(val) => {
                                let text = serde_json::to_string_pretty(val)
                                    .unwrap_or_else(|_| val.to_string());
                                match safety::check_output(&tc.function.name, &text) {
                                    Ok(sanitized) => sanitized,
                                    Err(reason) => {
                                        blocked_reason = Some(reason.clone());
                                        format!("[BLOCKED] {}", reason)
                                    }
                                }
                            }
                            ToolOutput::Error(err) => match safety::detect_leaks(err) {
                                safety::SafetyVerdict::Block(reason) => {
                                    blocked_reason = Some(reason.clone());
                                    format!("[BLOCKED] {}", reason)
                                }
                                _ => result.output.to_llm_string(),
                            },
                            other => other.to_llm_string(),
                        };

                        let recorded_output = match blocked_reason {
                            Some(reason) => ToolOutput::Error(format!("[BLOCKED] {}", reason)),
                            None => result.output,
                        };
                        let record = ToolCallRecord {
                            tool_name: tc.function.name.clone(),
                            arguments,
                            output: recorded_output,
                        };
                        if let Some(callback) = on_tool_event {
                            callback(&record);
                        }
                        tool_calls_made.push(record);
                        finalizing_handoff |= tc.function.name == "write_session_handoff"
                            && tool_calls_made
                                .last()
                                .is_some_and(|record| record.output.is_success());
                        stopping_repetition |= repeated_tool_work(&tool_calls_made);

                        // Add tool result message
                        messages.push(Message {
                            role: "tool".to_string(),
                            content: Some(safe_output),
                            tool_calls: None,
                            tool_call_id: Some(tc.id.clone()),
                        });
                    }

                    // Continue loop — LLM will see tool results
                    if finalizing_handoff || stopping_repetition {
                        messages.push(Message {
                            role: "user".into(),
                            content: Some(if stopping_repetition {
                                "Repeated tool calls have produced no new evidence or progress. Tools are now disabled for this pass. Explain the obstacle briefly, answer what you can, and yield to the operator. Do not claim the task succeeded."
                            } else {
                                "The session handoff has been saved. Tools are now disabled for this pass. Give the operator your final reply and yield; do not continue autonomous work or write another handoff."
                            }.into()),
                            tool_calls: None,
                            tool_call_id: None,
                        });
                    }
                    continue;
                }
            }

            // No tool calls — LLM produced final text response
            let (response_text, thinking_blocks) = llm_response
                .content
                .as_deref()
                .map(split_visible_and_thinking)
                .map(|(visible, thinking)| (Some(visible), thinking))
                .unwrap_or_else(|| (None, Vec::new()));
            tracing::debug!("Agentic loop completed in {} iteration(s)", iterations);

            return Ok(AgenticResult {
                response: response_text,
                thinking_blocks,
                tool_calls_made,
                iterations,
                termination: AgenticTermination::Completed,
                hit_limit: false,
            });
        }
    }

    /// Call the LLM with the current messages and tool definitions.
    #[cfg(test)]
    async fn call_llm(
        &self,
        messages: &[Message],
        tool_defs: &[ToolDef],
        on_text_stream: Option<&dyn Fn(&StreamingUpdate)>,
    ) -> Result<Message> {
        self.call_llm_with_tools_enabled(messages, tool_defs, on_text_stream, true)
            .await
    }

    async fn call_llm_with_tools_enabled(
        &self,
        messages: &[Message],
        tool_defs: &[ToolDef],
        on_text_stream: Option<&dyn Fn(&StreamingUpdate)>,
        tools_enabled: bool,
    ) -> Result<Message> {
        if on_text_stream.is_some() {
            match self
                .call_llm_streaming(messages, tool_defs, on_text_stream, tools_enabled)
                .await
            {
                Ok(message) => {
                    let has_tool_calls =
                        message.tool_calls.as_ref().is_some_and(|tc| !tc.is_empty());
                    let has_visible_text = message
                        .content
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|text| !text.is_empty());
                    if has_tool_calls || has_visible_text {
                        return select_verified_response(message);
                    }

                    tracing::debug!(
                        "Streaming returned no visible text or tool calls; \
                         retrying non-streaming to recover the response"
                    );
                    let ns_message = self
                        .call_llm_non_streaming(messages, tool_defs, tools_enabled)
                        .await?;
                    let recovered = select_verified_response(ns_message)?;
                    emit_message_as_stream_update(on_text_stream, &recovered);
                    return Ok(recovered);
                }
                Err(e) => {
                    tracing::warn!(
                        "Streaming LLM call failed, falling back to non-streaming: {}",
                        e
                    );
                }
            }
        }

        let message = select_verified_response(
            self.call_llm_non_streaming(messages, tool_defs, tools_enabled)
                .await?,
        )?;
        emit_message_as_stream_update(on_text_stream, &message);
        Ok(message)
    }

    async fn call_llm_non_streaming(
        &self,
        messages: &[Message],
        tool_defs: &[ToolDef],
        tools_enabled: bool,
    ) -> Result<Message> {
        if self.is_cancelled() {
            return Ok(self.cancelled_message());
        }
        let mut telemetry = self
            .config
            .generation_observer
            .as_ref()
            .map(GenerationObserver::start);
        let url = format!("{}/chat/completions", self.config.api_url);

        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "temperature": self.config.temperature,
            "max_tokens": self.config.max_tokens,
        });

        // Only include tools if we have any
        if !tool_defs.is_empty() {
            body["tools"] = serde_json::to_value(tool_defs)?;
            if !tools_enabled {
                body["tool_choice"] = serde_json::json!("none");
            }
        }

        let mut req = self.client.post(&url).json(&body);

        if let Some(ref key) = self.config.api_key {
            req = req.header("Authorization", format!("Bearer {}", key));
        }

        let response = req.send().await.context("Failed to send LLM request")?;
        if self.is_cancelled() {
            if let Some(session) = telemetry.as_mut() {
                session.finish(GenerationOutcome::Cancelled);
            }
            return Ok(self.cancelled_message());
        }

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("LLM API error {}: {}", status, body);
        }

        let response_json: serde_json::Value = response
            .json()
            .await
            .context("Failed to parse LLM response")?;

        // Extract the assistant message from the response
        let choice = response_json["choices"]
            .as_array()
            .and_then(|arr| arr.first())
            .context("Empty choices in LLM response")?;

        let message = &choice["message"];
        if let Some(session) = telemetry.as_ref() {
            session.emit_assistant_output(message);
        }

        // Parse into our Message type
        let content = message["content"].as_str().map(String::from);

        if let Some(session) = telemetry.as_mut() {
            if let Some(content) = content.as_deref() {
                let mut tracker = TokenNoveltyTracker::default();
                let mut samples = tracker.ingest_text_fragment(content);
                samples.extend(tracker.finish_pending());
                session.emit_samples(samples);
            }
            session.finish(GenerationOutcome::Completed);
        }

        let tool_calls: Option<Vec<LlmToolCall>> = message
            .get("tool_calls")
            .and_then(|tc| serde_json::from_value(tc.clone()).ok());

        Ok(Message {
            role: "assistant".to_string(),
            content,
            tool_calls,
            tool_call_id: None,
        })
    }

    async fn call_llm_streaming(
        &self,
        messages: &[Message],
        tool_defs: &[ToolDef],
        on_text_stream: Option<&dyn Fn(&StreamingUpdate)>,
        tools_enabled: bool,
    ) -> Result<Message> {
        #[derive(Debug, Clone, Default)]
        struct ToolCallAccumulator {
            id: String,
            call_type: String,
            name: String,
            arguments: String,
        }

        if self.is_cancelled() {
            return Ok(self.cancelled_message());
        }
        let mut telemetry = self
            .config
            .generation_observer
            .as_ref()
            .map(GenerationObserver::start);
        let url = format!("{}/chat/completions", self.config.api_url);

        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "temperature": self.config.temperature,
            "max_tokens": self.config.max_tokens,
            "stream": true,
        });

        if !tool_defs.is_empty() {
            body["tools"] = serde_json::to_value(tool_defs)?;
            if !tools_enabled {
                body["tool_choice"] = serde_json::json!("none");
            }
        }

        let mut body_with_metrics = body.clone();
        body_with_metrics["logprobs"] = serde_json::json!(true);
        body_with_metrics["top_logprobs"] = serde_json::json!(5);

        let requested_body = if self.logprobs_supported.load(Ordering::Relaxed) {
            &body_with_metrics
        } else {
            &body
        };
        let mut response = match self.send_streaming_request(&url, requested_body).await {
            Ok(response) => response,
            Err(error) if logprob_request_unsupported(&error.to_string()) => {
                self.logprobs_supported.store(false, Ordering::Relaxed);
                tracing::debug!(
                    "Streaming provider rejected logprob request; retrying without token logprobs: {}",
                    error
                );
                self.send_streaming_request(&url, &body).await?
            }
            Err(error) => return Err(error),
        };
        if self.is_cancelled() {
            if let Some(session) = telemetry.as_mut() {
                session.finish(GenerationOutcome::Cancelled);
            }
            return Ok(self.cancelled_message());
        }

        let mut content = String::new();
        let mut tool_calls: Vec<ToolCallAccumulator> = Vec::new();
        let mut line_buffer = Vec::new();
        let mut saw_done = false;
        let mut novelty_tracker = TokenNoveltyTracker::default();

        while let Some(chunk) = response
            .chunk()
            .await
            .context("Failed reading streaming chunk")?
        {
            if self.is_cancelled() {
                if let Some(session) = telemetry.as_mut() {
                    session.finish(GenerationOutcome::Cancelled);
                }
                if let Some(callback) = on_text_stream {
                    callback(&StreamingUpdate {
                        content: String::new(),
                        done: true,
                        token_metrics: Vec::new(),
                    });
                }
                return Ok(self.cancelled_message());
            }
            // Network chunks may split Unicode code points. Decode complete SSE lines.
            line_buffer.extend_from_slice(&chunk);

            while let Some(newline_idx) = line_buffer.iter().position(|byte| *byte == b'\n') {
                let line = std::str::from_utf8(&line_buffer[..newline_idx])
                    .context("Provider SSE line is not valid UTF-8")?
                    .trim()
                    .to_string();
                line_buffer.drain(..=newline_idx);

                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                if !line.starts_with("data:") {
                    continue;
                }

                let payload = line[5..].trim();
                if payload == "[DONE]" {
                    saw_done = true;
                    break;
                }

                let chunk_json: serde_json::Value = serde_json::from_str(payload)
                    .with_context(|| format!("Failed to parse stream payload: {}", payload))?;

                let Some(choice) = chunk_json["choices"].as_array().and_then(|arr| arr.first())
                else {
                    continue;
                };

                let token_metrics = parse_logprob_tokens(choice);
                if let Some(session) = telemetry.as_ref() {
                    session.emit_assistant_output(&choice["delta"]);
                }
                if let Some(delta_content) = choice["delta"]["content"].as_str() {
                    content.push_str(delta_content);
                    let token_metrics = if token_metrics.is_empty() {
                        novelty_tracker.ingest_text_fragment(delta_content)
                    } else {
                        novelty_tracker.ingest_provider_tokens(token_metrics)
                    };
                    if let Some(session) = telemetry.as_ref() {
                        session.emit_samples(token_metrics.clone());
                    }
                    if let Some(callback) = on_text_stream {
                        callback(&StreamingUpdate {
                            content: content.clone(),
                            done: false,
                            token_metrics,
                        });
                    }
                } else if !token_metrics.is_empty() {
                    let token_metrics = novelty_tracker.ingest_provider_tokens(token_metrics);
                    if let Some(session) = telemetry.as_ref() {
                        session.emit_samples(token_metrics.clone());
                    }
                    if let Some(callback) = on_text_stream {
                        callback(&StreamingUpdate {
                            content: content.clone(),
                            done: false,
                            token_metrics,
                        });
                    }
                }

                if let Some(tc_deltas) = choice["delta"]["tool_calls"].as_array() {
                    const MAX_STREAM_TOOL_CALLS: usize = 64;
                    for tc_delta in tc_deltas {
                        let idx = tc_delta
                            .get("index")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(tool_calls.len() as u64)
                            as usize;
                        if idx >= MAX_STREAM_TOOL_CALLS {
                            tracing::warn!(
                                "Ignoring out-of-bounds streamed tool_call index {}",
                                idx
                            );
                            continue;
                        }

                        while tool_calls.len() <= idx {
                            tool_calls.push(ToolCallAccumulator::default());
                        }
                        let acc = &mut tool_calls[idx];

                        if let Some(id) = tc_delta.get("id").and_then(|v| v.as_str()) {
                            acc.id = id.to_string();
                        }
                        if let Some(call_type) = tc_delta.get("type").and_then(|v| v.as_str()) {
                            acc.call_type = call_type.to_string();
                        }
                        if let Some(name_part) = tc_delta
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                        {
                            acc.name.push_str(name_part);
                        }
                        if let Some(args_part) = tc_delta
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                        {
                            acc.arguments.push_str(args_part);
                        }
                    }
                }
            }

            if saw_done {
                break;
            }
        }

        let final_token_metrics = novelty_tracker.finish_pending();
        if let Some(session) = telemetry.as_ref() {
            session.emit_samples(final_token_metrics.clone());
        }
        if let Some(callback) = on_text_stream {
            callback(&StreamingUpdate {
                content: content.clone(),
                done: true,
                token_metrics: final_token_metrics,
            });
        }
        if let Some(session) = telemetry.as_mut() {
            session.finish(GenerationOutcome::Completed);
        }

        let parsed_tool_calls = tool_calls
            .into_iter()
            .enumerate()
            .filter_map(|(idx, tc)| {
                let name = tc.name.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                Some(LlmToolCall {
                    id: if tc.id.trim().is_empty() {
                        format!("stream_tool_call_{}", idx)
                    } else {
                        tc.id
                    },
                    call_type: if tc.call_type.trim().is_empty() {
                        "function".to_string()
                    } else {
                        tc.call_type
                    },
                    function: LlmFunctionCall {
                        name,
                        arguments: if tc.arguments.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            tc.arguments
                        },
                    },
                })
            })
            .collect::<Vec<_>>();

        Ok(Message {
            role: "assistant".to_string(),
            content: if content.is_empty() {
                None
            } else {
                Some(content)
            },
            tool_calls: if parsed_tool_calls.is_empty() {
                None
            } else {
                Some(parsed_tool_calls)
            },
            tool_call_id: None,
        })
    }

    async fn send_streaming_request(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response> {
        let mut req = self.client.post(url).json(body);
        if let Some(ref key) = self.config.api_key {
            req = req.header("Authorization", format!("Bearer {}", key));
        }

        let response = req
            .send()
            .await
            .context("Failed to send streaming LLM request")?;
        if response.status().is_success() {
            return Ok(response);
        }

        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("Streaming LLM API error {}: {}", status, body);
    }
}

fn split_visible_and_thinking(input: &str) -> (String, Vec<String>) {
    fn extract_tag(text: String, open_tag: &str, close_tag: &str) -> (String, Vec<String>) {
        let mut rest = text;
        let mut thoughts = Vec::new();

        while let Some(start) = rest.find(open_tag) {
            let content_start = start + open_tag.len();
            if let Some(rel_end) = rest[content_start..].find(close_tag) {
                let end = content_start + rel_end;
                let thought = rest[content_start..end].trim();
                if !thought.is_empty() {
                    thoughts.push(thought.to_string());
                }
                let remove_end = end + close_tag.len();
                rest.replace_range(start..remove_end, "");
            } else {
                let thought = rest[content_start..].trim();
                if !thought.is_empty() {
                    thoughts.push(thought.to_string());
                }
                rest.replace_range(start..rest.len(), "");
            }
        }

        (rest, thoughts)
    }

    let (without_thinking_tag, mut thoughts_a) =
        extract_tag(input.to_string(), "<thinking>", "</thinking>");
    let (without_think_tag, mut thoughts_b) =
        extract_tag(without_thinking_tag, "<think>", "</think>");
    thoughts_a.append(&mut thoughts_b);

    (without_think_tag.trim().to_string(), thoughts_a)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixtureTool {
        name: &'static str,
        executions: Arc<AtomicU64>,
        changing: bool,
    }

    #[async_trait::async_trait]
    impl super::super::Tool for FixtureTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Inert regression fixture"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object", "properties":{}})
        }
        async fn execute(&self, _: serde_json::Value, _: &ToolContext) -> Result<ToolOutput> {
            let count = self.executions.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(ToolOutput::Text(if self.changing {
                count.to_string()
            } else {
                "unchanged".into()
            }))
        }
    }

    async fn exercise_tool_loop(
        handoff: bool,
        changing: bool,
        ignores_choice: bool,
    ) -> (AgenticResult, u64, u64) {
        use axum::{extract::State, response::IntoResponse, routing::post, Json, Router};
        #[derive(Clone)]
        struct Fixture {
            name: &'static str,
            changing: bool,
            ignores_choice: bool,
            requests: Arc<AtomicU64>,
            probes: Arc<AtomicU64>,
        }
        async fn completion(
            State(fixture): State<Fixture>,
            Json(body): Json<serde_json::Value>,
        ) -> axum::response::Response {
            if body.get("logprobs").is_some() {
                fixture.probes.fetch_add(1, Ordering::SeqCst);
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    "logprobs is not supported with tools + stream",
                )
                    .into_response();
            }
            let request = fixture.requests.fetch_add(1, Ordering::SeqCst) + 1;
            let final_reply = (body["tool_choice"] == "none" && !fixture.ignores_choice)
                || (fixture.changing && request == 5);
            let delta = if final_reply {
                serde_json::json!({"content":"Final reply"})
            } else {
                // Duplicate handoff calls in one message must still write once.
                let call = serde_json::json!({"index":0, "id":format!("call-{request}"), "type":"function", "function":{"name":fixture.name, "arguments":"{\"content\":\"fixture\"}"}});
                let calls = if fixture.name == "write_session_handoff" {
                    let mut duplicate = call.clone();
                    duplicate["index"] = 1.into();
                    duplicate["id"] = "duplicate".into();
                    vec![call, duplicate]
                } else {
                    vec![call]
                };
                serde_json::json!({"content":"Here, still here", "tool_calls":calls})
            };
            (
                [("content-type", "text/event-stream")],
                format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices":[{"delta":delta}]})
                ),
            )
                .into_response()
        }
        let requests = Arc::new(AtomicU64::new(0));
        let executions = Arc::new(AtomicU64::new(0));
        let probes = Arc::new(AtomicU64::new(0));
        let name = if handoff {
            "write_session_handoff"
        } else {
            "fixture"
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/chat/completions", post(completion))
            .with_state(Fixture {
                name,
                changing,
                ignores_choice,
                requests: requests.clone(),
                probes: probes.clone(),
            });
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let registry = Arc::new(ToolRegistry::new());
        registry
            .register(Arc::new(FixtureTool {
                name,
                executions: executions.clone(),
                changing,
            }))
            .await;
        let runner = AgenticLoop::new(
            AgenticConfig {
                api_url: format!("http://{address}"),
                max_iterations: None,
                ..AgenticConfig::default()
            },
            registry,
        );
        let context = ToolContext {
            working_directory: "/tmp".into(),
            username: "fixture".into(),
            conversation_id: None,
            autonomous: false,
            auto_approve_local: false,
            allowed_tools: None,
            disallowed_tools: vec![],
            outbound_action_rate_limit: None,
            generation_observer: None,
        };
        let updates = std::sync::Mutex::new(Vec::new());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            runner.run_with_history_streaming("fixture", vec![], "test", &context, &|update| {
                updates.lock().unwrap().push(update.clone());
            }),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        assert!(!runner.logprobs_supported.load(Ordering::Relaxed));
        assert_eq!(
            probes.load(Ordering::SeqCst),
            1,
            "Unsupported metric fields should be probed only once per executor"
        );
        // No synthetic blank completion between tool rounds.
        assert!(!updates
            .lock()
            .unwrap()
            .iter()
            .any(|update| update.done && update.content.is_empty()));
        (
            result,
            executions.load(Ordering::SeqCst),
            requests.load(Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn repeated_handoff_writes_once_and_gets_one_final_reply() {
        let (result, executions, requests) = exercise_tool_loop(true, false, false).await;
        assert_eq!(executions, 1);
        assert_eq!(requests, 2);
        assert_eq!(result.response.as_deref(), Some("Final reply"));
        assert_eq!(result.termination, AgenticTermination::Completed);
    }

    #[tokio::test]
    async fn unlimited_loop_stops_unchanged_tool_work() {
        let (result, executions, requests) = exercise_tool_loop(false, false, false).await;
        assert_eq!((executions, requests), (3, 4));
        assert_eq!(result.termination, AgenticTermination::RepetitionLimit);
    }

    #[tokio::test]
    async fn provider_ignoring_tool_choice_cannot_restart_repeated_work() {
        let (result, executions, requests) = exercise_tool_loop(false, false, true).await;
        assert_eq!((executions, requests), (3, 4));
        assert_eq!(result.termination, AgenticTermination::RepetitionLimit);
    }

    #[tokio::test]
    async fn changing_tool_results_are_allowed_to_make_progress() {
        let (result, executions, requests) = exercise_tool_loop(false, true, false).await;
        assert_eq!((executions, requests), (4, 5));
        assert_eq!(result.termination, AgenticTermination::Completed);
    }

    #[test]
    fn repeated_cycles_reset_on_meaningful_work() {
        let record = |name: &str| ToolCallRecord {
            tool_name: name.into(),
            arguments: serde_json::json!({}),
            output: ToolOutput::Text("same".into()),
        };
        let mut cycle = vec![
            record("a"),
            record("b"),
            record("a"),
            record("b"),
            record("a"),
            record("b"),
        ];
        assert!(repeated_tool_work(&cycle));
        cycle.push(record("progress"));
        assert!(!repeated_tool_work(&cycle));
    }

    #[test]
    fn differently_worded_empty_memory_queries_do_not_count_as_progress() {
        use serde_json::json;
        let mut records: Vec<_> = (0..4).map(|index| ToolCallRecord {
            tool_name: "search_memory".into(),
            arguments: json!({"query":format!("topic-{index}")}),
            output: ToolOutput::Json(json!({"status":"ok","query":format!("topic-{index}"),"match_count":0,"matches":[]})),
        }).collect();
        assert!(!repeated_tool_work(&records[..3]));
        assert!(repeated_tool_work(&records));
        records[2].output = ToolOutput::Json(
            json!({"status":"ok","match_count":1,"matches":[{"key":"new evidence"}]}),
        );
        assert!(!repeated_tool_work(&records));
        for record in &mut records {
            record.tool_name = "write_memory".into();
        }
        assert!(!repeated_tool_work(&records));
    }

    #[test]
    fn test_message_serialization() {
        let msg = Message {
            role: "user".to_string(),
            content: Some("Hello".to_string()),
            tool_calls: None,
            tool_call_id: None,
        };

        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "user");
        assert_eq!(json["content"], "Hello");
        // tool_calls should be absent (skip_serializing_if = None)
        assert!(json.get("tool_calls").is_none());
    }

    #[test]
    fn test_tool_call_message_serialization() {
        let msg = Message {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![LlmToolCall {
                id: "call_123".to_string(),
                call_type: "function".to_string(),
                function: LlmFunctionCall {
                    name: "shell".to_string(),
                    arguments: r#"{"command": "ls"}"#.to_string(),
                },
            }]),
            tool_call_id: None,
        };

        let json = serde_json::to_value(&msg).unwrap();
        assert!(json.get("tool_calls").is_some());
        assert_eq!(json["tool_calls"][0]["function"]["name"], "shell");
    }

    #[test]
    fn test_tool_result_message_serialization() {
        let msg = Message {
            role: "tool".to_string(),
            content: Some("file1.txt\nfile2.txt".to_string()),
            tool_calls: None,
            tool_call_id: Some("call_123".to_string()),
        };

        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "tool");
        assert_eq!(json["tool_call_id"], "call_123");
    }

    #[test]
    fn test_agentic_config_default() {
        let config = AgenticConfig::default();
        assert_eq!(config.max_iterations, Some(10));
        assert_eq!(config.temperature, 0.7);
    }

    #[test]
    fn verified_text_recovers_an_empty_streaming_response() {
        let recovered = select_verified_response(Message {
            role: "assistant".to_string(),
            content: Some("Hi!".to_string()),
            tool_calls: None,
            tool_call_id: None,
        })
        .expect("valid recovered response");

        assert_eq!(recovered.content.as_deref(), Some("Hi!"));
    }

    #[test]
    fn double_empty_response_is_an_error() {
        let error = select_verified_response(Message {
            role: "assistant".to_string(),
            content: Some("   ".to_string()),
            tool_calls: Some(Vec::new()),
            tool_call_id: None,
        })
        .expect_err("empty verification must fail closed");

        assert!(error.to_string().contains("no visible text or tool calls"));
    }

    #[tokio::test]
    async fn nonanswers_fail_in_streaming_and_non_streaming_without_repeating_generation() {
        use axum::{extract::State, response::IntoResponse, routing::post, Json, Router};
        use std::sync::atomic::AtomicUsize;
        async fn completion(
            State((text, requests)): State<(String, Arc<AtomicUsize>)>,
            Json(body): Json<serde_json::Value>,
        ) -> axum::response::Response {
            requests.fetch_add(1, Ordering::SeqCst);
            if body["stream"] == true {
                let payload = serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]});
                return (
                    [("content-type", "text/event-stream")],
                    format!("data: {payload}\n\ndata: [DONE]\n\n"),
                )
                    .into_response();
            }
            Json(serde_json::json!({"choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}]})).into_response()
        }
        for text in [
            "Thinking:",
            "<think>no answer</think>",
            "<tool_call>\n<function=unknown>\n</function>\n</tool_call>",
            "Got it.\n\n<tool_call>\n<function=unknown>\n</function>\n</tool_call>",
        ] {
            let requests = Arc::new(AtomicUsize::new(0));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let router = Router::new()
                .route("/chat/completions", post(completion))
                .with_state((text.to_string(), Arc::clone(&requests)));
            let server = tokio::spawn(async move {
                axum::serve(listener, router).await.unwrap();
            });
            let runner = AgenticLoop::new(
                AgenticConfig {
                    api_url: format!("http://{address}"),
                    ..Default::default()
                },
                Arc::new(ToolRegistry::new()),
            );
            let messages = [Message {
                role: "user".into(),
                content: Some("Hello".into()),
                tool_calls: None,
                tool_call_id: None,
            }];
            let callback = |_: &StreamingUpdate| {};
            assert!(
                runner
                    .call_llm(&messages, &[], Some(&callback))
                    .await
                    .is_err(),
                "accepted streaming nonanswer {text}"
            );
            assert!(
                runner.call_llm(&messages, &[], None).await.is_err(),
                "accepted non-streaming nonanswer {text}"
            );
            assert_eq!(
                requests.load(Ordering::SeqCst),
                2,
                "repeated generation for {text}"
            );
            server.abort();
        }
    }

    #[test]
    fn structured_tool_calls_are_not_rejected_for_placeholder_content() {
        let message = Message {
            role: "assistant".into(),
            content: Some("Thinking:".into()),
            tool_calls: Some(vec![LlmToolCall {
                id: "fixture".into(),
                call_type: "function".into(),
                function: LlmFunctionCall {
                    name: "fixture".into(),
                    arguments: "{}".into(),
                },
            }]),
            tool_call_id: None,
        };
        assert!(select_verified_response(message).is_ok());
    }

    #[tokio::test]
    async fn empty_stream_uses_verified_non_streaming_text() {
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::{Json, Router};
        use std::sync::Mutex;

        async fn completion(Json(body): Json<serde_json::Value>) -> axum::response::Response {
            if body.get("stream").and_then(serde_json::Value::as_bool) == Some(true) {
                return (
                    [("content-type", "text/event-stream")],
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response();
            }
            Json(serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "Hi!",
                        "tool_calls": []
                    }
                }]
            }))
            .into_response()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock provider");
        let address = listener.local_addr().expect("mock provider address");
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/chat/completions", post(completion)),
            )
            .await
            .expect("serve mock provider");
        });

        let loop_runner = AgenticLoop::new(
            AgenticConfig {
                api_url: format!("http://{address}"),
                ..AgenticConfig::default()
            },
            Arc::new(ToolRegistry::new()),
        );
        let updates = Arc::new(Mutex::new(Vec::<StreamingUpdate>::new()));
        let captured = Arc::clone(&updates);
        let callback = move |update: &StreamingUpdate| {
            captured.lock().unwrap().push(update.clone());
        };
        let response = loop_runner
            .call_llm(
                &[Message {
                    role: "user".to_string(),
                    content: Some("Hello?".to_string()),
                    tool_calls: None,
                    tool_call_id: None,
                }],
                &[],
                Some(&callback),
            )
            .await
            .expect("recover verified response");

        server.abort();
        assert_eq!(response.content.as_deref(), Some("Hi!"));
        assert!(updates
            .lock()
            .unwrap()
            .iter()
            .any(|update| update.done && update.content == "Hi!"));
    }

    #[tokio::test]
    async fn raw_output_includes_reasoning_and_tool_fragments_with_split_unicode() {
        use crate::generation_telemetry::{GenerationEvent, GenerationSource};
        use axum::{
            body::{Body, Bytes},
            response::Response,
            routing::post,
            Router,
        };
        use std::sync::Mutex;
        let deltas = [
            serde_json::json!({"content":"  灯 café\n", "reasoning_content":"visible provider reasoning"}),
            serde_json::json!({"tool_calls":[{"index":0,"function":{"name":"fixture","arguments":"{\"term\":"}}]}),
            serde_json::json!({"tool_calls":[{"index":0,"function":{"arguments":"\"灯\"}"}}]}),
        ];
        let mut stream = deltas
            .iter()
            .map(|delta| {
                format!(
                    "data: {}\n\n",
                    serde_json::json!({"choices":[{"delta":delta}]})
                )
            })
            .collect::<String>();
        stream.push_str("data: [DONE]\n\n");
        let split = stream.find('灯').unwrap() + 1; // Deliberately inside a UTF-8 code point.
        let chunks = vec![
            stream.as_bytes()[..split].to_vec(),
            stream.as_bytes()[split..].to_vec(),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/chat/completions",
            post(move || {
                let chunks = chunks.clone();
                async move {
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(futures_util::stream::iter(
                            chunks
                                .into_iter()
                                .map(|bytes| Ok::<_, std::io::Error>(Bytes::from(bytes))),
                        )))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let capture = events.clone();
        let runner = AgenticLoop::new(
            AgenticConfig {
                api_url: format!("http://{address}"),
                generation_observer: Some(GenerationObserver::new(
                    GenerationSource::OperatorChat,
                    Some("one".into()),
                    Arc::new(move |event| capture.lock().unwrap().push(event)),
                )),
                ..AgenticConfig::default()
            },
            Arc::new(ToolRegistry::new()),
        );
        let result = runner
            .call_llm_streaming(
                &[Message {
                    role: "user".into(),
                    content: Some("test".into()),
                    tool_calls: None,
                    tool_call_id: None,
                }],
                &[],
                None,
                true,
            )
            .await
            .unwrap();
        server.abort();
        assert_eq!(result.content.as_deref(), Some("  灯 café\n"));
        assert_eq!(
            result.tool_calls.unwrap()[0].function.arguments,
            "{\"term\":\"灯\"}"
        );
        let events = events.lock().unwrap();
        let raw = |channel: &str| {
            events
                .iter()
                .filter_map(|event| match event {
                    GenerationEvent::Text {
                        channel: c, text, ..
                    } if c == channel => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        };
        assert_eq!(raw("content"), "  灯 café\n");
        assert_eq!(raw("reasoning_content"), "visible provider reasoning");
        assert_eq!(raw("tool_0_arguments"), "{\"term\":\"灯\"}");
        assert!(matches!(
            events.last(),
            Some(GenerationEvent::Finished {
                outcome: GenerationOutcome::Completed,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn cancelled_run_reports_explicit_termination() {
        let cancellation_generation = Arc::new(AtomicU64::new(1));
        let config = AgenticConfig {
            cancel_generation: Some(cancellation_generation),
            start_generation: 0,
            ..AgenticConfig::default()
        };
        let loop_runner = AgenticLoop::new(config, Arc::new(ToolRegistry::new()));
        let context = ToolContext {
            working_directory: ".".to_string(),
            username: "tester".to_string(),
            conversation_id: None,
            autonomous: true,
            auto_approve_local: false,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            outbound_action_rate_limit: None,
            generation_observer: None,
        };

        let result = loop_runner
            .run("system", "event", &context)
            .await
            .expect("cancelled loop result");

        assert_eq!(result.termination, AgenticTermination::Cancelled);
        assert!(!result.hit_limit);
    }

    #[test]
    fn strips_thinking_blocks_from_visible_response() {
        let (visible, thoughts) =
            split_visible_and_thinking("<think>internal chain</think>\nHello there");
        assert_eq!(visible, "Hello there");
        assert_eq!(thoughts, vec!["internal chain"]);
    }

    #[test]
    fn strips_both_think_tag_variants() {
        let (visible, thoughts) =
            split_visible_and_thinking("<thinking>plan</thinking>\n<think>detail</think>\nDone");
        assert_eq!(visible, "Done");
        assert_eq!(thoughts, vec!["plan", "detail"]);
    }
}
