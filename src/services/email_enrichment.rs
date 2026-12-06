//! Render-native contact enrichment.
//!
//! Render blocks outbound SMTP port 25 on every plan, so this module does the
//! part that is still possible: crawl the organisation's own published pages,
//! extract addresses, classify them, and validate the domain's MX records via
//! DNS-over-HTTPS (port 443). It never claims a mailbox exists; it labels
//! provenance and confidence so the sender can decide.

use crate::services::email_quality::{classify_email, EmailQuality};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ContactCandidate {
    pub email: String,
    pub quality: EmailQuality,
    pub source: String,
    pub confidence: f32,
    pub mx_valid: bool,
}

const PATHS: &[&str] = &["", "/contact", "/about", "/team", "/partners"];
const DISPOSABLE_DOMAINS: &[&str] = &[
    "mailinator.com",
    "guerrillamail.com",
    "10minutemail.com",
    "tempmail.com",
    "yopmail.com",
    "sharklasers.com",
    "trashmail.com",
    "getnada.com",
    "dispostable.com",
    "maildrop.cc",
    "throwawaymail.com",
];
const SOCIAL_OR_TEST: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "instagram.com",
    "tiktok.com",
    "twitter.com",
    "x.com",
    "twitch.tv",
    "facebook.com",
    "linkedin.com",
    "example.com",
    "example.org",
];

fn is_social_or_test(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    SOCIAL_OR_TEST.iter().any(|domain| lower.contains(domain))
}

fn normalize_obfuscated(text: &str) -> String {
    let mut out = text
        .replace("&#64;", "@")
        .replace("&#46;", ".")
        .replace("&commat;", "@");
    for (pattern, replacement) in [
        (" [at] ", "@"),
        ("[at]", "@"),
        ("(at)", "@"),
        (" [dot] ", "."),
        ("[dot]", "."),
        ("(dot)", "."),
        ("&#64", "@"),
    ] {
        out = out.replace(pattern, replacement);
    }
    out
}

fn decode_cfemail(hex_value: &str) -> Option<String> {
    let bytes = hex::decode(hex_value).ok()?;
    let key = *bytes.first()?;
    let decoded: Vec<u8> = bytes[1..].iter().map(|byte| byte ^ key).collect();
    String::from_utf8(decoded).ok()
}

fn extract_emails(html: &str) -> Vec<String> {
    let mut found: HashSet<String> = HashSet::new();

    if let Ok(re) = regex::Regex::new(r#"(?i)mailto:([^"'?>\s]+)"#) {
        for cap in re.captures_iter(html) {
            if let Some(value) = cap.get(1) {
                found.insert(value.as_str().to_string());
            }
        }
    }
    if let Ok(re) = regex::Regex::new(r#"(?i)data-cfemail\s*=\s*["']([0-9a-f]+)["']"#) {
        for cap in re.captures_iter(html) {
            if let Some(decoded) = decode_cfemail(&cap[1]) {
                found.insert(decoded);
            }
        }
    }
    if let Ok(re) = regex::Regex::new(r#"(?i)"email"\s*:\s*"([^"]+)""#) {
        for cap in re.captures_iter(html) {
            if let Some(value) = cap.get(1) {
                found.insert(value.as_str().to_string());
            }
        }
    }
    let normalized = normalize_obfuscated(html);
    if let Ok(re) = regex::Regex::new(r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b") {
        for matched in re.find_iter(&normalized) {
            found.insert(matched.as_str().to_string());
        }
    }

    found
        .into_iter()
        .map(|raw| {
            raw.trim()
                .trim_matches(|c: char| ",.;:()[]{}<>\"'".contains(c))
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .filter(|email| !email.is_empty() && email.len() <= 254)
        .collect()
}

fn confidence_for(quality: EmailQuality, path: &str) -> f32 {
    let base: f32 = match quality {
        EmailQuality::Role => 0.95,
        EmailQuality::Personal => 0.9,
        EmailQuality::Generic => 0.8,
        _ => 0.0,
    };
    // A homepage address is slightly weaker evidence than a contact/team page.
    if path.is_empty() {
        (base - 0.1).max(0.0)
    } else {
        base
    }
}

/// Validate that the domain publishes MX records. Uses DNS-over-HTTPS on 443,
/// which Render permits. Returns false for NXDOMAIN, disposable domains, and
/// domains with no MX answer.
pub async fn mx_valid(domain: &str) -> bool {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty()
        || !domain.contains('.')
        || DISPOSABLE_DOMAINS
            .iter()
            .any(|blocked| domain == *blocked || domain.ends_with(&format!(".{blocked}")))
    {
        return false;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent("VideoSyncContactEnrichment/1.0")
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    let urls = [
        format!("https://cloudflare-dns.com/dns-query?name={domain}&type=MX"),
        format!("https://dns.google/resolve?name={domain}&type=MX"),
    ];
    for url in urls {
        let Ok(response) = client
            .get(&url)
            .header("Accept", "application/dns-json")
            .send()
            .await
        else {
            continue;
        };
        let Ok(json) = response.json::<Value>().await else {
            continue;
        };
        let status = json.get("Status").and_then(|v| v.as_u64()).unwrap_or(0);
        if status != 0 {
            return false;
        }
        if let Some(answers) = json.get("Answer").and_then(|v| v.as_array()) {
            if answers
                .iter()
                .any(|answer| answer.get("type").and_then(|v| v.as_u64()) == Some(15))
            {
                return true;
            }
        }
        return false;
    }
    false
}

/// Crawl the organisation's published pages and return ranked, MX-valid,
/// sendable candidates. An empty result means "no published contact found";
/// callers should fall back to a form/LinkedIn rather than guessing.
pub async fn find_published_emails(
    base_url: &str,
    timeout_secs: u64,
    total_budget_secs: u64,
) -> Vec<ContactCandidate> {
    let base_url = base_url.trim();
    if base_url.is_empty() || is_social_or_test(base_url) {
        return Vec::new();
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs.max(3)))
        .user_agent("Mozilla/5.0 (compatible; VideoSyncContactEnrichment/1.0)")
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
    {
        Ok(client) => client,
        Err(_) => return Vec::new(),
    };
    let base = base_url
        .split('?')
        .next()
        .unwrap_or(base_url)
        .trim_end_matches('/');

    let started = Instant::now();
    let mut by_email: HashMap<String, ContactCandidate> = HashMap::new();
    for path in PATHS {
        if started.elapsed() > Duration::from_secs(total_budget_secs.max(5)) {
            break;
        }
        let url = format!("{base}{path}");
        let Ok(response) = client.get(&url).send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(bytes) = response.bytes().await else {
            continue;
        };
        let html = String::from_utf8_lossy(&bytes[..bytes.len().min(2_000_000)]);
        for email in extract_emails(&html) {
            let quality = classify_email(&email);
            if !quality.is_sendable() {
                continue;
            }
            let confidence = confidence_for(quality, path);
            let candidate = ContactCandidate {
                email: email.clone(),
                quality,
                source: format!("published:{url}"),
                confidence,
                mx_valid: false,
            };
            match by_email.get(&email) {
                Some(existing)
                    if existing.quality > quality
                        || (existing.quality == quality
                            && existing.confidence >= confidence) => {}
                _ => {
                    by_email.insert(email, candidate);
                }
            }
        }
    }

    let mut candidates: Vec<ContactCandidate> = by_email.into_values().collect();
    candidates.sort_by(|a, b| {
        b.quality
            .cmp(&a.quality)
            .then_with(|| {
                b.confidence
                    .partial_cmp(&a.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.email.cmp(&b.email))
    });

    for candidate in candidates.iter_mut().take(5) {
        let domain = candidate
            .email
            .rsplit_once('@')
            .map(|(_, domain)| domain)
            .unwrap_or("");
        candidate.mx_valid = mx_valid(domain).await;
        if !candidate.mx_valid {
            candidate.confidence = 0.0;
        }
    }
    candidates.retain(|candidate| candidate.mx_valid);
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_mailto_plain_and_cloudflare_addresses() {
        // key 0x9b + XOR-encoded bytes for "a@b.co"
        let cf = "data-cfemail=\"9bfadbf9b5f8f4\"";
        let html = format!(
            "mailto:Founder@Example.com contact@site.example {cf} plain hello@site.example"
        );
        let emails = extract_emails(&html);
        assert!(emails.iter().any(|e| e == "founder@example.com"));
        assert!(emails.iter().any(|e| e == "contact@site.example"));
        assert!(emails.iter().any(|e| e == "hello@site.example"));
        assert!(emails.iter().any(|e| e == "a@b.co"));
    }

    #[test]
    fn classifies_support_out_of_candidates() {
        assert!(!classify_email("support@site.example").is_sendable());
        assert!(classify_email("founder@site.example").is_sendable());
    }

    #[test]
    fn skips_social_and_test_urls() {
        assert!(is_social_or_test("https://youtube.com/channel/abc"));
        assert!(is_social_or_test("https://example.com/revenue"));
        assert!(!is_social_or_test("https://bubble.io"));
    }
}
