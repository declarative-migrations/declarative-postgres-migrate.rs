#!/usr/bin/env bash
# Explicit, temporary data-bearing branch only. Reviewed SQL, private workspace.
set -euo pipefail
set +x
umask 077
[[ $# == 4 ]] || { echo 'usage: rehearse-neon.sh contract.json reviewed.sql desired.json receipt.json' >&2; exit 2; }
: "${NEON_API_KEY:?}" "${NEON_PROJECT_ID:?}" "${NEON_PARENT_ID:?}" "${DPM_APPROVED_SQL_SHA256:?}"
[[ $NEON_PROJECT_ID =~ ^[a-z0-9-]+$ && $NEON_PARENT_ID =~ ^br-[a-z0-9-]+$ ]]
[[ $NEON_API_KEY =~ ^[a-zA-Z0-9._=-]+$ && ! -e $4 ]]
export -n NEON_API_KEY
root="https://console.neon.tech/api/v2/projects/$NEON_PROJECT_ID/branches"
tmp=$(mktemp -d)
child=''
api() {
  curl -q --silent --show-error --fail --max-time 90 -K - "$@" <<<"header = \"Authorization: Bearer $NEON_API_KEY\""
}
cleanup() {
  local rc=$?
  trap - EXIT
  if [[ -n $child ]]; then
    api -X DELETE "$root/$child" >/dev/null || { echo "Could not delete temporary branch $child" >&2; rc=1; }
  fi
  rm -rf "$tmp"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 1' TERM INT
cp -- "$2" "$tmp/plan.sql"
[[ $(sha256sum "$tmp/plan.sql" | cut -d' ' -f1) == "$DPM_APPROVED_SQL_SHA256" ]]
name="dpm-rehearsal-$(date +%s)-$RANDOM"
payload=$(jq -cn --arg n "$name" --arg p "$NEON_PARENT_ID" --arg expiry "$(date -u -d '+2 hours' +%FT%TZ)" \
  '{branch:{name:$n,parent_id:$p,expires_at:$expiry},endpoints:[{type:"read_write"}]}')
api -H 'Content-Type: application/json' --data "$payload" "$root" >"$tmp/created"
candidate=$(jq -er --arg p "$NEON_PARENT_ID" --arg n "$name" --arg project "$NEON_PROJECT_ID" \
  '.branch | select(.name==$n and .parent_id==$p and .project_id==$project and .id!=$p) | .id' "$tmp/created")
[[ $candidate =~ ^br-[a-z0-9-]+$ ]]
child=$candidate
host=$(jq -er --arg id "$child" '.endpoints[] | select(.branch_id==$id and .type=="read_write") | .host' "$tmp/created")
[[ $host =~ ^ep-[a-z0-9.-]+\.neon\.tech$ ]]
params='.connection_uris[0].connection_parameters'
role=$(jq -er "$params.role" "$tmp/created")
database=$(jq -er "$params.database" "$tmp/created")
password=$(jq -er "$params.password" "$tmp/created")
[[ $(jq -er "$params.host" "$tmp/created") == "$host" ]]
[[ $role =~ ^[a-zA-Z0-9_-]+$ && $database =~ ^[a-zA-Z0-9_-]+$ && -n $password ]]
encoded=$(printf %s "$password" | jq -sRr @uri)
export DPM_STATE_DB="postgres://$role:$encoded@$host/$database?sslmode=verify-full"
cut="$child/$DPM_APPROVED_SQL_SHA256"
# Wait for the newly created child compute, without retrying any writes.
unset PGHOSTADDR PGSERVICE PGSERVICEFILE PGOPTIONS
export PGHOST="$host" PGUSER="$role" PGDATABASE="$database" PGPORT=5432
export PGSSLMODE=verify-full PGSSLROOTCERT="${PGSSLROOTCERT:-system}" PGCONNECT_TIMEOUT=10
for i in {1..12}; do
  if PGPASSWORD="$password" psql -X -w -c 'SELECT 1' >/dev/null 2>&1; then break; fi
  [[ $i -lt 12 ]] || exit 1
  sleep 3
done
dpm-state capture "$1" before "$cut" "$tmp/before"
# A DPM plan must be pure SQL, with no psql client directives.
if grep -Eq '^[[:space:]]*\\' "$tmp/plan.sql"; then exit 1; fi
PGPASSWORD="$password" psql -X -w -v ON_ERROR_STOP=1 -f "$tmp/plan.sql" >"$tmp/log" 2>&1
dpm-state capture "$1" after "$cut" "$tmp/after"
dpm-state compare "$1" "$tmp/before" "$tmp/after" "$3" >"$tmp/receipt"
dpm-state verify "$1" "$tmp/before" "$tmp/after" "$3" "$tmp/receipt"
( set -o noclobber; cat "$tmp/receipt" >"$4" )
