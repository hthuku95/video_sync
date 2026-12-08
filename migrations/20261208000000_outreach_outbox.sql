-- Sellbird-inspired outbound foundation.
--
-- The existing prospect_outreach_batches/items tables are the sampling queue.
-- This layer adds the durable outbox, sequence definitions, replies, provider
-- events, and suppression list that the SendGate checks before every send.

CREATE TABLE IF NOT EXISTS prospect_sequences (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL,
    service_type VARCHAR(64),
    status VARCHAR(16) NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'paused', 'archived')),
    created_by INTEGER,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS prospect_sequence_steps (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    sequence_id UUID NOT NULL REFERENCES prospect_sequences(id) ON DELETE CASCADE,
    step_number INTEGER NOT NULL CHECK (step_number >= 1),
    delay_days INTEGER NOT NULL DEFAULT 0 CHECK (delay_days >= 0),
    channel VARCHAR(24) NOT NULL DEFAULT 'email'
        CHECK (channel IN ('email', 'x_dm', 'instagram_dm', 'linkedin')),
    subject_template TEXT,
    body_template TEXT NOT NULL DEFAULT '',
    active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (sequence_id, step_number)
);

ALTER TABLE prospect_outreach_batches
    ADD COLUMN IF NOT EXISTS sequence_id UUID
        REFERENCES prospect_sequences(id) ON DELETE SET NULL;

CREATE TABLE IF NOT EXISTS prospect_outbox (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- Nil UUID for manual/admin sends. Real batch ID for sampled batches.
    batch_id UUID NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000',
    prospect_id UUID NOT NULL REFERENCES prospects(id) ON DELETE CASCADE,
    sequence_id UUID REFERENCES prospect_sequences(id) ON DELETE SET NULL,
    step_number INTEGER NOT NULL DEFAULT 1 CHECK (step_number >= 1),
    channel VARCHAR(24) NOT NULL DEFAULT 'email'
        CHECK (channel IN ('email', 'x_dm', 'instagram_dm', 'linkedin')),
    recipient_email TEXT,
    status VARCHAR(24) NOT NULL DEFAULT 'pending_review'
        CHECK (status IN (
            'pending_review', 'approved', 'sending', 'sent', 'failed',
            'skipped', 'replied', 'opted_out', 'bounced'
        )),
    scheduled_for TIMESTAMPTZ,
    sent_at TIMESTAMPTZ,
    replied_at TIMESTAMPTZ,
    opted_out_at TIMESTAMPTZ,
    bounced_at TIMESTAMPTZ,
    provider_message_id TEXT,
    email_log_id UUID,
    error_message TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (batch_id, prospect_id, step_number)
);

CREATE INDEX IF NOT EXISTS idx_prospect_outbox_batch_status
    ON prospect_outbox(batch_id, status);
CREATE INDEX IF NOT EXISTS idx_prospect_outbox_prospect
    ON prospect_outbox(prospect_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_prospect_outbox_due
    ON prospect_outbox(status, scheduled_for)
    WHERE status IN ('approved', 'pending_review');

ALTER TABLE prospect_outreach_items
    ADD COLUMN IF NOT EXISTS outbox_id UUID
        REFERENCES prospect_outbox(id) ON DELETE SET NULL;

CREATE TABLE IF NOT EXISTS email_replies (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    outbox_id UUID REFERENCES prospect_outbox(id) ON DELETE SET NULL,
    prospect_id UUID REFERENCES prospects(id) ON DELETE CASCADE,
    from_email TEXT,
    subject TEXT,
    body TEXT,
    received_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    handled BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_email_replies_prospect
    ON email_replies(prospect_id, received_at DESC);
CREATE INDEX IF NOT EXISTS idx_email_replies_outbox
    ON email_replies(outbox_id, received_at DESC);

CREATE TABLE IF NOT EXISTS email_events (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    outbox_id UUID REFERENCES prospect_outbox(id) ON DELETE SET NULL,
    prospect_id UUID REFERENCES prospects(id) ON DELETE CASCADE,
    email_log_id UUID,
    provider_message_id TEXT,
    event_type VARCHAR(24) NOT NULL
        CHECK (event_type IN ('delivered', 'bounced', 'complained', 'opened', 'clicked')),
    payload JSONB NOT NULL DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_email_events_outbox
    ON email_events(outbox_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_email_events_type
    ON email_events(event_type, created_at DESC);

CREATE TABLE IF NOT EXISTS outreach_suppressions (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    email TEXT NOT NULL,
    reason VARCHAR(24) NOT NULL
        CHECK (reason IN ('opt_out', 'bounce', 'complaint', 'manual')),
    source TEXT,
    prospect_id UUID REFERENCES prospects(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_outreach_suppressions_email
    ON outreach_suppressions (lower(email));
