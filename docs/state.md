# Data preservation and schema convergence

Build with `cargo build --locked --bin dpm --bin dpm-state`. Keep the binaries together.
The original `dpm` owns PostgreSQL schema planning, destructive-change review,
shadow verification and leased execution. `dpm-state` checks a declared set of
tables against the intended result. It never calls the production executor.

## Evidence protocol

1. Pin the product contract and construct an independent target from reviewed
   DDL. For Postgres use `dpm diff --source desired.sql --target ... --shadow ...`
   and `dpm verify`. Use the existing `--cross-check-with-migra` or
   `--cross-check-with-pgdiff` for an independent check. Include grant and
   owner changes separately on the reference database. DPM schema materialization
   deliberately skips role-dependent SQL.
2. Set `DPM_STATE_DB` to a direct PostgreSQL URL or `sqlite:/absolute/path`.
   Run `dpm-state schema public > desired.json` **on the approved reference**.
   Pin this file with the plan. A production capture cannot certify itself.
3. Back up the original and check restore readiness. A digest file cannot restore
   data. Use an isolated restored copy or disposable database for rehearsal.
4. Run the following with protected paths. Both sides need the same immutable
   replication boundary or quiesced migration run ID. A label binds evidence
   together but cannot establish replication consistency. Each connection has
   its own transaction. Never compare two moving replicas for promotion.

```bash
set -euo pipefail
umask 077
DPM_STATE_DB="$BEFORE_DB" dpm-state capture scope.json before "$CUT" a.db
# Apply the separately reviewed migration to a disposable copy.
DPM_STATE_DB="$AFTER_DB" dpm-state capture scope.json after "$CUT" b.db
dpm-state compare scope.json a.db b.db desired.json > receipt.json
dpm-state verify scope.json a.db b.db desired.json receipt.json
```

5. Recheck the reviewed plan at execution, retain external authorization and
   backups, then repeat the captures on the actual rollout. Any error or drift
   stops promotion. An approved data comparison also requires the target
   schema and access manifest to match. Check the source catalog against its
   own baseline separately for heterogeneous replicas.

## Contract and limits

```json
{
  "product": "package-visibility",
  "schema": "public",
  "tables": {
    "packages": {
      "key": ["org", "name"],
      "columns": {"org":"text","name":"text","visibility":"text"},
      "min_rows": 1,
      "exhaustive": true,
      "add": {"visibility":"public"}
    }
  },
  "invariants": [
    {"rule":"one_of","table":"packages","column":"visibility","values":["public","private"]}
  ]
}
```

All projected fields are preserved by default. In this example the before
table must lack visibility. Its expected post-state includes the exact declared
default. Any different value, deleted row or extra key fails. Set exhaustive
on every table that must reject unmapped columns. Otherwise only the listed
columns participate. No implicit inclusion of unrelated tables. Both engines
discover the primary key and check its order. Portable logical types are text
(including PostgreSQL UUID, CHAR and enum labels), signed 64-bit integer and boolean.
SQLite uses integer zero/one for booleans. Rules include required, one_of,
nonnegative and balanced. The last groups signed integers by specified columns,
rejects overflow and requires zero totals. Define groups with tenant, currency
and transaction identity where appropriate.

PostgreSQL also supports `jsonb`, `timestamptz` and `minor_units` for preservation.
It hashes PostgreSQL JSONB output as text, keeping JSON null distinct from
SQL NULL and avoiding conversion through floating point. Rendering changes
between server versions can flag drift. Timestamps use UTC and ISO output.
Minor units require nonnegative NUMERIC(38,0) with all digits preserved.
These three types are excluded from local SQLite changes and default synthesis.

The PostgreSQL fixtures under `tests/state` use synthetic rows and the following
scoped contracts. They do not certify a deployed service.

| Contract | Projection | Failure case |
| --- | --- | --- |
| consent-pg.json | Sonus public.user_consents including JSONB permissions and acceptance time | Consent document replaced |
| postings-pg.json | Quaestor public.postings including amount, direction, transaction, tenant and currency | One unit added to both sides, one posting moved to another currency, fractional scale introduced |
| jobs-pg.json | Daedalus fabrication job state, attempts and JSONB checkpoint | Checkpoint erased |

The `postings` invariant requires positive amounts and debit or credit directions.
It computes signed sums using PostgreSQL exact arithmetic in the capture
transaction. Each group must have non-null keys and a zero total. A balanced
edit still fails the separate row comparison. The simpler SQLite cases exercise
validation behavior only. Use the PostgreSQL profiles for the types above.

SQLite checks the stored declarations of user objects, ignoring internal and
D1 bookkeeping tables. Both SQLite and D1 ignore comments and collapse whitespace outside quoted tokens. Punctuation and expression rewrites can still report drift. D1 REST
`d1-schema` runs one fixed SELECT with CLOUDFLARE_ACCOUNT_ID, D1_DATABASE_ID
and D1_READ_TOKEN. Use a consistent D1 export restored in an isolated SQLite
environment for row verification. `materialize NEW.db FILE.sql ...` runs
**trusted reviewed SQL only** on a fresh local database. It is not a sandbox
for untrusted SQL. PostgreSQL uses the existing catalog plus explicit object ACLs,
owners, memberships and cluster role attributes. This comparison is deliberately
strict and does not simulate effective application privileges. Row filtering,
invalid foreign keys, disabled enforcement and detected orphans fail capture.
Use a dedicated read-only database identity with visibility to the full scope.

Evidence uses a disk-backed primary-key index. Rows are streamed and merged by
SHA-256 key digest, with typed per-column digests, null counts, 256 prefix
partitions and at most 16 redacted examples per table. Every row is scanned.
Comparison memory scales with column count, partitions, schema metadata and the
largest row. Disk scales with the projected data. Treat evidence as sensitive.
Hashes of small domains are guessable. Receipts bind both headers, the contract,
watermark and desired manifest. Verification repeats the calculation and performs
a separate reverse-order equality scan. This verifies consistency, not origin.
Store the artifacts in a trusted immutable store with external signing if needed.
`mcp scope.json a.db b.db desired.json` serves a fixed recomputed report over
stdio using only migration_status and data_changes. No caller-supplied paths.

## Local changes and rehearsal

Use `plan step.json` to obtain the reviewed step digest. Invoke
`apply-local step.json disposable.db DIGEST` only on a local SQLite copy.
The digest detects plan edits. It is not a substitute for operator approval.

```json
{"phase":"reference","table":"ecosystems","key":["code"],"rows":[{"code":"cargo","enabled":true}]}
```

Reference updates are bound upserts. Unspecified rows are retained. For an
additive rollout, store each of these steps as a separate file.

```json
{"phase":"expand","table":"packages","column":"visibility","kind":"text"}
{"phase":"backfill","table":"packages","column":"visibility","value":"public","limit":500}
{"phase":"contract","table":"packages","column":"visibility","value":"public","old_readers_retired":true}
```

Deploy compatible writers, repeat the backfill until zero rows change, verify,
retire old readers and writers, then authorize contract. Committed non-null
rows are the checkpoint. Contract checks a uniform default and installs non-null
triggers. No table rebuilds, deletes or automated service retirement. The
Z3 model in `formal/state.smt2` proves preservation, retry idempotence,
complete traversal and a decreasing batch measure for the abstract guarded
update. SQL execution, concurrency and provider behavior are outside that proof.

`bash scripts/rehearse-neon.sh scope.json reviewed.sql desired.json receipt.json`
uses NEON_API_KEY, NEON_PROJECT_ID, NEON_PARENT_ID and DPM_APPROVED_SQL_SHA256.
Use only with permission for a data-bearing child and a reviewed pure SQL plan.
It requires a direct child endpoint with connection parameters, GNU date,
jq, curl and psql 17. The child is deleted on exit with an expiry fallback.
The script keeps the receipt only. Rerun with retained snapshots for later
independent verification. CI exercises this path using provider doubles.

## Regression lineage

The Dancing Dragons temporary database comparison, environment comparisons,
deployment checks, backup checksum analysis and field-level report informed
the tests. Fixtures cover key order, composite keys, NULL, large integers,
added defaults, changed/deleted/inserted rows, interrupted batches, grant and
ownership drift, rollback, orphans and receipt changes. No client dump,
credential or legacy production script is bundled.
