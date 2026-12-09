-- One SendGrid API key per user for campaigns, encrypted like identity
-- secrets. Senders added from it copy the ciphertext.
CREATE TABLE IF NOT EXISTS campaign_sendgrid_accounts (
    user_id TEXT PRIMARY KEY REFERENCES "User"(id) ON DELETE CASCADE ON UPDATE CASCADE,
    secret_ciphertext BYTEA NOT NULL,
    encryption_version SMALLINT NOT NULL,
    kms_key_id TEXT NOT NULL,
    checked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- People copied on every email of a campaign. Never BCC.
CREATE TABLE IF NOT EXISTS campaign_cc (
    campaign_id UUID PRIMARY KEY REFERENCES campaign_entities(id) ON DELETE CASCADE,
    emails TEXT[] NOT NULL DEFAULT '{}',
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- What SendGrid reports for one send: its message id, then the delivery,
-- open and click state read back from Email Activity.
CREATE TABLE IF NOT EXISTS campaign_send_tracking (
    send_id UUID PRIMARY KEY REFERENCES campaign_sends(id) ON DELETE CASCADE,
    provider_message_id TEXT NOT NULL,
    status TEXT,
    delivered_at TIMESTAMPTZ,
    open_count INT NOT NULL DEFAULT 0,
    click_count INT NOT NULL DEFAULT 0,
    clicked_at TIMESTAMPTZ,
    last_event_at TIMESTAMPTZ,
    checked_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_campaign_send_tracking_provider_message
    ON campaign_send_tracking (provider_message_id);
