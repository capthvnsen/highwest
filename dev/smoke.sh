#!/bin/sh
# The H1 golden path on this machine: sign in as the made-up admin, add a contact, see it after
# a restart of HighWest; the viewer cannot add. Leaves the stack running with KEEP=1.
set -eu
cd "$(dirname "$0")/.."
PORT=${HW_DEV_PORT:-48480}
URL=http://localhost:$PORT
scripts/prune-builds.sh
scripts/build-voice.sh >/dev/null 2>&1
docker build -q --network none -t highwest-dev-app . >/dev/null 2>&1
docker build -q --network none -f dev/signer/Dockerfile -t highwest-dev-signer . >/dev/null 2>&1
compose() { docker compose -f dev/compose.yaml "$@"; }
[ "${KEEP:-}" = 1 ] || trap 'compose down -v >/dev/null 2>&1' EXIT
compose up -d >/dev/null 2>&1
up() { i=0; until curl -fsS -o /dev/null -b dev_person=admin "$URL/contacts"; do i=$((i+1)); [ $i -lt 50 ] || { echo "FAIL: not up"; exit 1; }; sleep 0.2; done; }
fail() { echo "FAIL: $*"; exit 1; }
up
as() { who=$1; shift; curl -sS -b "dev_person=$who" "$@"; }
add() { as "$1" -o /dev/null -w '%{http_code}' -X POST -H "Origin: $URL" --data-urlencode "first_name=$2" --data-urlencode "last_name=Smoke" "$URL/contacts"; }

page=$(as admin "$URL/contacts")
echo "$page" | grep -q 'Local test sign-in' || fail "no test sign-in bar"
[ "$(add admin "Ada$$")" = 303 ] || fail "admin could not add"
as admin "$URL/contacts" | grep -q "Ada$$ Smoke" || fail "added contact not listed"
compose restart highwest >/dev/null 2>&1
up
as admin "$URL/contacts" | grep -q "Ada$$ Smoke" || fail "contact gone after restart"
as viewer "$URL/contacts" | grep -q 'Add contact' && fail "viewer sees Add contact"
[ "$(add viewer "Vic$$")" = 403 ] || fail "viewer could add"
as admin "$URL/contacts" | grep -q "Vic$$" && fail "viewer's contact was saved"
[ "$(as admin -o /dev/null -w '%{http_code}' -X POST -H 'Origin: https://other.example' --data first_name=X "$URL/contacts")" = 403 ] || fail "cross-site POST accepted"
curl -fsS "$URL/u/AAAAAAAAAAAAAAAAAAAAAA" | grep -q '>Unsubscribe</button>' || fail "no unsubscribe page"
curl -sS -X POST "$URL/u/AAAAAAAAAAAAAAAAAAAAAA" | grep -q "This link doesn" || fail "unsubscribe POST not answered"
curl -sS -X POST --data email=a%40example.com "$URL/f/AAAAAAAAAAAAAAAAAAAAAA" | grep -q "taking answers" || fail "form post not answered"
curl -sS "$URL/b/AAAAAAAAAAAAAAAAAAAAAA" | grep -q "This page doesn" || fail "booking page not answered"
curl -sS "$URL/b/m/AAAAAAAAAAAAAAAAAAAAAA" | grep -q "This page doesn" || fail "manage link not answered"
[ "$(curl -sS -o /dev/null -w '%{http_code}' -X POST "$URL/c/AAAAAAAAAAAAAAAAAAAAAA")" = 404 ] || fail "incoming-call post not answered"
echo "ok: the public paths are answered without sign-in"
echo "ok: admin added a contact, it survived a restart, the viewer cannot add, cross-site POST refused"
key=$(as admin -X POST -H "Origin: $URL" --data "name=Smoke&access=read" "$URL/settings/keys" | grep -o 'hw_[A-Za-z0-9_-]\{43\}' | head -1)
[ -n "$key" ] || fail "no key made"
api() { curl -sS -X POST -H "Authorization: Bearer $key" -H 'Content-Type: application/json' "$@"; }
api -d '{}' "$URL/api/v1/list_contacts" | grep -q "Ada$$" || fail "the key could not read"
api -d '{"firstName":"Kay"}' "$URL/api/v1/add_contact" | grep -q '"not_allowed"' || fail "a read only key could write"
curl -sS -b dev_person=admin -X POST "$URL/api/v1/list_contacts" | grep -q '"bad_key"' || fail "a browser sign-in passed for a key"
echo "ok: a key reads through the public path without sign-in, cannot write when read only, and a sign-in is no key"
