-- 0015 — R4 model consultation: the firm's opt-in record (D-016: off until an
-- owner turns it on, which records the provider and its data-use terms), the
-- monthly per-firm call counter for the firm cap, the 'model' match tier a
-- validated proposal can carry, and each model proposal's prompt version.
ALTER TABLE recon.firms
    ADD COLUMN model_use jsonb
        CHECK (model_use IS NULL OR (
            jsonb_typeof(model_use) = 'object'
            AND jsonb_typeof(model_use->'provider') = 'string'
            AND jsonb_typeof(model_use->'data_use_terms') = 'string'
            AND jsonb_typeof(model_use->'enabled_by') = 'string'
            AND jsonb_typeof(model_use->'enabled_at') = 'string'
        ));

COMMENT ON COLUMN recon.firms.model_use IS
    'NULL: model use is off (D-016). Otherwise {provider, data_use_terms, enabled_by, enabled_at}.';

GRANT UPDATE (model_use) ON recon.firms TO recon_runtime;

-- The monthly call counter the firm cap is checked against — incremented in the
-- job's transaction so a retried drive cannot double-spend a dead row's calls.
CREATE TABLE recon.model_calls (
    firm_id uuid NOT NULL REFERENCES recon.firms (id),
    month date NOT NULL,
    calls bigint NOT NULL DEFAULT 0 CHECK (calls >= 0),
    PRIMARY KEY (firm_id, month)
);

GRANT SELECT, INSERT, UPDATE (calls) ON recon.model_calls TO recon_runtime;

-- A model proposal's match is labelled 'model' — proposals.actor does too, and
-- the tier on the match row is how the queue and exports name its provenance.
ALTER TABLE recon.matches DROP CONSTRAINT matches_tier_check;
ALTER TABLE recon.matches
    ADD CONSTRAINT matches_tier_check CHECK (tier IN ('t1', 't2', 't3', 't4', 'manual', 'model'));

-- The prompt version that asked for a model proposal (D-016's "prompts are
-- versioned data recorded on each proposal"); NULL on engine and manual rows.
ALTER TABLE recon.proposals
    ADD COLUMN prompt_version text
        CHECK (prompt_version IS NULL OR char_length(prompt_version) BETWEEN 1 AND 200);
