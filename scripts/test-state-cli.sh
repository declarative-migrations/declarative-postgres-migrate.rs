#!/usr/bin/env bash
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/table.sql" <<'SQL'
CREATE TABLE packages(org text, name text, revision integer, PRIMARY KEY (org,name)) STRICT;
INSERT INTO packages VALUES('private-org','private-name',9007199254740993);
SQL
cat > "$tmp/scope" <<'JSON'
{"product":"registry","schema":"main","tables":{"packages":{"exhaustive":true,"key":["org","name"],"columns":{"org":"text","name":"text","revision":"integer"}}}}
JSON
dpm-state materialize "$tmp/db" "$tmp/table.sql"
export DPM_STATE_DB="sqlite:$tmp/db"
dpm-state schema main > "$tmp/expected"
dpm-state capture "$tmp/scope" before point "$tmp/a"
dpm-state capture "$tmp/scope" after point "$tmp/b"
args=("$tmp/scope" "$tmp/a" "$tmp/b" "$tmp/expected")
dpm-state compare "${args[@]}" > "$tmp/pass"
dpm-state verify "${args[@]}" "$tmp/pass"
jq '.passed=false' "$tmp/pass" > "$tmp/tampered"
if dpm-state verify "${args[@]}" "$tmp/tampered"; then exit 1; fi
dpm-state mcp "${args[@]}" >"$tmp/replies" <<'JSON'
{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"data_changes","arguments":{}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"migration_status","arguments":{"path":"override"}}}
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"migration_status","arguments":{}}}
JSON
jq -se 'length==5 and (.[1].result.tools|length)==2 and (.[2].result.content[0].text|fromjson|.packages.after)==1 and .[3].error and (.[4].result.content[0].text|fromjson|.passed)' "$tmp/replies" >/dev/null
if grep -E 'private-name|private-org' "$tmp"/{pass,replies}; then exit 1; fi
echo 'ALTER TABLE packages ADD COLUMN untracked TEXT;' >"$tmp/add.sql"
dpm-state materialize "$tmp/new" "$tmp/table.sql" "$tmp/add.sql"
if DPM_STATE_DB="sqlite:$tmp/new" dpm-state capture "$tmp/scope" after point "$tmp/c"; then exit 1; fi
