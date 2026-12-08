//! Scheduled outbox sender.
//!
//! Processes approved, due sequence steps in order. Disabled unless
//! OUTBOX_SENDER_ENABLED=1. Each send re-checks replies, suppressions, email
//! quality, and prospect state before handing off to the email provider.

use std::sync::Arc;

use sqlx::Row;
use uuid::Uuid;

use crate::services::{email_service, outreach_outbox};
use crate::AppState;

fn render(template: &str, name: &str, company: &str, email: &str, service: &str) -> String {
    let first = name.split_whitespace().next().unwrap_or(name);
    template
        .replace("{{name}}", name)
        .replace("{{first_name}}", first)
        .replace("{{company}}", company)
        .replace("{{email}}", email)
        .replace("{{service}}", service)
}

pub fn outbox_sender_enabled() -> bool {
    std::env::var("OUTBOX_SENDER_ENABLED")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Process at most one due step. Returns true when a row was processed.
pub async fn process_due_outbox(state: &Arc<AppState>) -> Result<bool, String> {
    let row = sqlx::query(
        r#"WITH candidate AS (
             SELECT o.id
             FROM prospect_outbox o
             WHERE o.status='approved'
               AND o.channel='email'
               AND o.scheduled_for <= NOW()
               AND o.recipient_email IS NOT NULL
               AND NOT EXISTS (
                 SELECT 1 FROM prospect_outbox p
                 WHERE p.batch_id=o.batch_id
                   AND p.prospect_id=o.prospect_id
                   AND p.sequence_id IS NOT DISTINCT FROM o.sequence_id
                   AND p.step_number < o.step_number
                   AND p.status NOT IN ('sent','skipped','replied','opted_out','bounced')
               )
             ORDER BY o.scheduled_for ASC, o.created_at ASC
             FOR UPDATE SKIP LOCKED
             LIMIT 1
           )
           UPDATE prospect_outbox o
           SET status='sending', updated_at=NOW()
           FROM candidate c
           WHERE o.id=c.id
           RETURNING o.id, o.prospect_id, o.recipient_email, o.sequence_id,
                     o.step_number, o.batch_id"#,
    )
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| format!("outbox claim failed: {e}"))?;

    let Some(row) = row else { return Ok(false) };
    let outbox_id: Uuid = row.get("id");
    let prospect_id: Uuid = row.get("prospect_id");
    let email: String = row.get("recipient_email");
    let sequence_id: Option<Uuid> = row.get("sequence_id");
    let step_number: i32 = row.get("step_number");

    if let Some(reason) = outreach_outbox::check_recipient(&state.db_pool, prospect_id, &email)
        .await
        .map_err(|e| format!("recipient check failed: {e}"))?
    {
        let _ = sqlx::query(
            "UPDATE prospect_outbox SET status='skipped', error_message=$1, updated_at=NOW() WHERE id=$2",
        )
        .bind(reason)
        .bind(outbox_id)
        .execute(&state.db_pool)
        .await;
        return Ok(true);
    }

    let prospect = sqlx::query(
        "SELECT display_name, company_name, email_script, service_type FROM prospects WHERE id=$1",
    )
    .bind(prospect_id)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| format!("prospect load failed: {e}"))?;
    let Some(prospect) = prospect else {
        let _ = sqlx::query(
            "UPDATE prospect_outbox SET status='failed', error_message='prospect not found', updated_at=NOW() WHERE id=$1",
        )
        .bind(outbox_id)
        .execute(&state.db_pool)
        .await;
        return Ok(true);
    };
    let name: String = prospect.get("display_name");
    let company: String = prospect
        .get::<Option<String>, _>("company_name")
        .unwrap_or_else(|| name.clone());
    let service: String = prospect
        .get::<Option<String>, _>("service_type")
        .unwrap_or_else(|| "video".to_string());

    let step = if let Some(sequence_id) = sequence_id {
        sqlx::query(
            "SELECT subject_template, body_template FROM prospect_sequence_steps \
             WHERE sequence_id=$1 AND step_number=$2 AND active=true",
        )
        .bind(sequence_id)
        .bind(step_number)
        .fetch_optional(&state.db_pool)
        .await
        .map_err(|e| format!("sequence step load failed: {e}"))?
    } else {
        None
    };

    let (subject, body) = if let Some(step) = step {
        let subject = step
            .get::<Option<String>, _>("subject_template")
            .unwrap_or_else(|| "Quick question about {{company}}".to_string());
        let body = step.get::<String, _>("body_template");
        (
            render(&subject, &name, &company, &email, &service),
            render(&body, &name, &company, &email, &service),
        )
    } else {
        let script: Option<String> = prospect.get("email_script");
        let Some(script) = script.filter(|value| !value.trim().is_empty()) else {
            let _ = sqlx::query(
                "UPDATE prospect_outbox SET status='failed', error_message='no sequence step or email_script', updated_at=NOW() WHERE id=$1",
            )
            .bind(outbox_id)
            .execute(&state.db_pool)
            .await;
            return Ok(true);
        };
        // Existing scripts already contain their own subject line.
        let mut lines = script.lines();
        let first = lines.next().unwrap_or("Quick question").trim();
        let subject = first
            .trim_start_matches("Subject:")
            .trim()
            .trim_matches('"')
            .to_string();
        let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
        (subject, body)
    };

    if body.trim().is_empty() {
        let _ = sqlx::query(
            "UPDATE prospect_outbox SET status='failed', error_message='empty email body', updated_at=NOW() WHERE id=$1",
        )
        .bind(outbox_id)
        .execute(&state.db_pool)
        .await;
        return Ok(true);
    }

    match email_service::send_email(
        &email,
        &subject,
        &body,
        None,
        Some(&state.db_pool),
        Some(prospect_id),
        Some("support"),
    )
    .await
    {
        Ok((message_id, log_id)) => {
            let _ = outreach_outbox::mark_sent(
                &state.db_pool,
                outbox_id,
                &message_id,
                log_id,
            )
            .await;
            let _ = sqlx::query(
                "UPDATE prospects SET contact_status='contacted', updated_at=NOW() WHERE id=$1",
            )
            .bind(prospect_id)
            .execute(&state.db_pool)
            .await;
            tracing::info!(
                "📬 outbox step {step_number} sent for prospect {prospect_id} ({message_id})"
            );
        }
        Err(e) => {
            let _ = outreach_outbox::mark_failed(&state.db_pool, outbox_id, &e).await;
            tracing::warn!("outbox send failed for {prospect_id}: {e}");
        }
    }

    Ok(true)
}
