#!/usr/bin/env sh
# Usage: GLITCHTIP_URL=http://localhost:8000 scripts/glitchtip.sh
# The tests' GlitchTip (a real one: the error reports are tried against it, never a fake): makes
# its test account, the organization `theca` and its team `theca` when there are none, and
# prints an API token of that account on stdout (everything else goes to stderr). Idempotent:
# run again, it makes nothing twice. A GLITCHTIP_TOKEN still valid is printed as it is. Waits up
# to three minutes for GlitchTip to answer (its container migrates an empty database first).
# Dev and CI only: registration is open there, and the account's password is not a secret.
set -eu

url=${GLITCHTIP_URL:?GLITCHTIP_URL is required, e.g. http://localhost:8000}
url=${url%/}
email=tests@example.com
password='a throwaway test password 8f3k29x'
say() { echo "$*" >&2; }

jar=$(mktemp)
trap 'rm -f "$jar"' EXIT

attempt=0
until curl -sf "$url/_health/" >/dev/null 2>&1; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 180 ] || {
        say "GlitchTip doesn't answer at $url"
        exit 1
    }
    sleep 1
done

if [ -n "${GLITCHTIP_TOKEN:-}" ] &&
    curl -sf -H "Authorization: Bearer $GLITCHTIP_TOKEN" "$url/api/0/users/me/" >/dev/null 2>&1; then
    echo "$GLITCHTIP_TOKEN"
    exit 0
fi

# The account, through allauth's browser API: a CSRF cookie, then the same token in a header
# (and an Origin, which must be GlitchTip's own domain)
csrf() { awk '$6 == "csrftoken" { print $7 }' "$jar" | tail -n 1; }
curl -sf -c "$jar" -b "$jar" "$url/_allauth/browser/v1/config" >/dev/null
session_post() { # <path> <json body>: the answer, whatever its status
    curl -s -c "$jar" -b "$jar" -X POST -H "X-CSRFToken: $(csrf)" -H "Origin: $url" -H "Referer: $url/" \
        -H 'Content-Type: application/json' -d "$2" "$url$1"
}
body="{\"email\":\"$email\",\"password\":\"$password\"}"
# A new account is signed in by its signup; an existing one refuses it (400) and logs in
session_post /_allauth/browser/v1/auth/signup "$body" >/dev/null
session_post /_allauth/browser/v1/auth/login "$body" >/dev/null
curl -sf -c "$jar" -b "$jar" "$url/_allauth/browser/v1/auth/session" >/dev/null || {
    say "the test account can't sign in to GlitchTip at $url"
    exit 1
}

token=$(session_post /api/0/api-tokens/ '{"scopes":65535,"label":"tests"}' |
    sed -n 's/.*"token": *"\([^"]*\)".*/\1/p')
[ -n "$token" ] || {
    say "GlitchTip gave no API token"
    exit 1
}

# The organization and its team, with that token. Already there: refused, which is fine
api() { # <method> <path> <json body>
    curl -s -o /dev/null -X "$1" -H "Authorization: Bearer $token" -H 'Content-Type: application/json' -d "$3" "$url$2"
}
api POST /api/0/organizations/ '{"name":"Theca"}'
api POST /api/0/organizations/theca/teams/ '{"slug":"theca"}'
curl -sf -H "Authorization: Bearer $token" "$url/api/0/teams/theca/theca/" >/dev/null || {
    say "GlitchTip has no team theca/theca"
    exit 1
}
echo "$token"
