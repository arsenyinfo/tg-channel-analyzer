CREATE TABLE wrapped_runs (
    id BIGSERIAL PRIMARY KEY,
    channel TEXT NOT NULL,
    lang TEXT NOT NULL,
    experiment TEXT NOT NULL,
    model TEXT NOT NULL,
    requester INTEGER NOT NULL REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    status TEXT NOT NULL DEFAULT 'running' CHECK(status IN ('running','ready','failed')),
    report JSONB,
    usage JSONB,
    reserved_usd DOUBLE PRECISION NOT NULL,
    CHECK ((status='ready') = (report IS NOT NULL))
);
CREATE UNIQUE INDEX wrapped_cache ON wrapped_runs(experiment,channel,lang) WHERE status <> 'failed';
CREATE INDEX wrapped_requests ON wrapped_runs(requester,created_at);

CREATE TABLE wrapped_cards (
    token TEXT PRIMARY KEY,
    run_id BIGINT NOT NULL REFERENCES wrapped_runs(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    delivered_at TIMESTAMPTZ,
    unlocked_at TIMESTAMPTZ,
    paid_with TEXT CHECK(paid_with IN ('stars','credit')),
    premium_sent_at TIMESTAMPTZ,
    UNIQUE (run_id,user_id)
);
CREATE TABLE wrapped_entries (
    user_id INTEGER PRIMARY KEY REFERENCES users(id),
    token TEXT NOT NULL REFERENCES wrapped_cards(token),
    premium BOOLEAN NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX wrapped_attribution ON wrapped_entries(token);
