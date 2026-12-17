//! llm/anthropic: Claude through Anthropic's
//! Messages API over HTTPS (Rust has no official SDK). Structured output via
//! output_config.format, thinking depth via output_config.effort, and server-side refusal
//! fallbacks enabled.

use serde_json::{Value, json};

use super::billing::{Billing, Provider};
use super::stream_format::{JsonStreamFormatter, SseParser};
use super::{Effort, LlmException, LlmResponse};

/// Anthropic's API.
pub const BASE_URL: &str = "https://api.anthropic.com";

/// The API version the requests are written for.
const ANTHROPIC_VERSION: &str = "2026-10-21";

/// The beta that lets a declined request be answered by Anthropic's recommended fallback model
/// (fallbacks: "default").
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// Most tokens one answer may take: room for a tailored résumé, and under the HTTP timeout of a
/// request that isn't streamed.
const MAX_TOKENS: u32 = 16_000;

/// What messages call the provider.
const NAME: &str = "Claude";

#[derive(Debug, Clone)]
pub struct Anthropic {
    api_key: String,
    pub model: String,
    pub base_url: String,
    client: reqwest::Client,
    pub(super) billing: Option<Billing>,
}

impl Anthropic {
    /// Anthropic's API (or a stand-in for it at base_url, in tests).
    pub fn new(api_key: &str, model: &str, base_url: &str) -> Result<Self, LlmException> {
        Ok(Anthropic {
            api_key: api_key.to_string(),
            model: model.to_string(),
            base_url: base_url.to_string(),
            client: super::http_client(base_url)?,
            billing: None,
        })
    }

    /// _max_tokens is for a local model; Claude's thinking counts against max_tokens, so it keeps
    /// MAX_TOKENS.
    pub async fn structured(
        &self,
        system: &str,
        user: &str,
        schema: &Value,
        effort: Effort,
        _max_tokens: u32,
    ) -> Result<Value, LlmException> {
        if self.api_key.is_empty() {
            return Err(LlmException::new(
                "Claude needs an API key. Add yours on the API key page.",
            ));
        }
        let body = json!({
            "model": self.model,
            "max_tokens": MAX_TOKENS,
            "system": system,
            "messages": [{ "role": "user", "content": user }],
            "output_config": {
                "effort": effort.as_str(),
                "format": { "type": "json_schema", "schema": schema },
            },
            "fallbacks": "default",
        });
        let (text, answer) = self.send_messages(body, true).await?;
        super::decoded(NAME, &text, &answer)
    }

    /// Plain-text completion without a JSON-schema constraint, used for prose polishing.
    pub async fn complete_text(
        &self,
        system: &str,
        user: &str,
        effort: Effort,
        _max_tokens: u32,
    ) -> Result<String, LlmException> {
        if self.api_key.is_empty() {
            return Err(LlmException::new(
                "Claude needs an API key. Add yours on the API key page.",
            ));
        }
        let body = json!({
            "model": self.model,
            "max_tokens": MAX_TOKENS,
            "system": system,
            "messages": [{ "role": "user", "content": user }],
            "output_config": {
                "effort": effort.as_str(),
            },
            "fallbacks": "default",
        });
        let (text, _answer) = self.send_messages(body, false).await?;
        Ok(text)
    }

    async fn send_messages(&self, mut body: Value, format_json: bool) -> Result<(String, LlmResponse), LlmException> {
        let streaming = crate::task_scope::has_output();
        if !streaming {
            let answer = self.post(&body).await?;
            record_usage(&self.model, &answer);
            let text = self.extract_text(&answer)?;
            return Ok((text, answer));
        }

        body["stream"] = json!(true);
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let mut response = self
            .client
            .post(&url)
            .header("x-api-key", self.api_key.as_str())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("anthropic-beta", FALLBACK_BETA)
            .json(&body)
            .send()
            .await
            .map_err(|e| super::not_answered(NAME, &self.base_url, &e))?;

        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let is_sse = (200..300).contains(&status)
            && headers
                .iter()
                .any(|(k, v)| k == "content-type" && v.to_ascii_lowercase().contains("text/event-stream"));

        if !is_sse {
            let raw_body = response
                .text()
                .await
                .map_err(|e| super::not_answered(NAME, &self.base_url, &e))?;
            let answer = self.finish_response(LlmResponse::new(status, headers, &raw_body))?;
            record_usage(&self.model, &answer);
            let text = self.extract_text(&answer)?;
            emit_display_chunk(&text, format_json, &mut JsonStreamFormatter::default());
            return Ok((text, answer));
        }

        if let Some(billing) = &self.billing {
            billing.observe(Provider::Anthropic, false, true);
        }

        let mut parser = SseParser::default();
        let mut formatter = JsonStreamFormatter::default();
        let mut state = AnthropicStreamState::default();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| super::not_answered(NAME, &self.base_url, &e))?
        {
            for payload in parser.feed(&chunk) {
                state.consume(&payload, format_json, &mut formatter);
            }
        }
        for payload in parser.finish() {
            state.consume(&payload, format_json, &mut formatter);
        }

        if state.input_tokens > 0 || state.output_tokens > 0 {
            crate::task_manager::running_work::record_tokens(
                "",
                &self.model,
                state.input_tokens,
                state.output_tokens,
            );
        }

        let answer = LlmResponse::new(status, headers, &state.text);
        if let Some(err_msg) = state.error {
            return Err(LlmException::answered(format!("{NAME} failed: {err_msg}"), true, answer));
        }
        match state.stop_reason.as_deref() {
            Some("refusal") => {
                let why = state.stop_explanation.as_deref().unwrap_or("no reason given");
                return Err(LlmException::answered(format!("Claude declined: {why}"), false, answer));
            }
            Some("max_tokens") => {
                return Err(LlmException::answered(
                    "Claude ran out of tokens before finishing.",
                    false,
                    answer,
                ));
            }
            _ => {}
        }
        if state.text.is_empty() {
            return Err(LlmException::answered("Claude returned no answer.", false, answer));
        }
        Ok((state.text, answer))
    }

    fn extract_text(&self, answer: &LlmResponse) -> Result<String, LlmException> {
        let message = answer.json();
        match message["stop_reason"].as_str() {
            Some("refusal") => {
                let why = message["stop_details"]["explanation"]
                    .as_str()
                    .unwrap_or("no reason given");
                return Err(LlmException::answered(
                    format!("Claude declined: {why}"),
                    false,
                    answer.clone(),
                ));
            }
            Some("max_tokens") => {
                let text = "Claude ran out of tokens before finishing.";
                return Err(LlmException::answered(text, false, answer.clone()));
            }
            _ => {}
        }
        let text = message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|block| block["type"] == "text")
            .and_then(|block| block["text"].as_str());
        match text {
            Some(text) if !text.is_empty() => Ok(text.to_string()),
            _ => Err(LlmException::answered(
                "Claude returned no answer.",
                false,
                answer.clone(),
            )),
        }
    }

    /// POSTs body to the Messages API and returns Claude's answer.
    async fn post(&self, body: &Value) -> Result<LlmResponse, LlmException> {
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let headers = [
            ("x-api-key", self.api_key.as_str()),
            ("anthropic-version", ANTHROPIC_VERSION),
            ("anthropic-beta", FALLBACK_BETA),
        ];
        let answer = super::post(&self.client, &url, &headers, body)
            .await
            .map_err(|e| super::not_answered(NAME, &self.base_url, &e))?;
        self.finish_response(answer)
    }

    fn finish_response(&self, answer: LlmResponse) -> Result<LlmResponse, LlmException> {
        let accepted = (200..300).contains(&answer.status) && answer.is_json();
        let blocked = Provider::Anthropic.blocked(&answer);
        if let Some(billing) = &self.billing {
            billing.observe(Provider::Anthropic, blocked, accepted);
        }
        if accepted {
            return Ok(answer);
        }
        if blocked {
            return Err(super::failed(NAME, answer));
        }
        Err(match answer.status {
            401 => super::rejected_key(NAME, answer),
            429 => rate_limited(answer),
            _ => super::failed(NAME, answer),
        })
    }
}

fn record_usage(model: &str, answer: &LlmResponse) {
    let usage = &answer.json()["usage"];
    let input = usage["input_tokens"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(usage["cache_read_input_tokens"].as_u64().unwrap_or(0))
        .saturating_add(usage["cache_creation_input_tokens"].as_u64().unwrap_or(0));
    let output = usage["output_tokens"].as_u64().unwrap_or(0);
    if input > 0 || output > 0 {
        crate::task_manager::running_work::record_tokens("", model, input, output);
    }
}

fn rate_limited(answer: LlmResponse) -> LlmException {
    let detail = answer.error_message();
    let message = if detail.is_empty() {
        "Claude rate limited the request. Try again in a minute.".to_string()
    } else {
        format!("Claude rate limited the request: {detail}")
    };
    LlmException::answered(message, true, answer)
}

#[derive(Default)]
struct AnthropicStreamState {
    text: String,
    stop_reason: Option<String>,
    stop_explanation: Option<String>,
    error: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
}

impl AnthropicStreamState {
    fn consume(&mut self, payload: &str, format_json: bool, formatter: &mut JsonStreamFormatter) {
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        match event["type"].as_str() {
            Some("message_start") => {
                let usage = &event["message"]["usage"];
                self.input_tokens = usage["input_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(usage["cache_read_input_tokens"].as_u64().unwrap_or(0))
                    .saturating_add(usage["cache_creation_input_tokens"].as_u64().unwrap_or(0));
            }
            Some("content_block_delta") => {
                if event["delta"]["type"] == "text_delta"
                    && let Some(delta) = event["delta"]["text"].as_str()
                    && !delta.is_empty()
                {
                    self.text.push_str(delta);
                    emit_display_chunk(delta, format_json, formatter);
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(explanation) = event["delta"]["stop_details"]["explanation"].as_str() {
                    self.stop_explanation = Some(explanation.to_string());
                }
                if let Some(out) = event["usage"]["output_tokens"].as_u64() {
                    self.output_tokens = out;
                }
            }
            Some("error") => {
                let msg = event["error"]["message"]
                    .as_str()
                    .unwrap_or("stream error")
                    .to_string();
                self.error = Some(msg);
            }
            _ => {}
        }
    }
}

fn emit_display_chunk(delta: &str, format_json: bool, formatter: &mut JsonStreamFormatter) {
    if delta.is_empty() {
        return;
    }
    if format_json {
        let formatted = formatter.push(delta);
        if !formatted.is_empty() {
            crate::task_scope::emit_delta(&formatted);
        }
    } else {
        crate::task_scope::emit_delta(delta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_stream_state_collects_text_stop_reason_and_usage() {
        let mut state = AnthropicStreamState::default();
        let mut fmt = JsonStreamFormatter::default();
        state.consume(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":20}}}"#,
            false,
            &mut fmt,
        );
        state.consume(
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Dear Mette,\n\n"}}"#,
            false,
            &mut fmt,
        );
        state.consume(
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Great role."}}"#,
            false,
            &mut fmt,
        );
        state.consume(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":33}}"#,
            false,
            &mut fmt,
        );
        assert_eq!(state.text, "Dear Mette,\n\nGreat role.");
        assert_eq!(state.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(state.input_tokens, 120);
        assert_eq!(state.output_tokens, 33);
    }
}
