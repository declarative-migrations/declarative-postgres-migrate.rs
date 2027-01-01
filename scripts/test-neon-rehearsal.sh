#!/usr/bin/env bash
# Hermetic provider/CLI doubles. Never read caller credentials.
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export PATH="$tmp:$PATH" MOCK_DIR="$tmp"
export NEON_API_KEY=fake NEON_PROJECT_ID=example NEON_PARENT_ID=br-parent
cat >"$tmp/curl" <<'SH'
#!/usr/bin/env bash
set -eu
if [[ " $* " == *" DELETE "* ]]; then
  [[ ${!#} == */branches/br-child ]]
  echo cleanup >>"$MOCK_DIR/log"
  exit 0
fi
while [[ $1 != --data ]]; do shift; done
jq -cn --argjson req "$2" --arg id "${MOCK_ID:-br-child}" '{
 branch:{name:$req.branch.name,parent_id:$req.branch.parent_id,project_id:"example",id:$id},
 endpoints:[{branch_id:$id,type:"read_write",host:"ep-fixture.neon.tech"}],
 connection_uris:[{connection_parameters:{role:"test",database:"fixture",password:"fake",host:"ep-fixture.neon.tech"}}]}'
SH
cat >"$tmp/psql" <<'SH'
#!/usr/bin/env bash
set -eu
[[ $PGHOST == ep-fixture.neon.tech && $PGSSLMODE == verify-full ]]
[[ " $* " != *" -f "* ]] || echo apply >>"$MOCK_DIR/log"
SH
cat >"$tmp/dpm-state" <<'SH'
#!/usr/bin/env bash
set -eu
[[ $DPM_STATE_DB == *@ep-fixture.neon.tech/fixture* ]]
echo "$1" >>"$MOCK_DIR/log"
[[ $1 != "${FAIL_STEP:-none}" ]]
SH
chmod +x "$tmp"/{psql,curl,dpm-state}
echo 'SELECT 1;' >"$tmp/plan"
DPM_APPROVED_SQL_SHA256=$(sha256sum "$tmp/plan" | cut -d' ' -f1)
export DPM_APPROVED_SQL_SHA256
rehearse() { bash scripts/rehearse-neon.sh contract "$tmp/plan" desired "$tmp/report"; }
if MOCK_ID=br-parent rehearse; then exit 1; fi
test ! -f "$tmp/log"
if FAIL_STEP=capture rehearse; then exit 1; fi
diff -u <(printf 'capture\ncleanup\n') "$tmp/log"
: >"$tmp/log"
rehearse
diff -u <(printf 'capture\napply\ncapture\ncompare\nverify\ncleanup\n') "$tmp/log"
