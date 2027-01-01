//! OpenAI-compatible HTTP adapter.
//!
//! This module intentionally keeps the surface minimal:
//! - Completes `LlmClient::completion(...)` via an OpenAI-compatible endpoint.
//! - Emits Flight Recorder `llm_inference` without raw prompts/payloads.
//! - Does not log or persist API keys.

use super::{
    openai_compat_canonical_request_bytes, CompletionRequest, CompletionResponse, LlmClient,
    LlmError, ModelProfile, ModelTier,
};
use async_trait::async_trait;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;
// WAIVER [CX-573E]: Instant::now() is required for latency measurement per §4.2.3.2.
// This is non-deterministic but necessary for observability metrics.
use std::time::Instant;

use crate::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
    LlmInferenceEvent, LlmInferenceTokenUsage, RecorderError,
};

#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn from_env(var_name: &str) -> Option<Self> {
        std::env::var(var_name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted>")
    }
}

impl fmt::Display for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted>")
    }
}

pub struct OpenAiCompatAdapter {
    base_url: String,
    profile: ModelProfile,
    client: reqwest::Client,
    flight_recorder: Arc<dyn FlightRecorder>,
    api_key: Option<ApiKey>,
}

impl OpenAiCompatAdapter {
    pub fn new(
        base_url: String,
        model_id: String,
        max_context_tokens: u32,
        tier: ModelTier,
        api_key: Option<ApiKey>,
        flight_recorder: Arc<dyn FlightRecorder>,
    ) -> Self {
        let base_url = base_url.trim_end_matches('/').to_string();
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
        {
            Ok(client) => client,
            Err(_) => reqwest::Client::new(),
        };
        Self {
            base_url,
            profile: ModelProfile::new(model_id, max_context_tokens).with_tier(tier),
            client,
            flight_recorder,
            api_key,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn chat_completions_url(&self) -> String {
        format!("{}/v1/chat/completions", self.base_url)
    }

    fn compute_hash(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        hex::encode(hasher.finalize())
    }

    async fn emit_llm_inference_event(
        &self,
        req: &CompletionRequest,
        response_text: &str,
        usage: &super::TokenUsage,
        latency_ms: u64,
    ) {
        let payload = LlmInferenceEvent {
            event_type: "llm_inference".to_string(),
            trace_id: req.trace_id,
            model_id: req.model_id.clone(),
            token_usage: LlmInferenceTokenUsage {
                prompt_tokens: usage.prompt_tokens as u64,
                completion_tokens: usage.completion_tokens as u64,
                total_tokens: usage.total_tokens as u64,
            },
            prompt_hash: Some(Self::compute_hash(&req.prompt)),
            response_hash: Some(Self::compute_hash(response_text)),
            latency_ms: Some(latency_ms),
        };

        let payload_value = match serde_json::to_value(&payload) {
            Ok(value) => value,
            Err(_) => serde_json::Value::Null,
        };

        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::LlmInference,
            FlightRecorderActor::Agent,
            req.trace_id,
            payload_value,
        )
        .with_model_id(&req.model_id);

        let record_result: Result<(), RecorderError> =
            self.flight_recorder.record_event(event).await;
        if let Err(err) = record_result {
            tracing::warn!(
                target: "handshake_core::llm",
                error = %err,
                trace_id = %req.trace_id,
                "Failed to record llm_inference event"
            );
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiCompatChatCompletionResponse {
    choices: Vec<OpenAiCompatChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiCompatUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompatChatChoice {
    #[serde(default)]
    message: Option<OpenAiCompatChatMessageResponse>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompatChatMessageResponse {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompatUsage {
    #[serde(default)]
    prompt_tokens: Option<u32>,
    #[serde(default)]
    completion_tokens: Option<u32>,
    #[serde(default)]
    total_tokens: Option<u32>,
}

impl OpenAiCompatAdapter {
    async fn completion_inner(&self, req: CompletionRequest, control: Option<&super::LlmInvocationControl>) -> Result<CompletionResponse, LlmError> {
        let started = Instant::now(); // WAIVER [CX-573E] duration/timeout bookkeeping only

        let model_id = if req.model_id.trim().is_empty() {
            self.profile.model_id.clone()
        } else {
            req.model_id.clone()
        };

        let url = self.chat_completions_url();
        let canonical_bytes = openai_compat_canonical_request_bytes(&req, model_id.as_str());
        let mut builder = self
            .client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(canonical_bytes);
        if let Some(api_key) = &self.api_key {
            builder = builder.bearer_auth(api_key.as_str());
        }

        if let Some(control) = control {
            // The deadline of the invocation holds, not the one of the client.
            builder = builder.timeout(control.deadline().saturating_duration_since(tokio::time::Instant::now()));
            control.mark_dispatch(super::InvocationResourceKind::Http);
        }
        let response = builder.send().await.map_err(|err| {
            LlmError::ProviderError(format!("OpenAI compat request error: {err}"))
        })?;

        let status = response.status();
        if status.as_u16() == 429 {
            return Err(LlmError::RateLimit);
        }
        if !status.is_success() {
            let error_text = match response.text().await {
                Ok(text) => text,
                Err(_) => String::new(),
            };
            return Err(LlmError::ProviderError(format!(
                "OpenAI compat error ({}): {}",
                status, error_text
            )));
        }

        let parsed: OpenAiCompatChatCompletionResponse = response.json().await.map_err(|err| {
            LlmError::ProviderError(format!("OpenAI compat response parse error: {err}"))
        })?;

        let first_choice = parsed.choices.first().ok_or_else(|| {
            LlmError::ProviderError("OpenAI compat response missing choices[0]".to_string())
        })?;

        let extracted_text = match &first_choice.message {
            Some(message) => match &message.content {
                Some(content) if !content.trim().is_empty() => content.clone(),
                _ => String::new(),
            },
            None => match &first_choice.text {
                Some(text) if !text.trim().is_empty() => text.clone(),
                _ => String::new(),
            },
        };

        if extracted_text.trim().is_empty() {
            return Err(LlmError::ProviderError(
                "OpenAI compat response missing assistant content".to_string(),
            ));
        }

        let prompt_tokens = match parsed.usage.as_ref().and_then(|u| u.prompt_tokens) {
            Some(value) => value,
            None => 0,
        };
        let completion_tokens = match parsed.usage.as_ref().and_then(|u| u.completion_tokens) {
            Some(value) => value,
            None => 0,
        };
        let total_tokens = match parsed.usage.as_ref().and_then(|u| u.total_tokens) {
            Some(value) => value,
            None => prompt_tokens.saturating_add(completion_tokens),
        };

        if let Some(max_tokens) = req.max_tokens {
            if completion_tokens > max_tokens {
                return Err(LlmError::BudgetExceeded(completion_tokens));
            }
        }

        let usage = super::TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
        };

        let latency_ms = started.elapsed().as_millis() as u64;
        self.emit_llm_inference_event(&req, &extracted_text, &usage, latency_ms)
            .await;

        Ok(CompletionResponse {
            text: extracted_text,
            usage,
            latency_ms,
        })
    }
}

#[async_trait]
impl LlmClient for OpenAiCompatAdapter {
    /// Only a server of the local tier on this computer can be bound. What is known of its model is what the configuration says.
    async fn bind_selected_model(&self, _deadline: tokio::time::Instant) -> Result<super::BoundLlmModel, LlmError> {
        let on_this_computer = reqwest::Url::parse(&self.base_url).ok().is_some_and(|url| match url.host_str() {
            Some("localhost") => true,
            Some(host) => host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
            None => false,
        });
        if self.profile.model_tier != ModelTier::Local || !on_this_computer {
            return Err(LlmError::ProviderError("selected runtime profile binding is unavailable".into()));
        }
        Ok(super::BoundLlmModel {
            profile: self.profile.clone(),
            provenance: serde_json::json!({
                "provider": "openai_compat", "base_url": self.base_url, "model_id": self.profile.model_id,
                "configured_context_tokens": self.profile.max_context_tokens, "model_tier": "local",
            }),
            custody: Arc::new((self.base_url.clone(), self.profile.model_id.clone())),
        })
    }

    fn revalidate_model_binding(&self, binding: &super::BoundLlmModel) -> Result<(), LlmError> {
        match binding.custody.downcast_ref::<(String, String)>() {
            Some((base_url, model_id)) if *base_url == self.base_url && *model_id == self.profile.model_id => Ok(()),
            _ => Err(LlmError::ProviderError("bound model differs from the configured one".into())),
        }
    }

    async fn completion(&self, req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.completion_inner(req, None).await
    }

    async fn completion_with_control(&self, req: CompletionRequest, control: super::LlmInvocationControl) -> Result<CompletionResponse, LlmError> {
        self.completion_inner(req, Some(&control)).await
    }

    fn profile(&self) -> &ModelProfile {
        &self.profile
    }
}
