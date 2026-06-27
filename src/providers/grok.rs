use crate::adapters::grok_responses_request::to_grok_responses_payload;
use crate::adapters::grok_responses_response::parse_grok_responses;
use crate::config::{GrokFallback, MAX_GROK_ENDPOINTS};
use crate::credentials::{CredentialProvider, StaticApiKeyCredential};
use crate::error::{GrokSearchError, Result};
use crate::model::search::{SearchRequest, SearchResponse};
use crate::providers::http::{build_client, post_json_with_status};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
struct GrokEndpoint {
    api_url: String,
    credential: Arc<dyn CredentialProvider>,
}

impl GrokEndpoint {
    fn endpoint(&self) -> String {
        format!("{}/responses", self.api_url)
    }
}

#[derive(Clone)]
pub struct GrokResponsesProvider {
    client: Client,
    endpoints: Arc<Vec<GrokEndpoint>>,
    require_web_search: bool,
    include_x_search: bool,
}

impl GrokResponsesProvider {
    pub fn new(
        api_url: impl Into<String>,
        api_key: impl Into<String>,
        require_web_search: bool,
        include_x_search: bool,
        timeout: Duration,
    ) -> Self {
        Self::with_client(
            build_client(timeout),
            api_url,
            api_key,
            require_web_search,
            include_x_search,
        )
    }

    /// Construct with an externally provided `reqwest::Client`. Used by
    /// `SearchService::new` to share one tuned client across providers; the
    /// `new(.., timeout)` form remains for callers that prefer per-provider
    /// timeouts (tests, integration users).
    pub fn with_client(
        client: Client,
        api_url: impl Into<String>,
        api_key: impl Into<String>,
        require_web_search: bool,
        include_x_search: bool,
    ) -> Self {
        Self::with_credential_client(
            client,
            api_url,
            Arc::new(StaticApiKeyCredential::new(api_key.into())),
            Vec::new(),
            require_web_search,
            include_x_search,
        )
    }

    pub fn with_credential_client(
        client: Client,
        api_url: impl Into<String>,
        credential: Arc<dyn CredentialProvider>,
        fallbacks: Vec<GrokFallback>,
        require_web_search: bool,
        include_x_search: bool,
    ) -> Self {
        let mut endpoints = vec![GrokEndpoint {
            api_url: api_url.into().trim_end_matches('/').to_string(),
            credential,
        }];
        endpoints.extend(
            fallbacks
                .into_iter()
                .take(MAX_GROK_ENDPOINTS.saturating_sub(1))
                .map(|fallback| GrokEndpoint {
                    api_url: fallback.api_url.trim_end_matches('/').to_string(),
                    credential: Arc::new(StaticApiKeyCredential::new(fallback.api_key)),
                }),
        );
        Self {
            client,
            endpoints: Arc::new(endpoints),
            require_web_search,
            include_x_search,
        }
    }

    pub fn with_fallbacks(self, fallbacks: Vec<GrokFallback>) -> Self {
        let mut endpoints = self.endpoints.as_ref().clone();
        endpoints.truncate(1);
        endpoints.extend(
            fallbacks
                .into_iter()
                .take(MAX_GROK_ENDPOINTS.saturating_sub(1))
                .map(|fallback| GrokEndpoint {
                    api_url: fallback.api_url.trim_end_matches('/').to_string(),
                    credential: Arc::new(StaticApiKeyCredential::new(fallback.api_key)),
                }),
        );
        Self {
            endpoints: Arc::new(endpoints),
            ..self
        }
    }

    pub fn endpoint(&self) -> String {
        self.endpoints
            .first()
            .map(GrokEndpoint::endpoint)
            .unwrap_or_default()
    }

    pub async fn search(&self, request: &SearchRequest) -> Result<SearchResponse> {
        let payload =
            to_grok_responses_payload(request, self.require_web_search, self.include_x_search)?;
        let attempts = self.endpoints.len().max(1);
        let mut last_error = None;

        for (index, endpoint) in self.endpoints.iter().enumerate() {
            let url = endpoint.endpoint();
            let token = match endpoint.credential.bearer_token().await {
                Ok(token) => token,
                Err(error) if index + 1 < attempts => {
                    eprintln!(
                        "grok-search-rs: Grok endpoint {}/{} credential failed ({}); retrying next endpoint",
                        index + 1,
                        attempts,
                        error,
                    );
                    last_error = Some(error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            match post_json_with_status(&self.client, &url, &token, &payload, "Grok Responses")
                .await
                .and_then(|raw| {
                    parse_grok_responses(&raw).map_err(|error| {
                        crate::providers::http::HttpFailure {
                            status: None,
                            error,
                        }
                    })
                }) {
                Ok(value) => return Ok(value),
                Err(failure) if index + 1 < attempts => {
                    eprintln!(
                        "grok-search-rs: Grok endpoint {}/{} failed ({}); retrying next endpoint",
                        index + 1,
                        attempts,
                        retry_reason(failure.status, &failure.error),
                    );
                    last_error = Some(failure.error);
                }
                Err(failure) => return Err(failure.error),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            GrokSearchError::Provider("Grok Responses request failed with no attempts".to_string())
        }))
    }
}

fn retry_reason(status: Option<u16>, error: &GrokSearchError) -> String {
    match status {
        Some(status) => format!("HTTP {status}"),
        None => error.to_string(),
    }
}
