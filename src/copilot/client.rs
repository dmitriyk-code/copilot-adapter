use std::time::Duration;

use bytes::Bytes;
use futures::stream::Stream;

use crate::copilot::types::{
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, ModelList,
};
use crate::error::AppError;

const COPILOT_CHAT_COMPLETIONS_URL: &str = "https://api.githubcopilot.com/chat/completions";

/// Default URL for the Copilot models endpoint (no `/v1` prefix).
const COPILOT_MODELS_URL: &str = "https://api.githubcopilot.com/models";

// Identity header values sent to the Copilot API.
// Extracted as constants so they are easy to find and update when versions change.
const EDITOR_VERSION: &str = "vscode/1.85.0";
const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.12.0";
const COPILOT_INTEGRATION_ID: &str = "vscode-chat";

/// Maximum number of retries for transient errors (5xx, network timeouts).
const MAX_RETRIES: u32 = 3;

/// Regex-based fallback parser for prompt-too-long errors.
///
/// Handles edge cases where the primary JSON parser (`parse_prompt_too_long`) fails
/// — e.g., invisible characters, BOM prefix, unexpected whitespace, or the body
/// being wrapped in SSE framing.
fn parse_prompt_too_long_regex(body: &str) -> Option<(u32, u32)> {
    let re = regex::Regex::new(
        r"prompt token count of (\d+) exceeds the limit of (\d+)",
    )
    .ok()?;
    let caps = re.captures(body)?;
    let actual: u32 = caps.get(1)?.as_str().parse().ok()?;
    let limit: u32 = caps.get(2)?.as_str().parse().ok()?;
    Some((actual, limit))
}

/// Parse a Copilot API error body for `model_max_prompt_tokens_exceeded`.
///
/// Returns `(actual_tokens, limit_tokens)` if the error matches the expected format:
/// ```json
/// {"error":{"message":"prompt token count of 168929 exceeds the limit of 168000",
///           "code":"model_max_prompt_tokens_exceeded"}}
/// ```
///
/// Returns `None` for any unrecognized format, allowing fallback to generic error handling.
pub fn parse_prompt_too_long(body: &str) -> Option<(u32, u32)> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let error_obj = parsed.get("error")?;

    let code = error_obj.get("code")?.as_str()?;
    if code != "model_max_prompt_tokens_exceeded" {
        return None;
    }

    let message = error_obj.get("message")?.as_str()?;

    // Parse "prompt token count of N exceeds the limit of M"
    let actual_start = message.find("prompt token count of ")? + "prompt token count of ".len();
    let actual_end = message[actual_start..].find(' ')? + actual_start;
    let actual: u32 = message[actual_start..actual_end].parse().ok()?;

    let limit_start = message.find("exceeds the limit of ")? + "exceeds the limit of ".len();
    let limit: u32 = message[limit_start..].trim().parse().ok()?;

    Some((actual, limit))
}

/// Client for communicating with the GitHub Copilot Chat API.
pub struct CopilotClient {
    /// The underlying HTTP client used for requests.
    /// Reserved as a private field — callers obtain a `CopilotClient` via
    /// `new()` or `with_api_url()` and interact through `send_chat_completion()`.
    client: reqwest::Client,
    api_url: String,
    /// URL for the Copilot models listing endpoint.
    models_url: String,
}

impl CopilotClient {
    /// Create a new `CopilotClient` using the default Copilot API URL.
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            api_url: COPILOT_CHAT_COMPLETIONS_URL.to_string(),
            models_url: COPILOT_MODELS_URL.to_string(),
        }
    }

    /// Create a `CopilotClient` with a custom API URL (for testing).
    pub fn with_api_url(client: reqwest::Client, api_url: String) -> Self {
        Self {
            client,
            api_url,
            models_url: COPILOT_MODELS_URL.to_string(),
        }
    }

    /// Override the models endpoint URL (builder pattern, for testing).
    pub fn with_models_url(mut self, models_url: String) -> Self {
        self.models_url = models_url;
        self
    }

    /// Build an HTTP request to the Copilot chat completions endpoint.
    fn build_request(
        &self,
        token: &str,
        body: &serde_json::Value,
        request_id: &str,
    ) -> reqwest::RequestBuilder {
        self.client
            .post(&self.api_url)
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .header("X-Request-Id", request_id)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID)
            .header("Editor-Version", EDITOR_VERSION)
            .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
            .header("Openai-Organization", "github-copilot")
            .header("Openai-Intent", "conversation-agent")
            .json(body)
    }

    /// Parse the `Retry-After` header from an HTTP response, defaulting to 60s.
    fn parse_retry_after(response: &reqwest::Response) -> u64 {
        response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60)
    }

    /// Handle a non-success HTTP response from the Copilot API.
    /// Returns `RateLimited` for 429, `PromptTooLong` for prompt token limit
    /// exceeded, and `CopilotError` for everything else.
    async fn handle_error_response(response: reqwest::Response) -> AppError {
        let status = response.status();

        if status.as_u16() == 429 {
            let retry_after = Self::parse_retry_after(&response);
            tracing::warn!(
                retry_after_secs = retry_after,
                "Rate limited by Copilot API"
            );
            return AppError::RateLimited(retry_after);
        }

        let body = response.text().await.unwrap_or_default();
        tracing::error!(
            status = %status,
            body = %body,
            "Copilot API error response"
        );

        // Detect prompt-too-long errors and translate to Anthropic format.
        if status.as_u16() == 400 {
            if let Some((actual, limit)) = parse_prompt_too_long(&body) {
                tracing::info!(
                    actual_tokens = actual,
                    limit_tokens = limit,
                    "Translating prompt-too-long error to Anthropic format"
                );
                return AppError::PromptTooLong {
                    actual_tokens: actual,
                    limit_tokens: limit,
                };
            }

            // Primary parser failed. Try regex fallback — handles edge cases
            // like BOM, invisible characters, or SSE-wrapped error bodies.
            if body.contains("model_max_prompt_tokens_exceeded")
                || body.contains("exceeds the limit of")
            {
                tracing::warn!(
                    body_len = body.len(),
                    body_first_bytes = ?body.as_bytes().iter().take(40).copied().collect::<Vec<_>>(),
                    "parse_prompt_too_long JSON parser failed despite body containing expected error markers, trying regex fallback"
                );

                if let Some((actual, limit)) = parse_prompt_too_long_regex(&body) {
                    tracing::info!(
                        actual_tokens = actual,
                        limit_tokens = limit,
                        "Regex fallback: translating prompt-too-long error to Anthropic format"
                    );
                    return AppError::PromptTooLong {
                        actual_tokens: actual,
                        limit_tokens: limit,
                    };
                } else {
                    tracing::error!(
                        body = %body,
                        "Both JSON and regex parsers failed to extract token counts from prompt-too-long error"
                    );
                }
            }
        }

        // For 4xx errors (other than 429 and prompt-too-long which are handled
        // above), preserve the upstream status code. This prevents the adapter
        // from converting client errors (400) into server errors (502), which
        // would cause Claude Code to retry indefinitely.
        if status.is_client_error() {
            return AppError::UpstreamClientError {
                status: status.as_u16(),
                message: format!("Copilot API returned HTTP {status}: {body}"),
            };
        }

        AppError::CopilotError(format!("Copilot API returned HTTP {status}: {body}"))
    }

    /// Fetch the list of available models from the Copilot API.
    ///
    /// Sends a GET request with the same identity headers used for chat
    /// completions. Returns the parsed `ModelList` on success or an
    /// appropriate `AppError` on failure.
    pub async fn fetch_models(&self, token: &str) -> Result<ModelList, AppError> {
        let request_id = uuid::Uuid::new_v4().to_string();

        tracing::debug!(
            request_id = %request_id,
            url = %self.models_url,
            "Fetching models from Copilot API"
        );

        let response = self
            .client
            .get(&self.models_url)
            .bearer_auth(token)
            .header("X-Request-Id", &request_id)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID)
            .header("Editor-Version", EDITOR_VERSION)
            .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
            .send()
            .await
            .map_err(|e| AppError::CopilotError(format!("Failed to reach Copilot API: {e}")))?;

        if !response.status().is_success() {
            return Err(Self::handle_error_response(response).await);
        }

        let body_text = response.text().await.map_err(|e| {
            AppError::Internal(format!("Failed to read Copilot models response body: {e}"))
        })?;

        tracing::trace!(
            request_id = %request_id,
            body = %body_text,
            "Copilot models response body"
        );

        serde_json::from_str::<ModelList>(&body_text).map_err(|e| {
            tracing::error!(
                request_id = %request_id,
                error = %e,
                body = %body_text,
                "Failed to parse Copilot models response"
            );
            AppError::Internal(format!("Failed to parse Copilot models response: {e}"))
        })
    }

    /// Send a non-streaming chat completion request to the Copilot API.
    ///
    /// Retries transient errors (5xx, network timeouts) up to 3 times with
    /// exponential backoff (1s, 2s, 4s). Rate-limited (429) errors are
    /// returned immediately with the retry-after value.
    pub async fn send_chat_completion(
        &self,
        token: &str,
        request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, AppError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let body = serde_json::to_value(request)
            .map_err(|e| AppError::Internal(format!("Failed to serialize request: {e}")))?;

        tracing::debug!(
            request_id = %request_id,
            model = %request.model,
            "Sending chat completion request to Copilot API"
        );

        let mut last_error: Option<AppError> = None;

        for attempt in 0..=MAX_RETRIES {
            if attempt > 0 {
                let delay = Duration::from_secs(1 << (attempt - 1));
                tracing::info!(
                    request_id = %request_id,
                    attempt = attempt,
                    delay_secs = delay.as_secs(),
                    "Retrying Copilot API request"
                );
                tokio::time::sleep(delay).await;
            }

            let result = self.build_request(token, &body, &request_id).send().await;

            match result {
                Ok(response) => {
                    if response.status().is_success() {
                        tracing::debug!(
                            request_id = %request_id,
                            "Copilot API request succeeded"
                        );
                        // Read the body as text first for debugging
                        let body_text = response.text().await.map_err(|e| {
                            AppError::Internal(format!(
                                "Failed to read Copilot API response body: {e}"
                            ))
                        })?;

                        tracing::trace!(
                            request_id = %request_id,
                            body = %body_text,
                            "Copilot API response body"
                        );

                        return serde_json::from_str::<ChatCompletionResponse>(&body_text).map_err(
                            |e| {
                                tracing::error!(
                                    request_id = %request_id,
                                    error = %e,
                                    body = %body_text,
                                    "Failed to parse Copilot API response"
                                );
                                AppError::Internal(format!(
                                    "Failed to parse Copilot API response: {e}"
                                ))
                            },
                        );
                    }

                    let status = response.status();

                    // Rate limits are not retried — surface immediately.
                    if status.as_u16() == 429 {
                        return Err(Self::handle_error_response(response).await);
                    }

                    // Retry on 5xx server errors.
                    if status.is_server_error() && attempt < MAX_RETRIES {
                        let body_text = response.text().await.unwrap_or_default();
                        tracing::warn!(
                            request_id = %request_id,
                            attempt = attempt,
                            status = %status,
                            "Copilot API returned server error, will retry"
                        );
                        last_error = Some(AppError::CopilotError(format!(
                            "Copilot API returned HTTP {status}: {body_text}"
                        )));
                        continue;
                    }

                    return Err(Self::handle_error_response(response).await);
                }
                Err(e) => {
                    let is_transient = e.is_timeout() || e.is_connect();
                    if is_transient && attempt < MAX_RETRIES {
                        tracing::warn!(
                            request_id = %request_id,
                            attempt = attempt,
                            error = %e,
                            "Transient network error, will retry"
                        );
                        last_error = Some(AppError::CopilotError(format!(
                            "Failed to reach Copilot API: {e}"
                        )));
                        continue;
                    }

                    tracing::error!(
                        request_id = %request_id,
                        error = %e,
                        "Failed to reach Copilot API after retries"
                    );
                    return Err(AppError::CopilotError(format!(
                        "Failed to reach Copilot API: {e}"
                    )));
                }
            }
        }

        // Should not be reached, but return the last error if it is.
        Err(last_error
            .unwrap_or_else(|| AppError::Internal("Unexpected retry loop exit".to_string())))
    }

    /// Send a streaming chat completion request to the Copilot API.
    ///
    /// Returns a `Stream` of parsed `ChatCompletionChunk` items. The stream
    /// terminates when the upstream sends the `[DONE]` marker.
    ///
    /// Retries the initial connection for transient errors (5xx, network
    /// timeouts) up to 3 times with exponential backoff. Once streaming
    /// begins, no further retries are attempted.
    pub async fn stream_chat_completion(
        &self,
        token: &str,
        request: &ChatCompletionRequest,
    ) -> Result<impl Stream<Item = Result<ChatCompletionChunk, AppError>>, AppError> {
        let request_id = uuid::Uuid::new_v4().to_string();

        // Build a copy of the request with `stream: true` enforced.
        let mut body = serde_json::to_value(request)
            .map_err(|e| AppError::Internal(format!("Failed to serialize request: {e}")))?;
        body["stream"] = serde_json::Value::Bool(true);

        tracing::debug!(
            request_id = %request_id,
            model = %request.model,
            "Sending streaming chat completion request to Copilot API"
        );

        let mut last_error: Option<AppError> = None;

        for attempt in 0..=MAX_RETRIES {
            if attempt > 0 {
                let delay = Duration::from_secs(1 << (attempt - 1));
                tracing::info!(
                    request_id = %request_id,
                    attempt = attempt,
                    delay_secs = delay.as_secs(),
                    "Retrying streaming Copilot API request"
                );
                tokio::time::sleep(delay).await;
            }

            let result = self
                .build_request(token, &body, &request_id)
                .header("Accept", "text/event-stream")
                .send()
                .await;

            match result {
                Ok(response) => {
                    if response.status().is_success() {
                        tracing::debug!(
                            request_id = %request_id,
                            "Streaming Copilot API connection established"
                        );
                        let byte_stream = response.bytes_stream();
                        return Ok(parse_sse_stream(byte_stream));
                    }

                    let status = response.status();

                    if status.as_u16() == 429 {
                        return Err(Self::handle_error_response(response).await);
                    }

                    if status.is_server_error() && attempt < MAX_RETRIES {
                        let body_text = response.text().await.unwrap_or_default();
                        tracing::warn!(
                            request_id = %request_id,
                            attempt = attempt,
                            status = %status,
                            "Streaming: Copilot API returned server error, will retry"
                        );
                        last_error = Some(AppError::CopilotError(format!(
                            "Copilot API returned HTTP {status}: {body_text}"
                        )));
                        continue;
                    }

                    return Err(Self::handle_error_response(response).await);
                }
                Err(e) => {
                    let is_transient = e.is_timeout() || e.is_connect();
                    if is_transient && attempt < MAX_RETRIES {
                        tracing::warn!(
                            request_id = %request_id,
                            attempt = attempt,
                            error = %e,
                            "Streaming: Transient network error, will retry"
                        );
                        last_error = Some(AppError::CopilotError(format!(
                            "Failed to reach Copilot API: {e}"
                        )));
                        continue;
                    }

                    tracing::error!(
                        request_id = %request_id,
                        error = %e,
                        "Failed to reach Copilot API for streaming after retries"
                    );
                    return Err(AppError::CopilotError(format!(
                        "Failed to reach Copilot API: {e}"
                    )));
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| AppError::Internal("Unexpected retry loop exit".to_string())))
    }
}

/// Maximum time to wait for the next upstream SSE chunk before aborting.
const SSE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Parse a raw byte stream of SSE data into a stream of `ChatCompletionChunk`s.
///
/// Handles:
/// - Buffering partial lines across byte boundaries
/// - Extracting `data:` lines from SSE frames (delimited by `\n\n`)
/// - The `[DONE]` sentinel that signals end of stream
/// - Ignoring blank lines and comment lines (starting with `:`)
pub fn parse_sse_stream<S>(
    byte_stream: S,
) -> impl Stream<Item = Result<ChatCompletionChunk, AppError>>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin + Send + 'static,
{
    async_stream::try_stream! {
        use futures::StreamExt;

        // Buffer raw bytes: decoding each network chunk separately would corrupt
        // multi-byte UTF-8 characters split across chunk boundaries.
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = std::pin::pin!(byte_stream);

        loop {
            let next = tokio::time::timeout(SSE_IDLE_TIMEOUT, stream.next())
                .await
                .map_err(|_| AppError::Internal(format!(
                    "Upstream stream stalled: no data for {}s",
                    SSE_IDLE_TIMEOUT.as_secs()
                )))?;
            let Some(chunk_result) = next else { break };
            let chunk = chunk_result.map_err(|e| {
                AppError::Internal(format!("Stream read error: {e}"))
            })?;
            buf.extend_from_slice(&chunk);

            // Process all complete SSE frames (delimited by a blank line,
            // either `\n\n` or `\r\n\r\n`).
            while let Some((pos, delim_len)) = find_frame_end(&buf) {
                let frame_bytes: Vec<u8> = buf.drain(..pos + delim_len).take(pos).collect();
                let frame = String::from_utf8_lossy(&frame_bytes);

                for line in frame.lines() {
                    let line = line.trim();

                    // Skip empty lines and SSE comments
                    if line.is_empty() || line.starts_with(':') {
                        continue;
                    }

                    if let Some(data) = line.strip_prefix("data:") {
                        let data = data.trim();

                        // [DONE] sentinel — end the stream
                        if data == "[DONE]" {
                            return;
                        }

                        let chunk: ChatCompletionChunk =
                            serde_json::from_str(data).map_err(|e| {
                                AppError::Internal(format!(
                                    "Failed to parse SSE chunk JSON: {e}"
                                ))
                            })?;

                        // Skip empty no-op frames (no choices, no usage) — e.g.
                        // Copilot's `{"choices":[],"id":""}`. They carry no data
                        // and would otherwise seed downstream state (message id,
                        // model) with empty values.
                        if chunk.choices.is_empty() && chunk.usage.is_none() {
                            tracing::debug!(chunk_id = %chunk.id, "Skipping empty SSE chunk");
                            continue;
                        }

                        yield chunk;
                    }
                }
            }
        }
    }
}

/// Find the end of the first complete SSE frame in `buf`.
/// Returns the frame length and the delimiter length.
fn find_frame_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2));
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn collect_sse(input: &str) -> Vec<Result<ChatCompletionChunk, AppError>> {
        use futures::StreamExt;
        let bytes = bytes::Bytes::from(input.to_string());
        let s = futures::stream::iter(vec![Ok::<bytes::Bytes, reqwest::Error>(bytes)]);
        parse_sse_stream(s).collect().await
    }

    const CHUNK: &str = r#"{"id":"c1","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#;

    #[tokio::test]
    async fn sse_utf8_split_across_chunks_is_preserved() {
        use futures::StreamExt;
        let full = r#"data: {"id":"c1","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"日本"},"finish_reason":null}]}"#.to_string() + "\r\n\r\n";
        let bytes = full.as_bytes();
        let split = full.find('日').unwrap() + 1; // inside the 3-byte char
        let parts = vec![
            Ok::<bytes::Bytes, reqwest::Error>(bytes::Bytes::copy_from_slice(&bytes[..split])),
            Ok(bytes::Bytes::copy_from_slice(&bytes[split..])),
        ];
        let r: Vec<_> = parse_sse_stream(futures::stream::iter(parts)).collect().await;
        assert_eq!(r.len(), 1);
        let chunk = r.into_iter().next().unwrap().unwrap();
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("日本"));
    }

    #[tokio::test]
    async fn sse_empty_noop_frame_is_skipped() {
        let input = format!("data: {CHUNK}

data: {{\"choices\":[],\"id\":\"\"}}

data: {CHUNK}

");
        let r = collect_sse(&input).await;
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|c| c.is_ok()));
    }

    #[tokio::test]
    async fn sse_usage_only_frame_is_yielded() {
        let input = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}

";
        let r = collect_sse(input).await;
        assert_eq!(r.len(), 1);
        assert!(r[0].as_ref().unwrap().usage.is_some());
    }

    #[test]
    fn regex_fallback_standard_format() {
        let body = r#"{"error":{"message":"prompt token count of 168929 exceeds the limit of 168000","code":"model_max_prompt_tokens_exceeded"}}"#;
        assert_eq!(parse_prompt_too_long_regex(body), Some((168929, 168000)));
    }

    #[test]
    fn regex_fallback_with_bom_prefix() {
        let body = "\u{FEFF}{\"error\":{\"message\":\"prompt token count of 168929 exceeds the limit of 168000\",\"code\":\"model_max_prompt_tokens_exceeded\"}}";
        // Primary parser fails on BOM prefix
        assert_eq!(parse_prompt_too_long(body), None);
        // Regex fallback succeeds
        assert_eq!(parse_prompt_too_long_regex(body), Some((168929, 168000)));
    }

    #[test]
    fn regex_fallback_sse_wrapped() {
        let body = "data: {\"error\":{\"message\":\"prompt token count of 200000 exceeds the limit of 168000\",\"code\":\"model_max_prompt_tokens_exceeded\"}}\n\n";
        // Primary parser fails on SSE framing
        assert_eq!(parse_prompt_too_long(body), None);
        // Regex fallback succeeds
        assert_eq!(parse_prompt_too_long_regex(body), Some((200000, 168000)));
    }

    #[test]
    fn regex_fallback_with_trailing_whitespace() {
        let body = "{\"error\":{\"message\":\"prompt token count of 168178 exceeds the limit of 168000\",\"code\":\"model_max_prompt_tokens_exceeded\"}}  \n";
        // Primary parser may or may not handle trailing whitespace
        // Regex should handle it regardless
        assert_eq!(parse_prompt_too_long_regex(body), Some((168178, 168000)));
    }

    #[test]
    fn regex_fallback_no_match() {
        assert_eq!(parse_prompt_too_long_regex("totally unrelated error"), None);
    }

    #[test]
    fn regex_fallback_partial_match_no_numbers() {
        let body = "prompt token count of abc exceeds the limit of def";
        assert_eq!(parse_prompt_too_long_regex(body), None);
    }
}
