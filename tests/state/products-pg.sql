-- Isolated projections with synthetic records. No provider roles required.
CREATE TABLE public.user_consents (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL DEFAULT gen_random_uuid(),
    device_id text NOT NULL,
    consent_version text NOT NULL,
    platform text,
    granted jsonb NOT NULL,
    accepted_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO public.user_consents(device_id, consent_version, granted, accepted_at)
VALUES ('local', '1', '{"audio":true,"analytics":false}', '2026-12-24 12:00:00+05');

CREATE TYPE posting_direction AS ENUM ('debit', 'credit');
CREATE TABLE public.postings (
    id bigserial PRIMARY KEY, transaction_id uuid NOT NULL, tenant_id uuid NOT NULL,
    shard_key bigint NOT NULL, account_id uuid NOT NULL, direction posting_direction NOT NULL,
    amount_minor numeric(38,0) NOT NULL CHECK(amount_minor>0), currency char(3) NOT NULL,
    source text NOT NULL, source_event_id text NOT NULL,
    posted_at timestamptz NOT NULL DEFAULT now(), metadata jsonb NOT NULL DEFAULT '{}'
);
WITH tx AS (SELECT gen_random_uuid() id, gen_random_uuid() tenant)
INSERT INTO postings(transaction_id,tenant_id,shard_key,account_id,direction,amount_minor,currency,source,source_event_id)
SELECT tx.id, tx.tenant, 0, gen_random_uuid(), side, 99999999999999999999999999999999999998,
       'USD', 'test', n::text
FROM tx CROSS JOIN unnest(enum_range(NULL::posting_direction)) side CROSS JOIN generate_series(1,4) n;

CREATE SCHEMA daedalus;
CREATE TABLE daedalus.fabrication_job_executions (
    job_id uuid PRIMARY KEY DEFAULT gen_random_uuid(), tenant_id text NOT NULL,
    state text NOT NULL, checkpoint_version bigint NOT NULL, checkpoint jsonb NOT NULL,
    attempt_count integer NOT NULL, max_attempts integer NOT NULL
);
INSERT INTO daedalus.fabrication_job_executions(tenant_id,state,checkpoint_version,checkpoint,attempt_count,max_attempts)
VALUES ('t','retry_wait',3,'{"part":42}',1,5);
