//! llm/openai: OpenAI's Chat Completions API over
//! HTTPS, with a strict JSON schema response format and reasoning_effort. It also runs a local
//! OpenAI-compatible server (Ollama, LM Studio) at its base_url, where the key may be empty.
//! web_search() uses the Responses API with its web_search tool.

use serde_json::{Value, json};

use super::billing::{Billing, Provider};
use super::stream_format::{JsonStreamFormatter, SseParser};
use super::{Effort, LlmException, LlmResponse};

/// OpenAI's API.
pub const BASE_URL: &str = "https://api.openai.com/v1";

/// What messages call OpenAI's API.
const OPENAI_NAME: &str = "OpenAI";

/// What messages call a local server.
const LOCAL_NAME: &str = "The local model";

/// The name the response format gives the answer's schema.
const SCHEMA_NAME: &str = "answer";

#[derive(Debug, Clone)]
pub struct Openai {
    api_key: String,
    pub model: String,
    pub base_url: String,
    /// What messages call the provider: OpenAI, or the local model.
    pub(super) name: &'static str,
    client: reqwest::Client,
    pub(super) billing: Option<Billing>,
}

/// web_search's answer and the tokens it took.
#[derive(Debug, Clone, PartialEq)]
pub struct WebSearchAnswer {
    pub answer: Value,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

impl Openai {
    /// OpenAI's API (or a stand-in for it at base_url, in tests).
    pub fn new(api_key: &str, model: &str, base_url: &str) -> Result<Self, LlmException> {
        Self::named(OPENAI_NAME, api_key, model, base_url)
    }

    /// A local OpenAI-compatible server at base_url.
    pub fn local(api_key: &str, model: &str, base_url: &str) -> Result<Self, LlmException> {
        Self::named(LOCAL_NAME, api_key, model, base_url)
    }

    fn named(name: &'static str, api_key: &str, model: &str, base_url: &str) -> Result<Self, LlmException> {
        Ok(Openai {
            api_key: api_key.to_string(),
            model: model.to_string(),
            base_url: base_url.to_string(),
            name,
            client: super::http_client(base_url)?,
            billing: None,
        })
    }

    pub async fn structured(
        &self,
        system: &str,
        user: &str,
        schema: &Value,
        effort: Effort,
        max_tokens: u32,
    ) -> Result<Value, LlmException> {
        self.structured_with_temperature(system, user, schema, effort, max_tokens, None)
            .await
    }

    /// Like `structured`, with an optional sampling temperature applied only to local servers
    /// (OpenAI's reasoning models reject `temperature` alongside `reasoning_effort`).
    pub async fn structured_with_temperature(
        &self,
        system: &str,
        user: &str,
        schema: &Value,
        effort: Effort,
        max_tokens: u32,
        temperature: Option<f32>,
    ) -> Result<Value, LlmException> {
        let mut body = json!({
            "model": self.model,
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user },
            ],
            "reasoning_effort": effort.as_str(),
            // The user's CVs: OpenAI keeps nothing beyond its abuse checks.
            "store": false,
            "response_format": {
                "type": "json_schema",
                "json_schema": { "name": SCHEMA_NAME, "strict": true, "schema": schema },
            },
        });
        // A local model can repeat a list or a sentence until its context is full, which takes it
        // up to LOCAL_CALL_SECONDS; capped, it fails in minutes as out of tokens and can be tried
        // again. OpenAI's own cap counts its reasoning too, and CALL_SECONDS bounds its calls.
        if self.name == LOCAL_NAME {
            body["max_tokens"] = json!(max_tokens);
            apply_local_sampling(&mut body, temperature);
        }
        let (content, answer) = self.chat_completion(body, true).await?;
        super::decoded(self.name, &content, &answer)
    }

    /// Plain-text completion without a JSON-schema grammar constraint. Avoids constrained-decoding
    /// artifacts on local models when writing or polishing natural prose.
    pub async fn complete_text(
        &self,
        system: &str,
        user: &str,
        effort: Effort,
        max_tokens: u32,
        temperature: Option<f32>,
    ) -> Result<String, LlmException> {
        let mut body = json!({
            "model": self.model,
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user },
            ],
            "reasoning_effort": effort.as_str(),
            "store": false,
        });
        if self.name == LOCAL_NAME {
            body["max_tokens"] = json!(max_tokens);
            apply_local_sampling(&mut body, temperature);
        }
        let (content, _answer) = self.chat_completion(body, false).await?;
        Ok(content)
    }

    /// Runs `/chat/completions`, streaming SSE deltas to the current `task_scope` output sink when
    /// one is attached, and falling back transparently to single-JSON responses otherwise.
    async fn chat_completion(&self, mut body: Value, format_json: bool) -> Result<(String, LlmResponse), LlmException> {
        let streaming = crate::task_scope::has_output();
        if !streaming {
            let answer = self.post("/chat/completions", &body).await?;
            record_chat_usage(&self.model, &answer);
            let content = self.extract_content(&answer)?;
            return Ok((content, answer));
        }

        if self.api_key.is_empty() && self.name == OPENAI_NAME {
            return Err(LlmException::new(
                "OpenAI needs an API key. Add yours on the API key page.",
            ));
        }
        body["stream"] = json!(true);
        if self.name == OPENAI_NAME {
            body["stream_options"] = json!({ "include_usage": true });
        }

        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut request = self.client.post(&url).json(&body);
        if !self.api_key.is_empty() {
            request = request.header("authorization", format!("Bearer {}", self.api_key));
        }
        let mut response = request.send().await.map_err(|e| self.not_answered(&e))?;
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
            let raw_body = response.text().await.map_err(|e| self.not_answered(&e))?;
            let answer = self.finish_response(LlmResponse::new(status, headers, &raw_body))?;
            record_chat_usage(&self.model, &answer);
            let content = self.extract_content(&answer)?;
            emit_display_chunk(&content, format_json, &mut JsonStreamFormatter::default());
            return Ok((content, answer));
        }

        if let Some(billing) = &self.billing {
            billing.observe(Provider::Openai, false, true);
        }

        let mut parser = SseParser::default();
        let mut formatter = JsonStreamFormatter::default();
        let mut state = OpenaiStreamState::default();
        while let Some(chunk) = response.chunk().await.map_err(|e| self.not_answered(&e))? {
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

        let answer = LlmResponse::new(status, headers, &state.content);
        if !state.refusal.is_empty() {
            return Err(self.declined(&state.refusal, answer));
        }
        if state.finish_reason.as_deref() == Some("length") {
            return Err(self.out_of_tokens(answer));
        }
        if state.content.is_empty() {
            return Err(self.no_answer(answer));
        }
        Ok((state.content, answer))
    }

    fn extract_content(&self, answer: &LlmResponse) -> Result<String, LlmException> {
        let choice = answer.json()["choices"][0].clone();
        if let Some(refusal) = choice["message"]["refusal"].as_str() {
            return Err(self.declined(refusal, answer.clone()));
        }
        if choice["finish_reason"] == "length" {
            return Err(self.out_of_tokens(answer.clone()));
        }
        match choice["message"]["content"].as_str() {
            Some(content) if !content.is_empty() => Ok(content.to_string()),
            _ => Err(self.no_answer(answer.clone())),
        }
    }

    pub async fn web_search(
        &self,
        system: &str,
        user: &str,
        schema: &Value,
        domains: &[&str],
        country: &str,
        effort: Effort,
    ) -> Result<WebSearchAnswer, LlmException> {
        let mut tool = json!({ "type": "web_search" });
        if !domains.is_empty() {
            tool["filters"] = json!({ "allowed_domains": domains });
        }
        if !country.is_empty() {
            tool["user_location"] = json!({ "type": "approximate", "country": country });
        }
        let body = json!({
            "model": self.model,
            "instructions": system,
            "input": user,
            "tools": [tool],
            "reasoning": { "effort": effort.as_str() },
            "text": {
                "format": { "type": "json_schema", "name": SCHEMA_NAME, "strict": true, "schema": schema },
            },
            "store": false,
        });
        let answer = self.post("/responses", &body).await?;
        let response = answer.json();
        if response["status"] == "incomplete" {
            let why = response["incomplete_details"]["reason"].as_str().unwrap_or("unknown");
            let retryable = why != "max_output_tokens";
            let message = format!("{} stopped before finishing ({why}).", self.name);
            return Err(LlmException::answered(message, retryable, answer));
        }
        let text = match output_text(&response) {
            Ok(text) => text,
            Err(refusal) => return Err(self.declined(&refusal, answer)),
        };
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return Err(self.no_answer(answer));
        };
        let input_tokens = response["usage"]["input_tokens"].as_i64().unwrap_or(0);
        let output_tokens = response["usage"]["output_tokens"].as_i64().unwrap_or(0);
        crate::task_manager::running_work::record_tokens(
            "",
            &self.model,
            u64::try_from(input_tokens.max(0)).unwrap_or(0),
            u64::try_from(output_tokens.max(0)).unwrap_or(0),
        );
        Ok(WebSearchAnswer {
            answer: super::decoded(self.name, &text, &answer)?,
            input_tokens,
            output_tokens,
        })
    }

    /// POSTs body to the API at path and returns the provider's answer.
    async fn post(&self, path: &str, body: &Value) -> Result<LlmResponse, LlmException> {
        if self.api_key.is_empty() && self.name == OPENAI_NAME {
            return Err(LlmException::new(
                "OpenAI needs an API key. Add yours on the API key page.",
            ));
        }
        let authorization = format!("Bearer {}", self.api_key);
        // A local server without a key gets no Authorization header at all.
        let headers: &[(&str, &str)] = if self.api_key.is_empty() {
            &[]
        } else {
            &[("authorization", authorization.as_str())]
        };
        let url = format!("{}{path}", self.base_url.trim_end_matches('/'));
        let answer = super::post(&self.client, &url, headers, body)
            .await
            .map_err(|e| self.not_answered(&e))?;
        self.finish_response(answer)
    }

    fn finish_response(&self, answer: LlmResponse) -> Result<LlmResponse, LlmException> {
        let accepted = (200..300).contains(&answer.status) && answer.is_json();
        let blocked = self.name == OPENAI_NAME && Provider::Openai.blocked(&answer);
        if let Some(billing) = &self.billing {
            billing.observe(Provider::Openai, blocked, accepted);
        }
        if accepted {
            return Ok(answer);
        }
        if blocked {
            let detail = answer.error_message();
            let message = if detail.is_empty() {
                "OpenAI says the key has no quota left. Check your API billing.".to_string()
            } else {
                format!("OpenAI says the key has no quota left: {detail}")
            };
            return Err(LlmException::answered(message, false, answer));
        }
        Err(match answer.status {
            401 => super::rejected_key(self.name, answer),
            429 => self.rate_limited(answer),
            _ => super::failed(self.name, answer),
        })
    }

    /// The request got no answer; a local server says where it was looked for.
    fn not_answered(&self, error: &reqwest::Error) -> LlmException {
        if self.name == LOCAL_NAME && !error.is_timeout() {
            let name = format!("{LOCAL_NAME} at {}", self.base_url);
            let mut exception = super::not_answered(&name, &self.base_url, error);
            exception.message.push_str(". Is it running?");
            return exception;
        }
        super::not_answered(self.name, &self.base_url, error)
    }

    /// A temporary rate limit in the provider's own words, with the retry interval when given.
    fn rate_limited(&self, answer: LlmResponse) -> LlmException {
        let detail = answer.error_message();
        let mut message = if detail.is_empty() {
            format!("{} rate limited the request.", self.name)
        } else {
            format!("{} rate limited the request: {detail}", self.name)
        };
        let retry_after = answer.header("retry-after");
        if retry_after.parse::<f64>().is_ok() {
            message.push_str(&format!(" Try again in {retry_after} seconds."));
        } else if detail.is_empty() {
            message.push_str(" Try again in a minute.");
        }
        LlmException::answered(message, true, answer)
    }

    fn declined(&self, refusal: &str, answer: LlmResponse) -> LlmException {
        LlmException::answered(format!("{} declined: {refusal}", self.name), false, answer)
    }

    fn out_of_tokens(&self, answer: LlmResponse) -> LlmException {
        let message = format!("{} ran out of tokens before finishing.", self.name);
        LlmException::answered(message, false, answer)
    }

    fn no_answer(&self, answer: LlmResponse) -> LlmException {
        LlmException::answered(format!("{} returned no answer.", self.name), false, answer)
    }
}

fn record_chat_usage(model: &str, answer: &LlmResponse) {
    let usage = &answer.json()["usage"];
    let input = usage["prompt_tokens"]
        .as_u64()
        .or_else(|| usage["input_tokens"].as_u64())
        .unwrap_or(0);
    let output = usage["completion_tokens"]
        .as_u64()
        .or_else(|| usage["output_tokens"].as_u64())
        .unwrap_or(0);
    if input > 0 || output > 0 {
        crate::task_manager::running_work::record_tokens("", model, input, output);
    }
}

/// Adds explicit sampling parameters and disables template-level thinking tags for local
/// OpenAI-compatible servers (llama-server, etc.). Suppressing `enable_thinking` prevents models
/// like Gemma 4 from emitting a raw "Thinking Process:" preamble in plain-text completions.
fn apply_local_sampling(body: &mut Value, temperature: Option<f32>) {
    body["chat_template_kwargs"] = json!({ "enable_thinking": false });
    if let Some(temp) = temperature {
        body["temperature"] = json!(temp);
        body["min_p"] = json!(0.05);
    }
}

/// The text of the Responses API's last output_text part (None without one), or Err with what a
/// refusal part said.
fn output_text(response: &Value) -> Result<Option<String>, String> {
    let mut text = None;
    let messages = response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message");
    for item in messages {
        for part in item["content"].as_array().into_iter().flatten() {
            if part["type"] == "refusal" {
                return Err(part["refusal"].as_str().unwrap_or("").to_string());
            }
            if part["type"] == "output_text" {
                text = part["text"].as_str().map(str::to_string);
            }
        }
    }
    Ok(text)
}

#[derive(Default)]
struct OpenaiStreamState {
    content: String,
    refusal: String,
    finish_reason: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
}

impl OpenaiStreamState {
    fn consume(&mut self, payload: &str, format_json: bool, formatter: &mut JsonStreamFormatter) {
        if payload == "[DONE]" {
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if let Some(usage) = event.get("usage").filter(|u| u.is_object()) {
            let input = usage["prompt_tokens"]
                .as_u64()
                .or_else(|| usage["input_tokens"].as_u64())
                .unwrap_or(0);
            let output = usage["completion_tokens"]
                .as_u64()
                .or_else(|| usage["output_tokens"].as_u64())
                .unwrap_or(0);
            if input > 0 {
                self.input_tokens = input;
            }
            if output > 0 {
                self.output_tokens = output;
            }
        }
        let choice = &event["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.to_string());
        }
        if let Some(refusal) = choice["delta"]["refusal"].as_str() {
            self.refusal.push_str(refusal);
        }
        if let Some(delta) = choice["delta"]["content"].as_str()
            && !delta.is_empty()
        {
            self.content.push_str(delta);
            emit_display_chunk(delta, format_json, formatter);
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
    fn openai_stream_state_collects_content_finish_reason_and_usage() {
        let mut state = OpenaiStreamState::default();
        let mut fmt = JsonStreamFormatter::default();
        state.consume(
            r#"{"choices":[{"delta":{"content":"Hello "},"finish_reason":null}]}"#,
            false,
            &mut fmt,
        );
        state.consume(
            r#"{"choices":[{"delta":{"content":"world!"},"finish_reason":"stop"}]}"#,
            false,
            &mut fmt,
        );
        state.consume(
            r#"{"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":17}}"#,
            false,
            &mut fmt,
        );
        state.consume("[DONE]", false, &mut fmt);
        assert_eq!(state.content, "Hello world!");
        assert_eq!(state.finish_reason.as_deref(), Some("stop"));
        assert_eq!(state.input_tokens, 42);
        assert_eq!(state.output_tokens, 17);
    }
}
