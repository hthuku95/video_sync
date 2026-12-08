//! Client for the ScrapeGraphAI site-profile private service.
//!
//! The service is a Render private service in the same region as the API and
//! workers. It returns a compact, factual `SiteProfile` for a prospect site;
//! the agent must use that profile instead of inventing the prospect's offer.

use std::time::Duration;

use serde_json::Value;

const DEFAULT_SERVICE_URL: &str = "http://videosync-scrapegraph:10000";
const REQUEST_TIMEOUT_SECS: u64 = 300;

fn service_url() -> String {
    std::env::var("SCRAPEGRAPH_SERVICE_URL")
        .unwrap_or_else(|_| DEFAULT_SERVICE_URL.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn service_token() -> Option<String> {
    std::env::var("SCRAPEGRAPH_SERVICE_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn post_json(path: &str, payload: Value) -> Result<Value, String> {
    const MAX_ATTEMPTS: u32 = 3;
    let endpoint = format!("{}{}", service_url(), path);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("scrapegraph client build failed: {e}"))?;

    let mut last_error = String::from("scrapegraph request failed");

    for attempt in 1..=MAX_ATTEMPTS {
        let mut request = client.post(&endpoint).json(&payload);
        if let Some(token) = service_token() {
            request = request.header("X-API-Key", token);
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                last_error = format!("scrapegraph request failed: {e}");
                if attempt < MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
                    continue;
                }
                return Err(last_error);
            }
        };

        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(e) => {
                last_error = format!("scrapegraph response read failed: {e}");
                if attempt < MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
                    continue;
                }
                return Err(last_error);
            }
        };

        if status.is_success() {
            return serde_json::from_str::<Value>(&body)
                .map_err(|e| format!("scrapegraph returned invalid JSON: {e}"));
        }

        let snippet: String = body.chars().take(2_000).collect();
        last_error = format!(
            "scrapegraph returned HTTP {}: {}",
            status.as_u16(),
            snippet
        );

        let retryable = status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error();
        if retryable && attempt < MAX_ATTEMPTS {
            tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
            continue;
        }

        return Err(last_error);
    }

    Err(last_error)
}

/// Extract a factual site profile from the private ScrapeGraphAI service.
///
/// `max_pages` is clamped by the Python service to 1..=20. `force` is accepted
/// for future cache-bypass use; the Python service does not cache.
pub async fn extract_site_profile(
    url: &str,
    max_pages: usize,
    force: bool,
) -> Result<Value, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("url is required".to_string());
    }

    post_json(
        "/v1/profile",
        serde_json::json!({
            "url": url,
            "max_pages": max_pages.clamp(1, 20),
            "force": force,
        }),
    )
    .await
}

/// Extract public emails and social profiles from a prospect website.
pub async fn extract_contacts(
    url: &str,
    max_pages: usize,
    force: bool,
) -> Result<Value, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("url is required".to_string());
    }

    post_json(
        "/v1/enrich",
        serde_json::json!({
            "url": url,
            "max_pages": max_pages.clamp(1, 12),
            "force": force,
        }),
    )
    .await
}

/// Extract a generic research brief for a topic or source URL.
pub async fn extract_web_research(
    url: &str,
    topic: &str,
    max_pages: usize,
    force: bool,
) -> Result<Value, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("url is required".to_string());
    }

    post_json(
        "/v1/research",
        serde_json::json!({
            "url": url,
            "topic": topic.trim(),
            "max_pages": max_pages.clamp(1, 20),
            "force": force,
        }),
    )
    .await
}
