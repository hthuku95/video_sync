//! Email quality classification for prospect/lead extraction and sending.
//!
//! Support inboxes (`support@`, ticket systems) are not sales contacts. They
//! either open a ticket or bounce the message. Extraction should prefer a
//! named/role address and must never promote a support inbox to
//! `business_email`; sending must refuse one even if it slipped through.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EmailQuality {
    Invalid = 0,
    Support = 1,
    Generic = 2,
    Personal = 3,
    Role = 4,
}

impl EmailQuality {
    pub fn as_str(self) -> &'static str {
        match self {
            EmailQuality::Invalid => "invalid",
            EmailQuality::Support => "support",
            EmailQuality::Generic => "generic",
            EmailQuality::Personal => "personal",
            EmailQuality::Role => "role",
        }
    }

    /// Generic role inboxes are allowed but should be deprioritized. Support
    /// and invalid addresses must never be sent to.
    pub fn is_sendable(self) -> bool {
        self >= EmailQuality::Generic
    }

    pub fn is_preferred(self) -> bool {
        self >= EmailQuality::Personal
    }
}

const SUPPORT_LOCAL: &[&str] = &[
    "support",
    "help",
    "helpdesk",
    "help.desk",
    "service",
    "services",
    "billing",
    "legal",
    "privacy",
    "abuse",
    "security",
    "status",
    "noreply",
    "no-reply",
    "donotreply",
    "do-not-reply",
    "mailer-daemon",
    "postmaster",
];

const GENERIC_LOCAL: &[&str] = &[
    "info",
    "contact",
    "hello",
    "hi",
    "team",
    "office",
    "admin",
    "enquiries",
    "inquiries",
    "business",
    "general",
];

const ROLE_LOCAL: &[&str] = &[
    "founder",
    "cofounder",
    "co-founder",
    "ceo",
    "owner",
    "growth",
    "marketing",
    "sales",
    "partnerships",
    "partner",
    "bd",
    "businessdevelopment",
    "business.development",
    "press",
    "media",
    "pr",
];

const TICKET_DOMAINS: &[&str] = &[
    "service.usepylon.com",
    "usepylon.com",
    "zendesk.com",
    "freshdesk.com",
    "intercom-mail.com",
    "helpscout.com",
    "tawk.to",
    "gorgias.com",
    "kayako.com",
    "desk.com",
    "supportbee.com",
];

const INVALID_DOMAINS: &[&str] = &[
    "example.com",
    "example.org",
    "example.net",
    "invalid",
    "test",
    "localhost",
    "gmial.com",
    "gmai.com",
    "gmail.con",
    "yahoo.con",
    "hotmial.com",
    "outlok.com",
];

const FILE_EXTENSIONS: &[&str] = &["svg", "jpg", "jpeg", "png", "gif", "webp", "css", "js"];

fn has_prefix(local: &str, token: &str) -> bool {
    local == token
        || local.starts_with(&format!("{token}."))
        || local.starts_with(&format!("{token}-"))
        || local.starts_with(&format!("{token}_"))
        || local.starts_with(&format!("{token}+"))
}

fn basic_syntax_ok(email: &str) -> bool {
    if email.len() > 254 || email.contains(char::is_whitespace) || email.contains("..") {
        return false;
    }
    let Some((local, domain)) = email.rsplit_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() || local.starts_with('.') || local.ends_with('.') {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') || !domain.contains('.') {
        return false;
    }
    let allowed_local = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '\'')
    };
    let allowed_domain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
    if !local.chars().all(allowed_local) || !domain.chars().all(allowed_domain) {
        return false;
    }
    let tld = domain.rsplit('.').next().unwrap_or("");
    tld.len() >= 2 && tld.len() <= 24 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

pub fn classify_email(raw: &str) -> EmailQuality {
    // Trailing punctuation is common in scraped text: `info@site.com.`
    let email = raw
        .trim()
        .trim_matches(|c: char| ",.;:()[]{}<>\"'".contains(c))
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if email.is_empty() || !basic_syntax_ok(&email) {
        return EmailQuality::Invalid;
    }
    let Some((local, domain)) = email.rsplit_once('@') else {
        return EmailQuality::Invalid;
    };
    let tld = domain.rsplit('.').next().unwrap_or("");
    if FILE_EXTENSIONS.contains(&tld) {
        return EmailQuality::Invalid;
    }
    if INVALID_DOMAINS
        .iter()
        .any(|d| domain == *d || domain.ends_with(&format!(".{d}")))
    {
        return EmailQuality::Invalid;
    }
    if TICKET_DOMAINS
        .iter()
        .any(|d| domain == *d || domain.ends_with(&format!(".{d}")))
    {
        return EmailQuality::Support;
    }
    // Strip plus-addressing before matching the role token.
    let base = local.split('+').next().unwrap_or(local);
    if SUPPORT_LOCAL.iter().any(|t| has_prefix(base, t)) {
        return EmailQuality::Support;
    }
    if ROLE_LOCAL.iter().any(|t| has_prefix(base, t)) {
        return EmailQuality::Role;
    }
    if GENERIC_LOCAL.iter().any(|t| has_prefix(base, t)) {
        return EmailQuality::Generic;
    }
    EmailQuality::Personal
}

/// Pick the highest-quality sendable address from a list of candidates.
/// Returns `None` when every candidate is a support or invalid address.
pub fn best_email<'a, I>(candidates: I) -> Option<(String, EmailQuality)>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut best: Option<(String, EmailQuality)> = None;
    for raw in candidates {
        let quality = classify_email(raw);
        if !quality.is_sendable() {
            continue;
        }
        let normalized = raw
            .trim()
            .trim_matches(|c: char| ",.;:()[]{}<>\"'".contains(c))
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if best
            .as_ref()
            .map(|(_, current)| quality > *current)
            .unwrap_or(true)
        {
            best = Some((normalized, quality));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_support_and_ticket_inboxes() {
        assert_eq!(classify_email("support@relevanceai.com"), EmailQuality::Support);
        assert_eq!(classify_email("help@bubble.io"), EmailQuality::Support);
        assert_eq!(
            classify_email("relevanceai@service.usepylon.com"),
            EmailQuality::Support
        );
        assert_eq!(
            classify_email("help.desk.thesan.edu@gmail.com"),
            EmailQuality::Support
        );
        assert_eq!(
            classify_email("services@contractorstaffingsource.com"),
            EmailQuality::Support
        );
    }

    #[test]
    fn rejects_invalid_addresses() {
        assert_eq!(classify_email("edit_hover@3x.svg"), EmailQuality::Invalid);
        assert_eq!(classify_email("founder@example.com"), EmailQuality::Invalid);
        assert_eq!(classify_email(".@anuskaghosh.official"), EmailQuality::Invalid);
        assert_eq!(classify_email("eveswebworkspvtltd@gmial.com"), EmailQuality::Invalid);
    }

    #[test]
    fn classifies_roles_and_people() {
        assert_eq!(classify_email("founder@saas.com"), EmailQuality::Role);
        assert_eq!(classify_email("ceo@saasfounders.net"), EmailQuality::Role);
        assert_eq!(classify_email("Growth@saas.group"), EmailQuality::Role);
        assert_eq!(classify_email("partner@supabase.io"), EmailQuality::Role);
        assert_eq!(classify_email("paul@aider.chat"), EmailQuality::Personal);
        assert_eq!(classify_email("jens@tables.so"), EmailQuality::Personal);
        assert_eq!(classify_email("hello@flowiseai.com"), EmailQuality::Generic);
    }

    #[test]
    fn best_email_prefers_roles_and_skips_support() {
        let found = best_email([
            "support@relevanceai.com",
            "partner@relevanceai.com",
            "contact@relevanceai.com",
        ])
        .expect("role address");
        assert_eq!(found.0, "partner@relevanceai.com");
        assert_eq!(found.1, EmailQuality::Role);

        assert!(best_email(["support@relevanceai.com", "help@relevanceai.com"]).is_none());
    }
}
