//! Public, secret-verified provider webhooks.
//!
//! - `/api/webhooks/resend` verifies Svix signatures and records delivery,
//!   bounce, complaint, open, and click events.
//! - `/api/webhooks/email/inbound` accepts a reply forwarded by an inbound mail
//!   provider (Resend inbound, IMAP relay, etc.) and stops the sequence.
//! - `/api/webhooks/email/events` is the generic provider-event endpoint.

use axum::{
    body::Bytes,
    extract::Extension,
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::post,
    Router,
};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use std::sync::Arc;

use crate::models::auth::ErrorResponse;
use crate::services::outreach_outbox;
use crate::AppState;

type HmacSha256 = Hmac<Sha256>;

pub fn outreach_webhook_routes() -> Router {
    Router::new()
        .route("/api/webhooks/resend", post(resend_webhook))
        .route("/api/webhooks/email/inbound", post(inbound_email_webhook))
        .route("/api/webhooks/email/events", post(provider_event_webhook))
}

#[derive(Debug, Deserialize)]
struct InboundEmail {
    from: Option<String>,
    to: Option<String>,
    subject: Option<String>,
    text: Option<String>,
    body: Option<String>,
    message_id: Option<String>,
    #[serde(alias = "in-reply-to")]
    in_reply_to: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GenericEvent {
    event_type: String,
    message_id: Option<String>,
    outbox_id: Option<uuid::Uuid>,
    prospect_id: Option<uuid::Uuid>,
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn verify_shared_secret(headers: &HeaderMap, env_name: &str) -> Result<(), String> {
    let expected = std::env::var(env_name)
        .map_err(|_| format!("{env_name} is not configured"))?;
    let supplied = header_value(headers, "x-webhook-secret")
        .or_else(|| {
            header_value(headers, "authorization")
                .and_then(|value| value.strip_prefix("Bearer ").map(str::to_string))
        })
        .unwrap_or_default();
    if supplied.is_empty() || supplied != expected {
        return Err("invalid webhook secret".to_string());
    }
    Ok(())
}

fn verify_resend_signature(headers: &HeaderMap, body: &[u8]) -> Result<(), String> {
    let secret = std::env::var("RESEND_WEBHOOK_SECRET")
        .map_err(|_| "RESEND_WEBHOOK_SECRET is not configured".to_string())?;
    let id = header_value(headers, "svix-id")
        .ok_or_else(|| "missing svix-id".to_string())?;
    let timestamp = header_value(headers, "svix-timestamp")
        .ok_or_else(|| "missing svix-timestamp".to_string())?;
    let signatures = header_value(headers, "svix-signature")
        .ok_or_else(|| "missing svix-signature".to_string())?;

    let ts: i64 = timestamp
        .parse()
        .map_err(|_| "invalid svix-timestamp".to_string())?;
    let now = chrono::Utc::now().timestamp();
    if (now - ts).abs() > 300 {
        return Err("stale webhook timestamp".to_string());
    }

    let raw_secret = secret.strip_prefix("whsec_").unwrap_or(&secret);
    let key = base64::engine::general_purpose::STANDARD
        .decode(raw_secret)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw_secret))
        .unwrap_or_else(|_| raw_secret.as_bytes().to_vec());

    let signed = format!("{id}.{timestamp}.").into_bytes();
    let mut mac = HmacSha256::new_from_slice(&key).map_err(|e| e.to_string())?;
    mac.update(&signed);
    mac.update(body);
    let expected = mac.finalize().into_bytes();

    for part in signatures.split_whitespace() {
        let Some((version, encoded)) = part.split_once(',') else {
            continue;
        };
        if version != "v1" {
            continue;
        }
        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded) {
            if decoded.as_slice() == expected.as_slice() {
                return Ok(());
            }
        }
    }
    Err("invalid resend signature".to_string())
}

fn error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<ErrorResponse>) {
    (
        status,
        Json(ErrorResponse {
            success: false,
            message: message.into(),
        }),
    )
}

async fn find_outbox_by_message(
    pool: &sqlx::PgPool,
    message_id: &str,
) -> Option<(uuid::Uuid, Option<uuid::Uuid>)> {
    sqlx::query_as(
        "SELECT id, prospect_id FROM prospect_outbox \
         WHERE provider_message_id = $1 LIMIT 1",
    )
    .bind(message_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

async fn resend_webhook(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<ErrorResponse>)> {
    if let Err(e) = verify_resend_signature(&headers, &body) {
        return Err(error(StatusCode::UNAUTHORIZED, e));
    }
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let event_type = payload
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let email_id = data
        .get("email_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let mapped = match event_type.as_str() {
        "email.delivered" => Some("delivered"),
        "email.bounced" => Some("bounced"),
        "email.complained" => Some("complained"),
        "email.opened" => Some("opened"),
        "email.clicked" => Some("clicked"),
        _ => None,
    };
    let Some(event_type) = mapped else {
        return Ok(Json(json!({ "success": true, "ignored": true })));
    };

    let (outbox_id, prospect_id) = if let Some(message_id) = &email_id {
        find_outbox_by_message(&state.db_pool, message_id)
            .await
            .map(|(outbox, prospect)| (Some(outbox), prospect))
            .unwrap_or((None, None))
    } else {
        (None, None)
    };

    outreach_outbox::record_email_event(
        &state.db_pool,
        outbox_id,
        prospect_id,
        event_type,
        email_id.as_deref(),
        payload,
    )
    .await
    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(json!({ "success": true, "event": event_type })))
}

async fn inbound_email_webhook(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<ErrorResponse>)> {
    if let Err(e) = verify_shared_secret(&headers, "EMAIL_WEBHOOK_SECRET") {
        return Err(error(StatusCode::UNAUTHORIZED, e));
    }
    let payload: InboundEmail = serde_json::from_slice(&body)
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    let from = payload.from.unwrap_or_default();
    if from.trim().is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "from is required"));
    }
    let prospect_id: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM prospects \
         WHERE lower(business_email) = lower($1) OR lower(email) = lower($1) \
         LIMIT 1",
    )
    .bind(&from)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let Some(prospect_id) = prospect_id else {
        return Ok(Json(json!({ "success": true, "ignored": "unknown sender" })));
    };

    let outbox_id: Option<uuid::Uuid> = if let Some(in_reply_to) = &payload.in_reply_to {
        find_outbox_by_message(&state.db_pool, in_reply_to)
            .await
            .map(|(outbox, _)| outbox)
    } else {
        None
    };
    let outbox_id = if outbox_id.is_some() {
        outbox_id
    } else {
        sqlx::query_scalar(
            "SELECT id FROM prospect_outbox \
             WHERE prospect_id = $1 AND status = 'sent' \
             ORDER BY sent_at DESC NULLS LAST LIMIT 1",
        )
        .bind(prospect_id)
        .fetch_optional(&state.db_pool)
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };

    outreach_outbox::record_reply(
        &state.db_pool,
        outbox_id,
        prospect_id,
        &from,
        payload.subject.as_deref().unwrap_or(""),
        payload
            .text
            .as_deref()
            .or(payload.body.as_deref())
            .unwrap_or(""),
        payload.message_id.as_deref(),
    )
    .await
    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(json!({
        "success": true,
        "prospect_id": prospect_id,
        "outbox_id": outbox_id,
        "stopped": true
    })))
}

async fn provider_event_webhook(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<ErrorResponse>)> {
    if let Err(e) = verify_shared_secret(&headers, "EMAIL_WEBHOOK_SECRET") {
        return Err(error(StatusCode::UNAUTHORIZED, e));
    }
    let payload: GenericEvent = serde_json::from_slice(&body)
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    let (outbox_id, prospect_id) = if let Some(message_id) = &payload.message_id {
        find_outbox_by_message(&state.db_pool, message_id)
            .await
            .map(|(outbox, prospect)| (Some(outbox), prospect))
            .unwrap_or((payload.outbox_id, payload.prospect_id))
    } else {
        (payload.outbox_id, payload.prospect_id)
    };

    outreach_outbox::record_email_event(
        &state.db_pool,
        outbox_id,
        prospect_id,
        &payload.event_type,
        payload.message_id.as_deref(),
        json!({ "source": "generic_webhook" }),
    )
    .await
    .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(json!({ "success": true, "event": payload.event_type })))
}
