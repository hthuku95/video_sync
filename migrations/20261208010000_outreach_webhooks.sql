-- Provider webhook dedupe: inbound replies may be retried by the provider.
ALTER TABLE email_replies
    ADD COLUMN IF NOT EXISTS provider_message_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS uq_email_replies_provider_message
    ON email_replies(provider_message_id)
    WHERE provider_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_email_events_provider_message
    ON email_events(provider_message_id)
    WHERE provider_message_id IS NOT NULL;
