//! Sellbird-inspired outbound state machine.
//!
//! Everything that sends a prospect email must pass `prepare_send` first. The
//! gate checks the durable outbox, replies, opt-outs, bounces, email quality,
//! and prospect/batch state, then records the send result.

use sqlx::PgPool;
use uuid::Uuid;

use crate::services::email_quality;

const NIL_BATCH: Uuid = Uuid::nil();

#[derive(Debug, Clone)]
pub struct SendDecision {
    pub allowed: bool,
    pub reason: String,
    pub outbox_id: Uuid,
    pub status: String,
}

impl SendDecision {
    fn blocked(outbox_id: Uuid, status: &str, reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason: reason.into(),
            outbox_id,
            status: status.to_string(),
        }
    }
}

fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// Check every suppression/quality/state rule and ensure the outbox row exists.
///
/// `auto_approve` is true for an explicit admin send and for full-mode batches.
/// A false value leaves a new row in `pending_review`, which is what the future
/// review UI will use before a sequence step is released.
pub async fn prepare_send(
    pool: &PgPool,
    batch_id: Option<Uuid>,
    prospect_id: Uuid,
    email: &str,
    auto_approve: bool,
) -> Result<SendDecision, String> {
    let email = normalize_email(email);
    if email.is_empty() {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "blocked",
            "recipient email is empty",
        ));
    }

    let quality = email_quality::classify_email(&email);
    if !quality.is_sendable() {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "blocked",
            format!("email_quality: {}", quality.as_str()),
        ));
    }

    // Exact address, plus domain-wide suppressions stored as `*@domain.com`
    // or `@domain.com`. This honors "remove every address at this company".
    let suppressed: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM outreach_suppressions \
         WHERE lower(email) = lower($1) \
            OR lower(email) = concat('*@', split_part(lower($1), '@', 2)) \
            OR lower(email) = concat('@', split_part(lower($1), '@', 2)) \
         LIMIT 1",
    )
    .bind(&email)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("suppression check failed: {e}"))?;
    if let Some(reason) = suppressed {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "suppressed",
            format!("email is suppressed ({reason})"),
        ));
    }

    let has_reply: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM email_replies WHERE prospect_id = $1 LIMIT 1)",
    )
    .bind(prospect_id)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("reply check failed: {e}"))?;
    if has_reply {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "replied",
            "prospect has already replied; sequence stopped",
        ));
    }

    let prospect: Option<(Option<String>, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT contact_status, contact_enrichment FROM prospects WHERE id = $1",
    )
    .bind(prospect_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("prospect check failed: {e}"))?;

    let Some((contact_status, enrichment)) = prospect else {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "blocked",
            "prospect not found",
        ));
    };

    let status = contact_status.unwrap_or_default();
    if status == "skipped" || status == "replied" || status == "opted_out" {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "blocked",
            format!("prospect contact_status is {status}"),
        ));
    }
    let is_competitor = enrichment
        .as_ref()
        .and_then(|value| value.get("competitor"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if is_competitor {
        return Ok(SendDecision::blocked(
            Uuid::nil(),
            "blocked",
            "prospect is a competitor",
        ));
    }

    if let Some(batch_id) = batch_id {
        let batch_status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM prospect_outreach_batches WHERE id = $1",
        )
        .bind(batch_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("batch check failed: {e}"))?;
        if let Some(batch_status) = batch_status {
            if batch_status != "processing" {
                return Ok(SendDecision::blocked(
                    Uuid::nil(),
                    "blocked",
                    format!("batch is {batch_status}"),
                ));
            }
        }
    }

    let outbox_batch = batch_id.unwrap_or(NIL_BATCH);
    if let Some((outbox_id, outbox_status)) = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, status FROM prospect_outbox \
         WHERE batch_id = $1 AND prospect_id = $2 AND step_number = 1",
    )
    .bind(outbox_batch)
    .bind(prospect_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("outbox lookup failed: {e}"))?
    {
        match outbox_status.as_str() {
            "approved" => {
                return Ok(SendDecision {
                    allowed: true,
                    reason: String::new(),
                    outbox_id,
                    status: outbox_status,
                });
            }
            "pending_review" if auto_approve => {
                sqlx::query(
                    "UPDATE prospect_outbox SET status='approved', updated_at=NOW() WHERE id=$1",
                )
                .bind(outbox_id)
                .execute(pool)
                .await
                .map_err(|e| format!("outbox approve failed: {e}"))?;
                return Ok(SendDecision {
                    allowed: true,
                    reason: String::new(),
                    outbox_id,
                    status: "approved".to_string(),
                });
            }
            "failed" if auto_approve => {
                sqlx::query(
                    "UPDATE prospect_outbox SET status='approved', error_message=NULL, \
                     updated_at=NOW() WHERE id=$1",
                )
                .bind(outbox_id)
                .execute(pool)
                .await
                .map_err(|e| format!("outbox retry failed: {e}"))?;
                return Ok(SendDecision {
                    allowed: true,
                    reason: String::new(),
                    outbox_id,
                    status: "approved".to_string(),
                });
            }
            "sending" => {
                return Ok(SendDecision::blocked(
                    outbox_id,
                    "sending",
                    "outbox row is already sending",
                ));
            }
            "sent" => {
                return Ok(SendDecision::blocked(
                    outbox_id,
                    "sent",
                    "step already sent",
                ));
            }
            "replied" | "opted_out" | "bounced" | "skipped" => {
                return Ok(SendDecision::blocked(
                    outbox_id,
                    &outbox_status,
                    format!("outbox status is {outbox_status}"),
                ));
            }
            "pending_review" => {
                return Ok(SendDecision::blocked(
                    outbox_id,
                    "pending_review",
                    "outbox step is waiting for review",
                ));
            }
            _ => {
                return Ok(SendDecision::blocked(
                    outbox_id,
                    &outbox_status,
                    format!("outbox status is {outbox_status}"),
                ));
            }
        }
    }

    let initial_status = if auto_approve {
        "approved"
    } else {
        "pending_review"
    };
    let outbox_id: Uuid = sqlx::query_scalar(
        "INSERT INTO prospect_outbox \
         (batch_id, prospect_id, step_number, channel, recipient_email, status) \
         VALUES ($1, $2, 1, 'email', $3, $4) \
         RETURNING id",
    )
    .bind(outbox_batch)
    .bind(prospect_id)
    .bind(&email)
    .bind(initial_status)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("outbox insert failed: {e}"))?;

    Ok(SendDecision {
        allowed: true,
        reason: String::new(),
        outbox_id,
        status: initial_status.to_string(),
    })
}

/// Recipient-level checks shared by the scheduled sender.
/// Returns Some(reason) when the send must be blocked.
pub async fn check_recipient(
    pool: &PgPool,
    prospect_id: Uuid,
    email: &str,
) -> Result<Option<String>, String> {
    let email = normalize_email(email);
    if email.is_empty() {
        return Ok(Some("recipient email is empty".to_string()));
    }
    let quality = email_quality::classify_email(&email);
    if !quality.is_sendable() {
        return Ok(Some(format!("email_quality: {}", quality.as_str())));
    }
    if let Some(reason) = sqlx::query_scalar::<_, String>(
        "SELECT reason FROM outreach_suppressions \
         WHERE lower(email)=lower($1) \
            OR lower(email)=concat('*@', split_part(lower($1), '@', 2)) \
            OR lower(email)=concat('@', split_part(lower($1), '@', 2)) \
         LIMIT 1",
    )
    .bind(&email)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("suppression check failed: {e}"))?
    {
        return Ok(Some(format!("suppressed: {reason}")));
    }
    let has_reply: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM email_replies WHERE prospect_id=$1 LIMIT 1)",
    )
    .bind(prospect_id)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("reply check failed: {e}"))?;
    if has_reply {
        return Ok(Some("prospect has already replied".to_string()));
    }
    let row: Option<(Option<String>, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT contact_status, contact_enrichment FROM prospects WHERE id=$1",
    )
    .bind(prospect_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("prospect check failed: {e}"))?;
    let Some((status, enrichment)) = row else {
        return Ok(Some("prospect not found".to_string()));
    };
    let status = status.unwrap_or_default();
    if matches!(status.as_str(), "skipped" | "replied" | "opted_out") {
        return Ok(Some(format!("prospect contact_status is {status}")));
    }
    let competitor = enrichment
        .as_ref()
        .and_then(|value| value.get("competitor"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if competitor {
        return Ok(Some("prospect is a competitor".to_string()));
    }
    Ok(None)
}

pub async fn mark_sending(pool: &PgPool, outbox_id: Uuid) -> Result<(), String> {
    sqlx::query(
        "UPDATE prospect_outbox SET status='sending', error_message=NULL, \
         updated_at=NOW() WHERE id=$1",
    )
    .bind(outbox_id)
    .execute(pool)
    .await
    .map_err(|e| format!("outbox mark sending failed: {e}"))?;
    Ok(())
}

pub async fn mark_sent(
    pool: &PgPool,
    outbox_id: Uuid,
    provider_message_id: &str,
    email_log_id: Option<Uuid>,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE prospect_outbox \
         SET status='sent', sent_at=NOW(), provider_message_id=$1, \
             email_log_id=$2, error_message=NULL, updated_at=NOW() \
         WHERE id=$3",
    )
    .bind(provider_message_id)
    .bind(email_log_id)
    .bind(outbox_id)
    .execute(pool)
    .await
    .map_err(|e| format!("outbox mark sent failed: {e}"))?;
    Ok(())
}

pub async fn mark_failed(pool: &PgPool, outbox_id: Uuid, error: &str) -> Result<(), String> {
    sqlx::query(
        "UPDATE prospect_outbox SET status='failed', error_message=$1, \
         updated_at=NOW() WHERE id=$2",
    )
    .bind(error)
    .bind(outbox_id)
    .execute(pool)
    .await
    .map_err(|e| format!("outbox mark failed failed: {e}"))?;
    Ok(())
}

pub async fn approve(pool: &PgPool, outbox_id: Uuid) -> Result<(), String> {
    sqlx::query(
        "UPDATE prospect_outbox SET status='approved', error_message=NULL, \
         updated_at=NOW() WHERE id=$1 AND status='pending_review'",
    )
    .bind(outbox_id)
    .execute(pool)
    .await
    .map_err(|e| format!("outbox approve failed: {e}"))?;
    Ok(())
}

pub async fn add_suppression(
    pool: &PgPool,
    email: &str,
    reason: &str,
    source: &str,
    prospect_id: Option<Uuid>,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO outreach_suppressions (email, reason, source, prospect_id) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT ((lower(email))) DO UPDATE \
         SET reason=EXCLUDED.reason, source=EXCLUDED.source, \
             prospect_id=COALESCE(EXCLUDED.prospect_id, outreach_suppressions.prospect_id), \
             updated_at=NOW()",
    )
    .bind(normalize_email(email))
    .bind(reason)
    .bind(source)
    .bind(prospect_id)
    .execute(pool)
    .await
    .map_err(|e| format!("suppression insert failed: {e}"))?;
    Ok(())
}

pub async fn record_reply(
    pool: &PgPool,
    outbox_id: Option<Uuid>,
    prospect_id: Uuid,
    from_email: &str,
    subject: &str,
    body: &str,
    provider_message_id: Option<&str>,
) -> Result<(), String> {
    if let Some(message_id) = provider_message_id {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM email_replies WHERE provider_message_id=$1)",
        )
        .bind(message_id)
        .fetch_one(pool)
        .await
        .map_err(|e| format!("reply dedupe check failed: {e}"))?;
        if exists {
            return Ok(());
        }
    }

    sqlx::query(
        "INSERT INTO email_replies \
         (outbox_id, prospect_id, from_email, subject, body, provider_message_id) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(outbox_id)
    .bind(prospect_id)
    .bind(from_email)
    .bind(subject)
    .bind(body)
    .bind(provider_message_id)
    .execute(pool)
    .await
    .map_err(|e| format!("reply insert failed: {e}"))?;

    if let Some(outbox_id) = outbox_id {
        sqlx::query(
            "UPDATE prospect_outbox SET status='replied', replied_at=NOW(), \
             updated_at=NOW() WHERE id=$1",
        )
        .bind(outbox_id)
        .execute(pool)
        .await
        .map_err(|e| format!("outbox reply update failed: {e}"))?;
    }

    sqlx::query(
        "UPDATE prospects SET contact_status='replied', updated_at=NOW() WHERE id=$1",
    )
    .bind(prospect_id)
    .execute(pool)
    .await
    .map_err(|e| format!("prospect reply update failed: {e}"))?;

    Ok(())
}

pub async fn record_email_event(
    pool: &PgPool,
    outbox_id: Option<Uuid>,
    prospect_id: Option<Uuid>,
    event_type: &str,
    provider_message_id: Option<&str>,
    payload: serde_json::Value,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO email_events \
         (outbox_id, prospect_id, event_type, provider_message_id, payload) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(outbox_id)
    .bind(prospect_id)
    .bind(event_type)
    .bind(provider_message_id)
    .bind(payload)
    .execute(pool)
    .await
    .map_err(|e| format!("email event insert failed: {e}"))?;

    if event_type == "bounced" || event_type == "complained" {
        let outbox = if let Some(outbox_id) = outbox_id {
            sqlx::query_as::<_, (Option<String>, Option<Uuid>)>(
                "SELECT recipient_email, prospect_id FROM prospect_outbox WHERE id=$1",
            )
            .bind(outbox_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        if let Some(outbox_id) = outbox_id {
            sqlx::query(
                "UPDATE prospect_outbox SET status='bounced', bounced_at=NOW(), \
                 updated_at=NOW() WHERE id=$1",
            )
            .bind(outbox_id)
            .execute(pool)
            .await
            .map_err(|e| format!("outbox bounce update failed: {e}"))?;
        }

        if let Some((Some(email), Some(pid))) = outbox {
            let reason = if event_type == "complained" {
                "complaint"
            } else {
                "bounce"
            };
            add_suppression(pool, &email, reason, "provider_event", Some(pid)).await?;
        }
    }

    Ok(())
}
