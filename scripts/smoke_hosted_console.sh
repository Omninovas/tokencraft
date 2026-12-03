#!/usr/bin/env bash
set -euo pipefail

separate_api=0
static_preview=0
if [[ ${1:-} == --separate-api ]]; then
  separate_api=1
  shift
elif [[ ${1:-} == --static-preview && $# == 4 ]]; then
  static_preview=1
  set -- "$2" "$2" "$3" "$4"
fi
if (( $# < 2 || $# > 4 )) || [[ ${1:-} == --* ]]; then
  cat >&2 <<'USAGE'
Usage: bash scripts/smoke_hosted_console.sh [--separate-api] CONSOLE_ORIGIN GATEWAY_ORIGIN [SOURCE_REVISION [BUILD_MANIFEST]]
       bash scripts/smoke_hosted_console.sh --static-preview CONSOLE_ORIGIN SOURCE_REVISION BUILD_MANIFEST
USAGE
  exit 2
fi
if (( separate_api && $# != 4 )); then
  echo "--separate-api requires the source revision and hosted console build manifest." >&2
  exit 2
fi
console=${1%/}
gateway=${2%/}
revision=${3:-}
gateway_revision=${TOKENCRAFT_GATEWAY_SOURCE_REVISION:-$revision}
expected_manifest=${4:-}
if (( $# >= 3 )) && [[ ! "$revision" =~ ^[0-9a-f]{40}$ ]]; then
  echo "Use a full lowercase Git SHA for SOURCE_REVISION" >&2
  exit 2
fi
if [[ "$gateway_revision" != "$revision" ]] && { (( static_preview || $# != 4 )) || [[ ! "$gateway_revision" =~ ^[a-f0-9]{40}$ ]]; }; then
  echo "A distinct TOKENCRAFT_GATEWAY_SOURCE_REVISION requires a full Git SHA and a hosted build manifest." >&2
  exit 2
fi
if (( $# == 4 )) && ! jq -es --arg revision "$revision" --argjson preview "$static_preview" '
  length == 1 and .[0].source_revision == $revision and .[0].launcher_api != true
  and (if $preview == 1 then .[0].static_preview == true and .[0].api_origin == null
       else .[0].static_preview != true end)
' <"$expected_manifest" >/dev/null; then
  echo "BUILD_MANIFEST must be a hosted console manifest for the expected source revision." >&2
  exit 2
fi
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
primitives="$root/contracts/connector-primitives.json"
if [[ ! -f "$primitives" ]]; then
  primitives="$root/crates/core/provider-mapping/schemas/v1.json"
fi

request() {
  local accept=$1
  shift
  curl -q --silent --show-error --connect-timeout 5 --max-time 45 \
    --proto '=http,https' --compressed --header "Accept: $accept" "$@"
}

check() {
  local origin=$1 target=$2 route=$3 expected=$4 stamp=$5
  shift 5
  if ! request application/json --fail --output "$probe_body" --dump-header "$probe_headers" -- "$origin/$route" ||
    ! "$@" <"$probe_body" >/dev/null; then
    printf 'FAIL %s /%s must %s\n' "$target" "$route" "$expected" >&2
    return 1
  fi
  if [[ -n "$stamp" ]] && ! check_headers 200 "$stamp" "" <"$probe_headers"; then
    printf 'FAIL %s /%s must report the expected gateway source revision\n' "$target" "$route" >&2
    return 1
  fi
  printf 'PASS %s /%s\n' "$target" "$route"
}

matches_contract() {
  jq -es 'length == 2 and .[0] == .[1]' "$root/contracts/openapi.json" -
}

probe_work=$(mktemp -d "${TMPDIR:-/tmp}/tokencraft-hosted-smoke.XXXXXXXX")
trap 'rm -rf -- "$probe_work"' EXIT
probe_body="$probe_work/body"
probe_headers="$probe_work/headers"

check_rate_limit_route() {
  local origin=$1 target=$2 status
  local path='/v1/rate-limits?account_id=hosted-smoke'
  if ! status=$(request application/json --output "$probe_body" --dump-header "$probe_headers" --write-out '%{http_code}' -- "$origin$path") ||
    [[ "$status" != 401 ]] ||
    ! jq -es 'length == 1 and .[0].error.code == "unauthorized"' "$probe_body" >/dev/null; then
    printf 'FAIL %s /v1/rate-limits expected a gateway 401, got HTTP %s\n' \
      "$target" "${status:-unavailable}" >&2
    return 1
  fi
  if [[ -n "$gateway_revision" ]] && ! check_headers 401 "$gateway_revision" private <"$probe_headers"; then
    printf 'FAIL %s /v1/rate-limits must return a fresh, private denial from the expected source revision\n' "$target" >&2
    return 1
  fi
  printf 'PASS %s /v1/rate-limits\n' "$target"
}

check_headers() {
  awk -v expected_status="$1" -v expected_revision="$2" -v expected_policy="$3" -v expected_type="${4:-}" '
    function header_value(line) {
      sub(/^[^:]+:[ \t]*/, "", line)
      sub(/[ \t\r]+$/, "", line)
      return line
    }
    /^HTTP\// {
      status = ($2 + 0 == expected_status)
      policies = private = no_store = stamps = matching_stamp = ages = acceptable_age = 0
      content_types = matching_type = 0
    }
    tolower($0) ~ /^cache-control:/ {
      policies++
      count = split(tolower(header_value($0)), directives, ",")
      for (i = 1; i <= count; i++) {
        gsub(/^[ \t]+|[ \t]+$/, "", directives[i])
        if (directives[i] == "private") private = 1
        if (directives[i] == "no-store") no_store = 1
      }
    }
    tolower($0) ~ /^tokencraft-source-revision:/ {
      stamps++
      matching_stamp = ("sha:" header_value($0) == "sha:" expected_revision)
    }
    tolower($0) ~ /^age:/ {
      ages++
      value = header_value($0)
      acceptable_age = (value ~ /^0+$/ || (expected_policy == "static-no-store" && value ~ /^[0-9]+$/))
    }
    tolower($0) ~ /^content-type:/ {
      content_types++
      value = tolower(header_value($0))
      sub(/[ \t]*;.*/, "", value)
      matching_type = (value == expected_type ||
        (expected_type == "javascript" && (value == "text/javascript" || value == "application/javascript")))
    }
    END {
      valid = status && (expected_revision == "" || (stamps == 1 && matching_stamp))
      if (expected_policy != "") {
        valid = valid && policies == 1 && no_store && (ages == 0 || (ages == 1 && acceptable_age))
      }
      if (expected_policy == "private") valid = valid && private
      if (expected_type != "") valid = valid && content_types == 1 && matching_type
      exit !valid
    }
  '
}

check_release_ready() {
  local origin=$1 target=$2
  if ! request application/json --fail --output "$probe_body" --dump-header - -- "$origin/ready" |
    check_headers 200 "$gateway_revision" no-store ||
    ! jq -es 'length == 1 and .[0].ready == true' "$probe_body" >/dev/null; then
    printf 'FAIL %s /ready must return fresh, non-storable readiness for the expected source revision\n' "$target" >&2
    return 1
  fi
  printf 'PASS %s /ready and gateway source revision\n' "$target"
}

check_session_cache_policy() {
  local origin=$1 target=$2
  if ! request application/json --output /dev/null --dump-header - -- "$origin/v1/auth/me" |
    check_headers 401 "$gateway_revision" private; then
    printf 'FAIL %s /v1/auth/me must return a fresh, private, non-storable 401 from the expected source revision\n' "$target" >&2
    return 1
  fi
  printf 'PASS %s session cache policy\n' "$target"
}

check_separate_origin() {
  if ! request application/json --header "Origin: $console" --output /dev/null --dump-header - \
    -- "$gateway/v1/auth/me" | awk -v origin="$console" '
      { sub(/\r$/, "") }
      /^HTTP\// { status = ($2 == 401); allow = credentials = 0 }
      tolower($1) == "access-control-allow-origin:" { allow += ($2 == origin) }
      tolower($1) == "access-control-allow-credentials:" { credentials += ($2 == "true") }
      END { exit !(status && allow == 1 && credentials == 1) }
    '; then
    echo "FAIL gateway must allow credentialed requests from the console origin" >&2
    return 1
  fi
  printf 'PASS gateway credentialed console origin\n'
}

check_console_asset() {
  local path=$1 expected=$2 accept content_type observed
  local body="$probe_work/${path##*/}" headers="$probe_work/${path##*/}.headers"
  case "$path" in
    *.css) accept=text/css; content_type=text/css ;;
    *.js) accept='text/javascript, application/javascript'; content_type=javascript ;;
  esac
  if ! request "$accept" --fail --max-filesize 8388608 --output "$body" --dump-header "$headers" -- "$console/$path" ||
    ! check_headers 200 "" "" "$content_type" <"$headers" ||
    ! observed=$(openssl dgst -sha256 -r <"$body") || [[ "${observed%% *}" != "$expected" ]]; then
    printf 'FAIL console /%s must match the release asset bytes and media type\n' "$path" >&2
    return 1
  fi
  rm -f -- "$body" "$headers"
}

wait_for_assets() {
  local pid status=0
  for pid in "$@"; do
    wait "$pid" || status=1
  done
  return "$status"
}

check_console_assets() {
  local path digest pending=0
  local -a pids
  while IFS=$'\t' read -r path digest; do
    check_console_asset "$path" "$digest" &
    pids[pending]=$!
    pending=$((pending + 1))
    if (( pending == 8 )); then
      wait_for_assets "${pids[@]}" || return 1
      pids=()
      pending=0
    fi
  done <"$probe_work/assets.tsv"
  if (( pending )); then
    wait_for_assets "${pids[@]}" || return 1
  fi
  printf 'PASS console compiled JavaScript and CSS digests\n'
}

check_console_release() {
  local expected_digest observed_digest cache_policy=no-store
  # Vercel caches static responses per deployment. A trusted manifest verifies
  # the served build even on a warm edge, while clients still receive no-store.
  if [[ -n "$expected_manifest" ]]; then
    cache_policy=static-no-store
  fi
  if ! request application/json --fail --output "$probe_body" --dump-header "$probe_headers" -- "$console/release.json" ||
    ! check_headers 200 "" "$cache_policy" application/json <"$probe_headers" ||
    ! expected_digest=$(jq -ers --arg revision "$revision" '
      select(length == 1) | .[0]
      | select(.source_revision == $revision and .launcher_api != true)
      | .index_sha256 | strings | select(length == 64 and test("^[a-f0-9]+$"))
    ' <"$probe_body" 2>/dev/null); then
    printf 'FAIL console /release.json must return a hosted manifest for the expected source revision and cache policy\n' >&2
    return 1
  fi
  if [[ -n "$expected_manifest" ]] && ! jq -en \
      --slurpfile built "$expected_manifest" --slurpfile served "$probe_body" \
      '$built == $served' >/dev/null; then
    printf 'FAIL console /release.json must match the manifest from the release build\n' >&2
    return 1
  fi
  if (( separate_api )) && ! jq -e --arg gateway "$gateway" '.api_origin == $gateway' "$probe_body" >/dev/null; then
    echo "FAIL console /release.json must name the separate gateway origin" >&2
    return 1
  fi
  if ! jq -er '
    .assets_sha256 | select(type == "object" and length > 0 and length <= 512) | to_entries
    | select(all(.[]; (.key | test("\\Aassets/[A-Za-z0-9_.-]+\\.(js|css)\\z"))
        and (.value | if type == "string" then test("\\A[0-9a-f]{64}\\z") else false end)))
    | .[] | [.key, .value] | @tsv
  ' <"$probe_body" >"$probe_work/assets.tsv"; then
    printf 'FAIL console /release.json must list valid JavaScript and CSS asset digests\n' >&2
    return 1
  fi
  printf 'PASS console /release.json\n'

  if ! request text/html --fail --output "$probe_body" --dump-header "$probe_headers" -- "$console/" ||
    ! check_headers 200 "" "" text/html <"$probe_headers" ||
    ! observed_digest=$(openssl dgst -sha256 -r <"$probe_body") ||
    [[ "${observed_digest%% *}" != "$expected_digest" ]]; then
    printf 'FAIL console / must match the release HTML in /release.json\n' >&2
    return 1
  fi
  # The Vite entry document must name its local entry script and list every
  # linked JavaScript and CSS file in the manifest.
  if ! jq -en --rawfile html "$probe_body" --rawfile assets "$probe_work/assets.tsv" '
    ($assets | split("\n") | map(split("\t")[0])) as $listed
    | [$html | scan("(?i)<script\\b[^>]*?\\ssrc\\s*=\\s*[\"\u0027]/(assets/[A-Za-z0-9_.-]+\\.js)[\"\u0027]") | .[0]] as $scripts
    | [$html | scan("(?i)<link\\b[^>]*?\\shref\\s*=\\s*[\"\u0027]/(assets/[A-Za-z0-9_.-]+\\.(?:js|css))[\"\u0027]") | .[0]] as $links
    | ($scripts | length > 0)
      and all(($scripts + $links)[]; . as $file | $listed | index($file) != null)
  ' >/dev/null; then
    printf 'FAIL console /release.json must list the entry script and each JavaScript or CSS file linked by the release HTML\n' >&2
    return 1
  fi
  printf 'PASS console / and release HTML digest\n'
  if (( static_preview )); then
    cp "$probe_body" "$probe_work/index.html"
  fi
  check_console_assets
}

check_preview_navigation() {
  local path
  for path in / /docs/api /login; do
    if ! request text/html --fail --header 'Sec-Fetch-Mode: navigate' \
      --output "$probe_body" --dump-header "$probe_headers" -- "$console$path" ||
      ! check_headers 200 "" "" text/html <"$probe_headers" ||
      ! cmp -s "$probe_work/index.html" "$probe_body" ||
      ! grep -qi '^content-security-policy: ' "$probe_headers" ||
      ! grep -qiE '^x-robots-tag:[[:space:]]+noindex[[:space:]]*$' "$probe_headers"; then
      printf 'FAIL preview %s must serve the release HTML with CSP and noindex\n' "$path" >&2
      return 1
    fi
  done
  printf 'PASS preview homepage, docs and sign-in navigation with CSP and noindex\n'
}

if (( static_preview )); then
  check_console_release
  check_preview_navigation
  check "$console" console docs/openapi.json 'serve the release OpenAPI contract' "" matches_contract
  check "$console" console catalog/artcraft-v1.json 'match the release ArtCraft catalog bytes' "" \
    cmp -s "$root/catalog/artcraft-v1.json" -
  exit 0
fi

result=0
if [[ -n "$revision" ]]; then
  check_release_ready "$gateway" gateway || result=1
  if (( ! separate_api )); then check_release_ready "$console" console || result=1; fi
else
  check "$console" console ready 'report the gateway ready' "" jq -es 'length == 1 and .[0].ready == true' || result=1
  check "$gateway" gateway ready 'report ready' "" jq -es 'length == 1 and .[0].ready == true' || result=1
fi
check "$gateway" gateway openapi.json 'match the release OpenAPI contract' "$gateway_revision" matches_contract || result=1
check "$console" console docs/openapi.json 'serve the release OpenAPI contract' "" matches_contract || result=1
check "$gateway" gateway v1/schemas/primitives 'match the release connector primitive registry' "$gateway_revision" \
  cmp -s "$primitives" - || result=1
check "$console" console catalog/artcraft-v1.json 'match the release ArtCraft catalog bytes' "" \
  cmp -s "$root/catalog/artcraft-v1.json" - || result=1
check_rate_limit_route "$gateway" gateway || result=1
if (( separate_api )); then
  check_separate_origin || result=1
else
  check "$console" console openapi.json 'serve the release OpenAPI contract' "" matches_contract || result=1
  check "$console" console v1/schemas/primitives 'proxy the release connector primitive registry' "$gateway_revision" \
    cmp -s "$primitives" - || result=1
  check_rate_limit_route "$console" console || result=1
fi
if [[ -n "$revision" ]]; then
  check_session_cache_policy "$gateway" gateway || result=1
  if (( ! separate_api )); then check_session_cache_policy "$console" console || result=1; fi
  check_console_release || result=1
fi
exit "$result"
