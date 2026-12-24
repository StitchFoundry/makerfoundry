-- Issue #226: Stripe sends events in any order (https://docs.stripe.com/webhooks#event-ordering).
-- A refund or dispute for a payment no order has yet is kept here (ids, amounts and status only),
-- applied once the payment is confirmed, and forgotten after 90 days (the Stripe account is
-- shared with StitchFoundry, whose payments never match an order).
CREATE TABLE mf_stripe_held (
    id BIGSERIAL PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    intent TEXT NOT NULL,
    object JSONB NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX mf_stripe_held_intent ON mf_stripe_held (intent);
