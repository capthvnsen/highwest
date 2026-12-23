# Statements: who is asking

Every request to HighWest except `GET /healthz`, the public paths (`/f/`, `/u/`, `/h/`, `/c/`, `/b/`, `/.well-known/oauth-*`, `/oauth/register`, `/oauth/token`, platform-calls.md), `/api/v1` and `/mcp` (which read no statement and want a key of their own) carries one signed statement in the `x-tent-identity` header. `/oauth/authorize` is not a public path: it needs a person. HighWest has no passwords, sessions or user table. Plain `x-tent-email`, `x-tent-name` and `x-tent-role` headers are ignored. All of this holds unless `HW_SIGN_IN=built-in` (below).

## Format

A compact JWT signed with ES256 (P-256, signature as raw `r || s`, base64url without padding).

Header: `alg` = `ES256`, `kid` = a key in the key set, `typ` as below.

Standard claims on every kind: `iss` = `HW_ISSUER`, `aud` = `HW_INSTALL_ID` (a single string), `iat`, `exp` (seconds since 1970), `kind`, `jti`.

| `kind` | `typ` | Longest life (`exp - iat`) | Further claims | Accepted on |
|---|---|---|---|---|
| `person` | `bw-person+jwt` | 300 s | `email`, `name`, `role` (`viewer`, `member`, `admin`) | every path except `/_bw/*`, `/healthz`, `/api/v1`, `/mcp` and the public paths |
| `agent` | `bw-agent+jwt` | 60 s | `email` and `name` of the approving person, `role` (`viewer` or `member`), `act` = `{"id", "name"}` (`id` 1 to 128 characters), and for `start_workflow` and `retry_workflow_run` only `approved` (tools.md) | `/_bw/tools/*` |
| `platform` | `bw-platform+jwt` | 60 s | `sub` = `bluewest`, `use` = `wake-at`, `make-key` or `revoke-key`; the key uses have further claims below | the path that use names in platform-calls.md |
| `visitor` | `bw-visitor+jwt` | 60 s | `bucket` (1 to 128 characters); no `jti` needed | `/f/`, `/u/`, `/h/`, `/c/`, `/b/` and the OAuth public paths only |

A visitor statement says which signed-out visitor a host is forwarding, for the limits and nothing else. It is optional: a public request without a good one is counted by the address it came from, and is not refused. It is not one use: a replay only counts against the same visitor's limits, and keeping each one would be a database write for every stranger.

A platform statement with `use` = `make-key` or `revoke-key` also carries the person who clicked: `email`, `name` and `role` (`viewer`, `member` or `admin`; the call itself is open only to an admin). Both carry `act.id`, the hosting platform's agent id: 1 to 128 characters of `A-Z a-z 0-9 - _`, never starting `key-`. For `make-key`, `act.name` is a non-empty name after trimming whitespace at its ends (only the first 43 characters are used) and `access` is `read` or `change`. For `revoke-key`, `act.name` is not needed and `keep` is optional; when present it is exactly a key id HighWest returned (`key-` and 12 characters of `A-Z a-z 0-9 - _`).

## Checks

HighWest refuses a statement (401, treated as signed out) unless all hold:

1. Three parts; header `alg` is `ES256`; `typ` and the `kind` claim both match the path.
2. `kid` names a key in the set at `HW_IDENTITY_URL` (a JWKS document, `{"keys": [...]}`, EC P-256 keys). HighWest reads keys only from that URL and caches them 5 minutes. A statement whose `kid` is known never waits: stale keys are refreshed in the background. A statement with an unknown `kid` waits for a running fetch, or starts one at most 2 s after the last one ended. Each fetch, name lookup included, is cut off after 3 s. While fetches fail, retries back off up to 30 s and the last keys read are still used, but never once they are more than 25 hours old.
3. The signature verifies.
4. `iss` equals `HW_ISSUER` and `aud` equals `HW_INSTALL_ID` exactly.
5. `exp` is in the future, `iat` is at most 60 s ahead, and `exp - iat` is within the kind's longest life.
6. The kind's further claims are present and valid; an agent's `role` is never `admin`; an agent's `approved`, when present, is an object.
7. For `agent` and `platform`: `jti` (1 to 128 characters) has not been seen before. HighWest keeps each one in its database until `exp`, so a repeat is refused even after a restart.

Roles are read fresh from every statement; HighWest stores none.

## Built-in sign-in

With `HW_SIGN_IN=built-in`, HighWest signs people in itself and reads no statement of any kind: `x-tent-identity` is ignored on every path, so person, agent, platform and visitor statements are all refused, `/_bw/*` answers `401` `{"error":"signed_out"}`, and `HW_ISSUER`, `HW_INSTALL_ID` and `HW_IDENTITY_URL` are not needed. `/api/v1` and `/mcp` take keys as before.

A person is a row in HighWest's own list (Settings, People), with a role of `viewer`, `member` or `admin`. A page request is that person's when it carries a session cookie: `__Host-hw_session` when `HW_PUBLIC_URL` is https, otherwise `hw_session`; `HttpOnly`, `SameSite=Lax`, `Path=/`, `Secure` on https, and a random 32-byte value kept only as SHA-256. A session lasts 30 days from its last use (moved on at most once a day), and ends on sign-out, on Sign out everywhere, and at once when the person is removed. The person's email, name (a name HighWest already holds for that email, or else the email) and role are read fresh on every request, so a role change applies on the next one. Every other rule in this file about what a person may do is unchanged, and the same-origin check on every `POST` still applies.

`/sign-in` and `/sign-in/<token>` are open to anyone in this mode (platform-calls.md). Without a session every other page answers `401`, pointing at `/sign-in`.

