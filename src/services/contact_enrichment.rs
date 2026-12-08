//! ScrapeGraphAI-backed public contact enrichment.
//!
//! Writes candidates into `contact_enrichment` with provenance and email-quality
//! labels. It never claims a mailbox was verified and does not use Instagram
//! login walls: IG leads need an external website/Linktree to enrich.

use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::services::email_enrichment;
use crate::services::email_quality::{classify_email, EmailQuality};
use crate::services::scrapegraph_client;

fn best_email(profile: &Value) -> Option<(String, EmailQuality, String, String)> {
    let mut best: Option<(String, EmailQuality, String, String)> = None;
    let Some(items) = profile.get("public_emails").and_then(|v| v.as_array()) else {
        return None;
    };
    for item in items {
        let email = item.get("email").and_then(|v| v.as_str()).unwrap_or("");
        let quality = classify_email(email);
        if !quality.is_sendable() {
            continue;
        }
        let source = item
            .get("source_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let label = item
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if best
            .as_ref()
            .map(|(_, current, _, _)| quality > *current)
            .unwrap_or(true)
        {
            best = Some((email.to_string(), quality, source, label));
        }
    }
    best
}

fn social_handle(profile: &Value, platform: &str) -> Option<String> {
    profile
        .get("socials")
        .and_then(|v| v.as_array())
        .and_then(|items| {
            items.iter().find(|item| {
                item.get("platform")
                    .and_then(|v| v.as_str())
                    .map(|value| value.eq_ignore_ascii_case(platform))
                    .unwrap_or(false)
            })
        })
        .and_then(|item| item.get("handle").and_then(|v| v.as_str()))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn social_url(profile: &Value, platform: &str) -> Option<String> {
    profile
        .get("socials")
        .and_then(|v| v.as_array())
        .and_then(|items| {
            items.iter().find(|item| {
                item.get("platform")
                    .and_then(|v| v.as_str())
                    .map(|value| value.eq_ignore_ascii_case(platform))
                    .unwrap_or(false)
            })
        })
        .and_then(|item| item.get("url").and_then(|v| v.as_str()))
        .map(|value| value.trim().to_string())
        .filter(|value| value.starts_with("http"))
}

fn candidate_json(profile: &Value) -> (Vec<Value>, Value, Vec<Value>) {
    let mut emails: Vec<Value> = Vec::new();
    let mut candidates: Vec<Value> = Vec::new();
    if let Some(items) = profile.get("public_emails").and_then(|v| v.as_array()) {
        for item in items {
            let email = item.get("email").and_then(|v| v.as_str()).unwrap_or("");
            let quality = classify_email(email);
            let candidate = json!({
                "email": email,
                "quality": quality.as_str(),
                "source_url": item.get("source_url").cloned().unwrap_or(Value::Null),
                "role": item.get("role").cloned().unwrap_or(Value::Null),
                "context": item.get("context").cloned().unwrap_or(Value::Null),
                "sendable": quality.is_sendable(),
            });
            candidates.push(candidate.clone());
            emails.push(candidate);
        }
    }
    let socials = profile
        .get("socials")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    (emails, json!(candidates), socials)
}

/// Enrich one prospect and persist the candidates with provenance.
pub async fn enrich_prospect(pool: &PgPool, prospect_id: Uuid) -> Result<Value, String> {
    let row = sqlx::query(
        "SELECT display_name, external_url, platform_url, business_email, \
                instagram_handle, twitter_handle, linkedin_url, contact_enrichment \
         FROM prospects WHERE id = $1",
    )
    .bind(prospect_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("prospect load failed: {e}"))?
    .ok_or_else(|| "prospect not found".to_string())?;

    let display_name: String = row.get("display_name");
    let current_email: Option<String> = row.get("business_email");
    let current_quality = current_email
        .as_deref()
        .map(classify_email)
        .unwrap_or(EmailQuality::Invalid);
    let url = [row.get::<Option<String>, _>("external_url"), row.get::<Option<String>, _>("platform_url")]
        .into_iter()
        .flatten()
        .find(|value| value.starts_with("http://") || value.starts_with("https://"))
        .ok_or_else(|| "prospect has no public website URL".to_string())?;

    let result = scrapegraph_client::extract_contacts(&url, 8, false).await?;
    let profile = result
        .get("profile")
        .cloned()
        .ok_or_else(|| "ScrapeGraph returned no profile".to_string())?;

    let best = best_email(&profile);
    let mx_valid = if let Some((email, _, _, _)) = &best {
        let domain = email
            .rsplit_once('@')
            .map(|(_, domain)| domain.to_string())
            .unwrap_or_default();
        email_enrichment::mx_valid(&domain).await
    } else {
        false
    };

    let (_emails, email_candidates, socials) = candidate_json(&profile);
    let enriched_at = chrono::Utc::now().to_rfc3339();
    let needs_contact = best.is_none()
        && profile
            .get("contact_form_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        && socials.is_empty();

    let enrichment = json!({
        "scrapegraph": {
            "url": url.clone(),
            "profile": profile.clone(),
            "enriched_at": enriched_at,
        },
        "email_candidates": email_candidates.clone(),
        "social_candidates": socials.clone(),
        "email_quality": best.as_ref().map(|(_, q, _, _)| q.as_str()).unwrap_or("none"),
        "email_source": best.as_ref().map(|(_, _, source, _)| source.clone()).unwrap_or_default(),
        "email_role": best.as_ref().map(|(_, _, _, role)| role.clone()).unwrap_or_default(),
        "mx_valid": mx_valid,
        "needs_contact": needs_contact,
        "contact_channel": if best.is_some() { "email" } else if !socials.is_empty() { "social" } else { "form_or_linkedin" },
    });

    let chosen_email = if current_quality.is_sendable() {
        None
    } else {
        best.as_ref().map(|(email, _, _, _)| email.clone())
    };
    let instagram = social_handle(&profile, "instagram");
    let twitter = social_handle(&profile, "x");
    let linkedin = social_url(&profile, "linkedin");

    sqlx::query(
        "UPDATE prospects SET \
             business_email = COALESCE($1, business_email), \
             instagram_handle = COALESCE(instagram_handle, $2), \
             twitter_handle = COALESCE(twitter_handle, $3), \
             linkedin_url = COALESCE(linkedin_url, $4), \
             contact_enrichment = COALESCE(contact_enrichment, '{}'::jsonb) || $5::jsonb, \
             updated_at = NOW() \
         WHERE id = $6",
    )
    .bind(chosen_email)
    .bind(instagram)
    .bind(twitter)
    .bind(linkedin)
    .bind(&enrichment)
    .bind(prospect_id)
    .execute(pool)
    .await
    .map_err(|e| format!("prospect enrichment update failed: {e}"))?;

    Ok(json!({
        "success": true,
        "prospect": display_name,
        "url": url,
        "email": best.as_ref().map(|(email, _, _, _)| email.clone()),
        "email_quality": best.as_ref().map(|(_, q, _, _)| q.as_str()),
        "mx_valid": mx_valid,
        "socials": socials,
        "contact_form_url": profile.get("contact_form_url").cloned().unwrap_or(Value::Null),
        "needs_contact": needs_contact,
        "candidates": email_candidates.as_array().map(|a| a.len()).unwrap_or(0),
    }))
}

/// Enrich one Instagram lead from its external website/Linktree.
pub async fn enrich_instagram_lead(pool: &PgPool, lead_id: Uuid) -> Result<Value, String> {
    let row = sqlx::query(
        "SELECT username, external_url, email, contact_enrichment FROM instagram_leads WHERE id = $1",
    )
    .bind(lead_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("lead load failed: {e}"))?
    .ok_or_else(|| "instagram lead not found".to_string())?;

    let username: String = row.get("username");
    let url = row
        .get::<Option<String>, _>("external_url")
        .filter(|value| value.starts_with("http://") || value.starts_with("https://"))
        .ok_or_else(|| "lead has no external website/Linktree; Instagram-only enrichment is not supported".to_string())?;

    let result = scrapegraph_client::extract_contacts(&url, 8, false).await?;
    let profile = result
        .get("profile")
        .cloned()
        .ok_or_else(|| "ScrapeGraph returned no profile".to_string())?;
    let best = best_email(&profile);
    let (_emails, email_candidates, socials) = candidate_json(&profile);
    let enriched_at = chrono::Utc::now().to_rfc3339();
    let enrichment = json!({
        "scrapegraph": {
            "url": url.clone(),
            "profile": profile.clone(),
            "enriched_at": enriched_at,
        },
        "email_candidates": email_candidates.clone(),
        "social_candidates": socials.clone(),
        "email_quality": best.as_ref().map(|(_, q, _, _)| q.as_str()).unwrap_or("none"),
        "email_source": best.as_ref().map(|(_, _, source, _)| source.clone()).unwrap_or_default(),
        "needs_contact": best.is_none(),
    });

    let current_email: Option<String> = row.get("email");
    let current_quality = current_email
        .as_deref()
        .map(classify_email)
        .unwrap_or(EmailQuality::Invalid);
    let chosen_email = if current_quality.is_sendable() {
        None
    } else {
        best.as_ref().map(|(email, _, _, _)| email.clone())
    };

    sqlx::query(
        "UPDATE instagram_leads SET \
             email = COALESCE($1, email), \
             contact_enrichment = COALESCE(contact_enrichment, '{}'::jsonb) || $2::jsonb, \
             updated_at = NOW() \
         WHERE id = $3",
    )
    .bind(chosen_email)
    .bind(&enrichment)
    .bind(lead_id)
    .execute(pool)
    .await
    .map_err(|e| format!("lead enrichment update failed: {e}"))?;

    Ok(json!({
        "success": true,
        "username": username,
        "url": url,
        "email": best.as_ref().map(|(email, _, _, _)| email.clone()),
        "email_quality": best.as_ref().map(|(_, q, _, _)| q.as_str()),
        "socials": socials,
        "needs_contact": best.is_none(),
        "candidates": email_candidates.as_array().map(|a| a.len()).unwrap_or(0),
    }))
}
