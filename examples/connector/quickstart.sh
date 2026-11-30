#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf '%s\n' "$*" >&2; exit 1; }

api=${TOKENCRAFT_BASE_URL:-http://localhost:4000}
expected_revision=${TOKENCRAFT_EXPECTED_REVISION:-}
key_only=false
case ${1:-} in
    --key-only) key_only=true ;;
    "") ;;
    *) die "Usage: bash examples/connector/quickstart.sh [--key-only]" ;;
esac
[[ $# -le 1 ]] || die "Set TOKENCRAFT_BASE_URL to the fixture URL."
[[ "$api" =~ ^http://localhost:[0-9]{1,5}$ ]] \
    || die "Use a local fixture URL such as http://localhost:4000."
[[ -z "$expected_revision" || "$expected_revision" =~ ^[a-f0-9]{40}$ ]] \
    || die "Set TOKENCRAFT_EXPECTED_REVISION to the full Git SHA in VERSION.json."

scratch=$(mktemp -d "${TMPDIR:-/tmp}/tc-quickstart.XXXXXXXX")
trap 'rm -f -- "$scratch/session.cookies" "$scratch/headers" "$scratch/contract.json"; rmdir -- "$scratch"' EXIT
http() {
    curl -q -fsS --noproxy '*' --resolve "localhost:${api##*:}:127.0.0.1" \
        --connect-timeout 2 --max-time 15 "$@"
}
header() {
    awk -v name="$1" 'tolower($1) == name ":" { sub(/\r$/, ""); sub(/^[^:]+:[ \t]*/, ""); print }' "$scratch/headers"
}

contract=$(cd -- "$(dirname -- "$0")/../.." && pwd)/contracts/openapi.json
http "$api/ready" | jq -e '.ready == true' >/dev/null \
    || die "Start tokencraft dev --fixture and wait for readiness."
http -D "$scratch/headers" -o "$scratch/contract.json" "$api/openapi.json"
revision=$(header tokencraft-source-revision)
[[ -z "$expected_revision" || "$revision" == "$expected_revision" ]] \
    || die "The gateway revision differs from the selected release."
jq -e --slurpfile served "$scratch/contract.json" '. == $served[0]' "$contract" >/dev/null \
    || die "The gateway OpenAPI differs from this checkout or archive. Use matching binaries and examples."
http "$api/v1/catalog/offers" \
    | jq -e '(.offers | length == 1 and .[0].id == "example_image" and .[0].provider == "self_hosted")' >/dev/null \
    || die "Use the bundled synthetic connector to run this example."

token=${TOKENCRAFT_API_KEY:-}
if "$key_only" || [[ -z "$token" ]]; then
    cookie="$scratch/session.cookies"
    signup=$(jq -nc --arg email "dev-$(openssl rand -hex 8)@example.test" \
        --arg password "$(openssl rand -hex 24)" \
        '{email:$email,password:$password,display_name:"TokenCraft image quickstart"}')
    http --cookie-jar "$cookie" -H 'Content-Type: application/json' \
        -d "$signup" "$api/v1/auth/signup" >/dev/null
    account=$(http --cookie "$cookie" "$api/v1/accounts" | jq -er '.accounts[0].account_id')
    project=$(http --cookie "$cookie" -H 'Content-Type: application/json' \
        -d '{"name":"Image quickstart"}' "$api/v1/projects?account_id=$account" | jq -er '.id')
    token=$(http --cookie "$cookie" -H 'Content-Type: application/json' \
        -d '{"name":"Image quickstart","scopes":["requests:submit","requests:read"]}' \
        "$api/v1/projects/$project/service-principals?account_id=$account" | jq -er '.token')
fi
if "$key_only"; then
    printf '%s\n' "$token"
    exit 0
fi

auth=(-H "Authorization: Bearer $token")
http "$api/v1/catalog/models/scoped" "${auth[@]}" \
    | jq -e 'any(.models[]; .id == "example_image")' >/dev/null \
    || die "This key cannot access example_image. Use a project key from the same fixture."
estimate=$(http "$api/v1/quotes/scoped" "${auth[@]}" -H 'Content-Type: application/json' \
    -d '{"model":"example_image","workload":{"kind":"image","count":1,"aspect_ratio":"1:1"}}')
intent=$(jq -ce 'select(.selected_offer_id != null) |
    {quote_id:.id,input,image_prompt:"A paper lantern under a starry sky."}' <<< "$estimate")
key="quickstart-$(openssl rand -hex 16)"
submit() {
    http "$api/v1/requests" "${auth[@]}" -H 'Content-Type: application/json' \
        -H "Idempotency-Key: $key" -d "$intent"
}
receipt=$(submit) || {
    case $? in
        7|18|28|52|55|56)
            printf 'Submission response interrupted. Recovering with the original key.\n' >&2
            receipt=$(submit)
            ;;
        *) die "Submission failed. Check the API key, project access, and gateway response." ;;
    esac
}
id=$(jq -er '.id' <<< "$receipt")
[[ "$id" =~ ^[A-Za-z0-9_-]+$ ]] || die "The gateway returned an invalid request ID."
status_path=$(jq -er '.status_url' <<< "$receipt")
[[ "$status_path" == "/v1/requests/$id" ]] || die "The gateway returned an inconsistent status URL."
replay=$(submit)
[[ "$(jq -er '.id + " " + .status_url' <<< "$replay")" == "$id $status_path" ]] \
    || die "The same intent and key returned a different receipt."
printf 'Gateway revision %s\nRequest %s\nStatus %s%s\nTrace %s%s/trace\n' \
    "${revision:-unstamped}" "$id" "$api" "$status_path" "$api" "$status_path"

status=
deadline=$((SECONDS + 60))
while ((SECONDS < deadline)); do
    status=$(http -D "$scratch/headers" "$api$status_path" "${auth[@]}" | jq -er '.status')
    case "$status" in
        succeeded) break ;;
        failed|canceled|awaiting_reconciliation) die "Request $id ended as $status. Inspect its trace." ;;
    esac
    delay=$(header retry-after)
    if [[ "$delay" =~ ^[1-9][0-9]{0,3}$ ]]; then
        ((delay < deadline - SECONDS)) || die "Request $id is still active. Reopen its status URL."
        sleep "$delay"
    else
        sleep 0.25
    fi
done
[[ "$status" == succeeded ]] || die "Request $id is still active. Reopen its status URL."

result=$(http "$api$status_path/result" "${auth[@]}")
digest=$(jq -er 'select(.result.images | length == 1) | .result.images[0] |
    select(.content_type == "image/png" and .artifact.slot == 0) | .artifact.sha256' <<< "$result")
[[ "$digest" =~ ^[a-f0-9]{64}$ ]] || die "The result is missing its PNG checksum."
trace=$(http "$api$status_path/trace" "${auth[@]}")
jq -e --arg id "$id" '.evidence.request_id == $id and (.evidence.routing.attempts | length == 1)' \
    <<< "$trace" >/dev/null || die "The trace did not record exactly one provider attempt."
output=$(mktemp -d "${TMPDIR:-/tmp}/tokencraft-image.XXXXXXXX")
http -o "$output/image.png.partial" "$api$status_path/artifacts/0" "${auth[@]}"
hash=$(openssl dgst -sha256 "$output/image.png.partial")
[[ "${hash##* }" == "$digest" ]] || die "The artifact did not match its checksum."
mv -- "$output/image.png.partial" "$output/image.png"
printf '%s\n' "$trace" > "$output/trace.json"
printf 'Verified PNG %s/image.png\nSaved trace  %s/trace.json\n' "$output" "$output"
