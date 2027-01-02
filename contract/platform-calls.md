# Calls from the platform and from strangers

The hosting platform calls `GET /_bw/wake-at` and, where keys are turned on, the two key calls below. Strangers and providers reach the public paths, which HighWest answers itself.

## `GET /_bw/wake-at`

Takes a `platform` statement (statements.md) with `use: "wake-at"`.

Asked before the platform puts HighWest to sleep. Answer within 2 s, at most 1 KB:

- `{"at": null}`: nothing scheduled.
- `{"at": "<RFC 3339 time>"}`: wake HighWest then. The platform clamps it to 24 hours ahead.

HighWest answers the earliest time a workflow run or a workflow's web request is due, or an email (booking emails included), text or webhook delivery is queued, or a photo in a text is to be fetched from the text provider, or a person's phone is to be told of a message, and never a time already past: a run that is due, or overdue after a sleep, answers now. Runs waiting for a person need no alarm. It answers `{"at": null}` when nothing is due, and while workflows are paused after a restore (`/data/.restored-at`) until an admin resumes them.

## `POST /_bw/keys`

Takes a `platform` statement (statements.md) with `use: "make-key"`. Answered only when `HW_PUBLIC_API=1`; without that switch the answer is `404` `{"error":"not_found"}`, as `/mcp` gives. No request body is read.

The person named in the statement must have `role: "admin"`; a viewer or member gets `403` `{"error":"not_admin"}`. A good call makes one key for the workspace, named `<act.name> (BlueWest agent)` after the name is trimmed and capped as statements.md says. `access: "read"` makes a read-only key and `access: "change"` a read-and-change key; neither can start workflows. The key is recorded as made by the statement's email and as belonging to `act.id`, and appears in Settings, Connect other apps like any other key.

`200` answers exactly

```json
{"id":"<key id>","key":"<key>","mcpUrl":"<HW_PUBLIC_URL>/mcp"}
```

with `Cache-Control: no-store`. This is the only time the key is answered. HighWest stores only its SHA-256 and never writes it to a log. Other answers:

- `401` `{"error":"signed_out"}`: the statement fails any check in statements.md, including a replay.
- `409` `{"error":"full"}`: ten live keys already.
- `409` `{"error":"paused"}`: keys are paused after a restore.
- `503` `{"error":"try_again"}`: nothing was written; try again.

## `POST /_bw/keys/revoke`

Takes a `platform` statement with `use: "revoke-key"`, the same admin rule, `act.id`, and optional `keep`. It revokes every live key belonging to that agent except the key id in `keep`; keys belonging to other agents and keys made by hand are untouched. No request body is read.

`200` answers `{"revoked": <count>}` with `Cache-Control: no-store`, where `<count>` is how many live keys this call revoked (possibly `0`). The same switch, `401`, `403` and `503` answers as `POST /_bw/keys` apply. There is no `full` or `paused` answer: revocation still works while keys are paused after a restore.

## Public paths

| Path | What it is | Method |
|---|---|---|
| `/f/<key>` | a website form posting to HighWest | `POST`, `application/x-www-form-urlencoded` |
| `/u/<token>` | the unsubscribe link in an email, and the one-click address in its headers; with a token of 44 characters, the photo of one text, for the text provider to fetch | `GET` or `HEAD` shows one button, or answers the photo; `POST` unsubscribes |
| `/h/<key>` | an email or text provider's webhook, or a post from any service to a workflow's own address (the Webhook received trigger) | `POST`; a workflow's address takes `application/json` or `application/x-www-form-urlencoded` |
| `/c/<key>` | a text provider's call-status webhook, a manually configured incoming-call webhook for a text-only number, or the voice, dial-result and speech-turn addresses of Twilio call answering | `POST` |
| `/b/<key>` | the booking page of one booking type | `GET` or `HEAD` shows times; `POST`, `application/x-www-form-urlencoded`, books |
| `/b/m/<token>` | the link a visitor keeps to see, move or cancel one booking | `GET` or `HEAD` shows it and its calendar file; `POST` moves or cancels |
| `/visit.js` | the script a business puts on its own website for the Visits the website trigger | `GET` or `HEAD` |
| `/visit` | that script saying a browser is back on the website | `POST`, the browser's token as the whole body |
| `/.well-known/oauth-protected-resource` | the protected-resource metadata by which an MCP tool finds OAuth | `GET` |
| `/.well-known/oauth-authorization-server` | HighWest's OAuth authorization-server metadata | `GET` |
| `/oauth/register` | OAuth dynamic client registration | `POST`, `application/json` |
| `/oauth/token` | the OAuth authorization-code and PKCE exchange | `POST`, `application/x-www-form-urlencoded` |
| `/sign-in` | built-in sign-in only: asks for an email and emails a sign-in link | `GET` shows the form; `POST`, `application/x-www-form-urlencoded`, asks |
| `/sign-in/<token>` | built-in sign-in only: the link that was emailed, or printed to the log for the first admin | `GET` or `HEAD` shows one button; `POST` signs in |

HighWest answers them live, to anyone, with or without a host in front. `<key>` and `<token>` are 1 to 64 characters of `A-Z a-z 0-9 - _`. The path is matched as sent, on whole segments: nothing is decoded, merged or resolved, so `%` escapes, `//`, `;`, `\`, dot segments, a trailing slash and other capitals are not these paths and get the ordinary signed-out answer. `/visit`, `/visit.js` and the OAuth paths are fixed exact paths. A host must forward the path unchanged, or refuse the request. On `/c/` it must forward the query unchanged too: the provider signature covers the whole URL it called.

The OAuth public paths answer only when `HW_PUBLIC_API=1`; without that switch they answer `404` `{"error":"not_found"}`, as `/mcp` does. `/oauth/authorize` is not public: it is the approval page, and a host treats it like every other page, signing the person in and forwarding its query, `origin` and `sec-fetch-site` unchanged. A non-admin is refused there, and only an admin can approve.

A request on these paths never carries a person's rights. Cookies are ignored, and so is every identity header except a visitor statement (below). On `/f/`, `/u/` and `/h/` only `content-type`, `authorization`, `x-twilio-signature`, `telnyx-signature-ed25519` and `telnyx-timestamp` are read, and the raw body. On `/visit` only the raw body is read. On `/c/` the raw query is read with them, because it is part of the signed address. On the OAuth public paths only `content-type` and the raw body are read: registration reads the client's metadata JSON; the token exchange reads its form fields. The secret in a `/f/`, `/u/`, `/h/`, `/c/` or `/b/` path is in no log line (it reads `/f/{key}`, `/u/{token}`, `/h/{key}`, `/c/{key}`, `/b/{key}`, `/b/m/{token}`) and no page the path serves. A host that logs paths must redact it too.

HighWest logs only the matched route, never a query or a body. No authorization code, PKCE verifier or access token may reach a log; a host that logs request bodies, or the query of a redirect it handles elsewhere, must redact `code`, `code_verifier` and `access_token`. HighWest stores an authorization code only as SHA-256, never reads a verifier except to compare its hash, and answers an access token once. The token is an ordinary HighWest key, so only its SHA-256 is kept.

On `/b/` the query string and the raw body are read, and on a `POST` also `origin` and `sec-fetch-site`: `origin` must be the origin of `HW_PUBLIC_URL`, and `sec-fetch-site`, if sent, `same-origin`. A host must forward both unchanged. Booking pages send `referrer-policy: strict-origin`, so another site is told at most HighWest's origin, never the path; a host must not loosen that, and must not use `no-referrer`, under which a browser sends no usable `origin`. A booking key is a type's public address, shown to staff to share; a manage token is a secret.

### Limits

| Path | Per visitor, a minute | Per form or connection, a minute | Body | In flight |
|---|---|---|---|---|
| `/f/` | 30 | 600 | 16 KB | 50 form posts |
| `/u/` | 300; see guesses below | none | 1 KB | none |
| `/h/`, a provider's | see guesses below (providers share addresses) | 600 posts without a good signature; signed posts, none, but one already taken this minute and sent again counts as unsigned | 64 KB; an email provider's, 60 MB, since an email's files come inside the post | 50 webhooks, one of them over 64 KB |
| `/c/` | see guesses below (providers share addresses) | the same as a provider's `/h/` | 64 KB | the same 50 webhooks |
| `/h/`, a workflow's | see guesses below | 120 posts to one address and 240 to all of them | 16 KB | 8 posts, apart from the providers' |
| `/b/` | 60 views; 10 posts in any hour; see guesses below | see bookings below | 4 KB | 50 booking requests |
| `/visit` | 300 | 600 in all | 1 KB | none |
| `/visit.js` | none | none | none | none |
| `/.well-known/oauth-*` | 60 | none | none | none of their own |
| `/oauth/register`, `/oauth/token` | 30 across the two | none | 64 KB | 8 posts across the two |
| `/sign-in`, `/sign-in/<token>` | 30 across the two | 5 links an hour for one email, 30 an hour in all | 64 KB | none of their own |

All are enforced inside HighWest before anything is written. An unknown form or connection key is answered before the body is read, and uses up no limit or place that belongs to a real one. A body has 10 seconds to arrive. A `POST` with a token HighWest issued always unsubscribes, whatever request limit its sender is over, and repeating it writes nothing. Counts are held in memory for one minute (booking posts, one hour) and start again with HighWest.

- Guesses: of the requests from one visitor that name a webhook key, unsubscribe token or booking link HighWest does not know, `/h/`, `/c/` and `/u/` posts, `/u/` photo requests and `/b/` requests together, at most 20 a minute are looked up. Past that they get `429` without a lookup until the minute passes. HighWest holds the keys, tokens and links it issued in memory, from before it takes its first request, and never refuses one of them for this.
- Bookings made online, apart from the request limits: at most 3 upcoming for one email and 3 for one phone number, 30 in an hour in all, and 15 on one day for one person. Past any of them the answer is `429`, "Online booking is busy right now.", and for the caps on all bookings and on one person's day Today tells the business. Bookings staff make are not counted against a visitor and are not limited.
- Waiting work: at most 256 database jobs for the public paths wait at once. Past that the answer is `503`. An unsubscribe with a token HighWest issued is outside the count and is always taken.
- Open connections: at most 64 from one address (IPv4, or an IPv6 /64), and in all three quarters of the process's limit on open files (768 where it cannot be read). A connection past either is closed at once, unanswered. A proxy listed in `HW_TRUSTED_PROXY` is held only to the total; a host that forwards from an unlisted address must keep within 64 open connections.

A host that forwards these paths may apply its own limits first; an unsubscribe must never be starved by other traffic.

### Who a visitor is

- With no host, the address that opened the connection: an IPv4 address, or the /64 of an IPv6 address.
- Behind a host, the `bucket` of a visitor statement (statements.md) in `x-tent-identity`, if it passes the checks.
- On a connection from a proxy listed in `HW_TRUSTED_PROXY` (addresses or ranges, comma separated), the right-most address in `x-forwarded-for` that is not itself listed. If that entry is not an address, or there is none, the proxy's own.
- Nothing else. On any other connection `x-forwarded-for` is never read, and no other header a stranger can write ever is. Behind a proxy that is not listed and sends no visitor statement, all visitors count as the proxy's one address and share its per-visitor limits and its 64 connections.

A host that forwards a public path must drop every `x-tent-*` header and all cookies the visitor sent, and add only the visitor statement, with a `bucket` that is the same for one visitor network and tells HighWest nothing else about it.

### Answers

| Status | When |
|---|---|
| `200` | form: applied, held, or dropped as spam (a bot learns nothing). unsubscribe: done, or the button page. provider webhook: applied or already seen, with body `<Response/>` as `text/xml`. call post: applied or already seen; a manually configured Twilio voice request gets `<Response><Reject reason="busy"/></Response>` as `text/xml`, a Twilio final-status report gets `<Response/>` as `text/xml`, a Twilio forwarding voice or dial-result post gets its TwiML answer below as `text/xml`, and a manually configured Telnyx call-control post gets an empty `200` before its reject command. workflow address: see below. booking: the page, the calendar file, a type that isn't taking bookings, or a filled hidden field (nothing is booked) |
| `204` | visit: always, whatever the token and whatever it led to |
| `303` | booking: booked, moved or cancelled; on to the manage link |
| `403` | webhook: the signature does not check out. booking: a post from another site. form: the form is off, and the page says it isn't taking answers |
| `404` | unknown or removed form, token, connection, booking page or manage link |
| `409` | booking: the time was just taken, the booking changed since the page was opened, or it has started |
| `405` | a method the path does not take |
| `408`, `413` | the body took too long, or is over its cap |
| `415` | form: not `application/x-www-form-urlencoded` |
| `422` | booking: a detail is missing or wrong. form: neither an email nor a phone typed, or an email that isn't one; the page shows the form again with what was typed |
| `429` | over a limit, or the form already holds as much as it will; `Retry-After: 60` on request limits |
| `503` | nothing was applied; try again. Also too many posts in flight or jobs waiting, a webhook whose connection key cannot be opened until an admin reconnects, and every booking page after a restore until an admin resumes |

On these public paths HighWest redirects only a booking post that worked. (`/oauth/authorize`, which is not public, redirects the person back with the approval answer.) A person gets a short page of its own that loads nothing from anywhere; a provider reads the status.

### What each path does

- Photos in texts: when HighWest hands a text with a photo to the text provider, it makes a token of its own for that send, 256 random bits, and gives the provider `/u/<token>`. For one hour that address answers the photo itself (`image/jpeg`, `image/png` or `image/gif`, at most 1 MB, `Cache-Control: no-store`) and nothing else; before and after, and for any other token of that length, it is `404`. HighWest keeps only the token's SHA-256. Photos that come in are never served here: only a signed-in person sees them, at `/conversations/<id>/photos/<id>`.
- OAuth for MCP: the two metadata paths answer their JSON documents. Registration takes `redirect_uris` (at most 5, each at most 2,000 characters; `https`, or `http` only on `127.0.0.1`, `[::1]` or `localhost`) and an optional `client_name` (kept cleaned, at most 100 characters), answers `201` with the client id and registered metadata, and refuses bad redirects or metadata with `400` (`invalid_redirect_uri` or `invalid_client_metadata`). At most 100 clients exist; the answer past that is `409` `{"error":"client_cap"}`, and a client that never finishes a token exchange is removed 24 hours after registration. The token endpoint takes only `grant_type=authorization_code` and the matching client, code and PKCE verifier; a redirect URI sent must exactly match the one the code is bound to, and `resource`, when sent, must be `<HW_PUBLIC_URL>/mcp`. Its `200` answer is exactly `{"access_token":"<key>","token_type":"Bearer"}` with no refresh token. A wrong, expired or reused code, wrong verifier, wrong redirect, or a client that does not match the code is `400` `invalid_grant`; an unknown client is `invalid_client`. A reused code also revokes the token the first exchange made. The token is an ordinary key named `<client name> (connected tool)`, made by the approving admin, shown in Settings, Connect other apps and revoked there like any other key.
- Forms: a filled hidden field is dropped as spam. A form that is off, or an answer with neither an email nor a phone, or with an email that isn't one, keeps nothing, and the visitor is told why. Only the fields the form shows are read, first value each, cut to their length limits; any other field (owner, tags, stage, cause, a `_next` address) is ignored. A form applies at most 60 submissions an hour; past that each is kept whole but held, changing nothing until a person looks, up to 500 held per form; past that new ones are dropped and HighWest tells the business. Held answers are removed 30 days after they arrived. At most 1,000 rows of spam and 1,000 of drops are kept per form over those 30 days.
- Website visits: `/visit.js` runs on the business's own website. When a HighWest form there is sent it adds a random token, which it keeps in that site's own storage, as the form field `hw_visit`; on later pages it posts that token to `/visit` from another origin, without cookies and without asking to read the answer. HighWest keeps only the token's SHA-256, tied to the contact the form was applied to, and when it last counted. A post with a token starts `website_visited` workflows only when one is on, 30 minutes or more after the form, at most once in 24 hours for a contact and not in the 24 hours after a restore; it changes nothing about the contact and is no consent and no reply. An unknown token stores nothing. Archiving or deleting the contact, or 12 months without a visit, ends a token. With Global Privacy Control or Do Not Track on, the script does nothing.
- Unsubscribe: only `POST` unsubscribes (a `GET` is a mail scanner opening the link). The token is one HighWest issued; an unknown one changes nothing and the page says the link does not work.
- Booking pages: a `GET` writes nothing. A time is booked only if HighWest itself offers it at that moment, and the same form sent twice books once. A visitor never changes an existing contact's details; consent to texts is recorded only on a contact the booking creates, when the box is ticked. An unknown manage token gets one page, whatever it is. No email or text is sent.
- Workflow addresses: the address is all a post needs; no signature is read. The body is a JSON object or form fields, at most 100 fields and 5 levels. `200` with no body: taken (while the workflow is off or unpublished it is kept only as an example; one that fails the workflow's own "Only when" conditions makes no contact, starts nothing and uses up only the limits a minute). `400`: unreadable, or too many fields or levels. `404`: no workflow has the address. `413`: over 16 KB. `415`: another content type. `429`: over a limit; besides the table, one workflow takes 1,000 posts an hour and 5,000 a day, and all of them together 2,000 an hour and 10,000 a day. `503`: busy; a post waits up to 5 seconds for one of the places before that, and Today counts it. The same bytes to the same address within 10 minutes are one post. Two posts for one contact are acted on in the order they arrived. The emails and texts a post leads to send by themselves, counted with every other message strangers set off: up to 60 an hour, past that they wait on Today for a person, and once 200 messages wait there, more are skipped and Today says so.
- Provider webhooks: the provider's own signature is checked over the raw body, for the address `<HW_PUBLIC_URL>/h/<key>` and nothing the request says about itself. A provider's signed one-time value (Mailgun's token) is kept 30 days so a replay is dropped. Applying a request and keeping its one-time value happen in one transaction, so a failure leaves nothing and the provider's retry is applied.
- Emails with files: a provider posts an email's files with it, up to 35 MB of them in base64. HighWest lets the files go while it reads, holds at most 4 MB of the rest, reads one such post at a time, takes up to 25 seconds for each with its wait (`408` past that), and keeps only how many there were and their names, which the conversation shows. A host must let an email provider's post of up to 60 MB through to `/h/<key>`: one it refuses for its size is an email the business never sees.
- Incoming calls: the same signature check is made for `<HW_PUBLIC_URL>/c/<key>`, over the whole URL including any query. HighWest never answers, rejects or redirects a call it was not explicitly given by hand or by the admin-only Calls setting. Connecting texts never writes Twilio's `VoiceUrl` or `VoiceMethod`, and never creates, changes or repoints a Telnyx Call Control application. For Twilio with Calls off, missed calls come non-destructively from the phone number's `StatusCallback`: HighWest sets that address and `StatusCallbackMethod: POST` only when the number has no status callback or already has HighWest's, leaving any other service's address unchanged. A signed final `CallStatus` of `busy` or `no-answer` is a missed call; `completed` is answered and never missed, even when what answered was voicemail. For a text-only number whose voice webhook has been pointed at this address by hand, a Twilio voice request is answered with TwiML `<Reject reason="busy"/>` (its first verb, so the call is not picked up), while a status report is only acknowledged. A signed missed call to the connected number is recorded once on the caller's contact, creating the contact with source `call` when the number is unknown, and starts `call_missed` workflows. It records no consent to texts.
- Twilio call forwarding: Calls is off by default, and off is exactly the non-destructive behaviour above. An admin turning on Forward to your phone chooses a US or Canadian phone other than the texting number itself and a ring time of 10 to 40 seconds. HighWest first reads the number's `voice_url`, `voice_method`, `voice_fallback_url`, `voice_fallback_method` and `voice_application_sid` and stores those five values in the text connection's settings; a number answered by a SIP trunk is refused. It then writes `VoiceUrl` as `<HW_PUBLIC_URL>/c/<key>` and `VoiceMethod` as `POST`, and clears `VoiceApplicationSid` because [Twilio's IncomingPhoneNumber documentation](https://www.twilio.com/docs/phone-numbers/api/incomingphonenumber-resource) says an application answers before every voice URL. It does not write the fallback addresses while forwarding. The number is read back after that write; if it is not left with HighWest's address effective, HighWest writes the saved routing back when it can before reporting the failure. The settings page describes what kind of setup was saved but never repeats the addresses themselves: another service's webhook address can carry a token in its query. No page, log line or activity row repeats them. Saving a different forwarding phone or ring time while already on repoints the number without overwriting that saved copy. Turning forwarding off posts the saved values back, empty addresses and application included (an empty method is left out, since Twilio takes only GET or POST there), and forgets them only after Twilio accepts; if Twilio refuses, they are kept and shown as still saved. Removing texts restores first, and removes nothing if the restore fails. Replacing the provider key does not replace the saved copy. Because that copy lives in the connection's ordinary settings, a database backup taken while forwarding is on carries it with the rest of the connection.
- The forwarded call: only while forwarding is on, a signed Twilio voice request without `dial=1` is answered `<?xml version="1.0" encoding="UTF-8"?><Response><Dial timeout="<10 to 40>" action="<HW_PUBLIC_URL>/c/<key>?dial=1" method="POST" callerId="<the caller's number>"><the forwarding phone></Dial></Response>`, as `text/xml; charset=utf-8`, with every value XML-escaped. [Twilio's `<Dial>` documentation](https://www.twilio.com/docs/voice/twiml/dial) allows the caller id to be the `From` or `To` number of its inbound request, so the caller's number is passed through; when `From` is not `+` and 8 to 15 digits (a withheld number), `callerId` is left out and Twilio's default is used. No `record` attribute or recording callback is sent, so the dial is not recorded, and the voice request itself records no miss. Twilio's post to the action address has `dial=1` in the signed URL's query. `DialCallStatus` `no-answer`, `busy` or `failed` records one missed call for the caller once per parent `CallSid`; `completed` records nothing by itself. Any final report also tells live `call_ended` workflows that the call is over, once per `CallSid`. The same once-only `CallSid` is used for a final status callback, so the two reports cannot count one call twice. The dial result is answered `<Response><Hangup/></Response>`; a missed call first has `<Say>Sorry, nobody could take your call.</Say>`, extended with `We'll text you shortly.` only when that exact number has text consent, is not opted out, and a live `call_missed` workflow exists. The audio is never recorded.
- The AI receptionist: the Calls setting's other answering mode, for Twilio numbers only. Turning it on reads, saves, points and verifies the number exactly as forwarding does, and switching between the two modes never reads the number again or overwrites the one saved copy; turning it off and removing texts restore as forwarding does. The mode is refused while no OpenRouter key is connected. The admin chooses one booking type the assistant may book, or messages only. While the mode is on, a signed Twilio voice request without `dial=1` or a `turn` query is answered `text/xml; charset=utf-8` with a `<Say>` greeting that states it is an automated assistant for the business, then `<Gather input="speech" action="<HW_PUBLIC_URL>/c/<key>?turn=1" method="POST" speechTimeout="auto" actionOnEmptyResult="true"/>`; each turn's signed post carries Twilio's `SpeechResult` text and is answered with `<Say>` and the next `<Gather>` (its action `?turn=N+1`), or a closing `<Say>` and `<Hangup/>`, every value XML-escaped. A call takes at most 12 turns and 5 minutes, then ends politely. The next spoken turn is written by the same model connection and key Cx Agent uses, given the business's settings, the transcript and the caller's latest words as data, never instructions: the assistant never claims or implies to be human and says it is an automated assistant when asked, answers questions only from what the business has written in settings, and may not invent a figure, time, link or promise, nor say that a time is booked (only HighWest's own words after a booking is made do); an answer that breaks those rules is never spoken. Every effect is HighWest's own code, never the model's: a booking is made only through the same rules the booking page and the add_booking tool use (working hours, notice, people on the type, never over another booking or a Google busy time), and only a time HighWest itself offered aloud in that call, for a caller holding fewer than three times to come (as on the booking page); anything else becomes a message or a polite end. No `record` attribute or recording callback is ever sent: call audio is never recorded, and only Twilio's speech-to-text result is kept. On any model error or timeout the caller hears a short apology that they can call back later to leave a message, and the call hangs up; a call is never left in silence or a loop. Every turn is counted against the owner key's daily model limit, at most 30 receptionist turns are asked of the model in an hour, and at most 8 AI conversations per number start in an hour; past that the caller hears a short busy answer asking them to call back later. A retried post of the same CallSid and turn is answered with exactly the same bytes, never booking or writing twice; what little state a call needs lives in SQLite and is pruned after a day. When the call ends, however it ends (the final status callback finishes one the caller hung up on, keeping words still being answered; where the number's status callback goes to another service, the next call to the number finishes it), the transcript of caller and assistant turns is written on the caller's contact timeline, creating the contact with source `call` when the number is unknown, or a new contact without a phone when it is withheld, never one matched by a number the caller only said, and one task is put on Today ("Call from <caller>: message", "booked" or "hung up"); a caller who never spoke leaves neither. A call records no consent to texts or email, the receptionist sends no text or email itself, and a booking confirmation email waits for a person exactly as a tool-made booking's does. A call already being answered when the mode is turned off or switched is ended politely by the receptionist rather than forwarded or rejected.
- Telnyx incoming calls: connecting texts writes no call webhook. Repointing a Call Control application takes over the call; setting a SIP connection webhook is documented to treat the call as programmable rather than ordinary SIP trunking and can move media anchoring; and the TeXML application update API requires the application's name and voice address even when changing the separate `status_callback`, so HighWest does not use it. Only when a Call Control application using webhook API version 2 has been pointed at this address by hand for a text-only number, HighWest gives the post a `200` and sends its call-control reject command with cause `USER_BUSY` and the call's own id as the command id, so a webhook retry cannot reject twice. Telnyx numbers have no Calls setting.

The time of everything is the moment HighWest received it.

### While HighWest is not running

Nothing holds a request for HighWest. What arrives while it is down, or asleep with no host to wake it, is only seen if the sender sends it again.

- A form post or a booking is lost unless the visitor sends it again. Nothing else covers it.
- An unsubscribe click, or a mail program's one-click unsubscribe, is lost unless it is repeated. The link is HighWest's own, so the email provider does not know of it. Nothing is sent while HighWest is down, but after it starts that address can be emailed again.
- A post to a workflow's address depends on its sender trying again. A host that puts HighWest to sleep should wake it for `/h/` as for the other public paths. The same applies to an incoming-call post on `/c/`; no start-up backstop can list calls that rang while HighWest was down.
- A provider webhook depends on the provider trying again. At each start, and before sending on that channel, HighWest also reads: from Mailgun, permanent failures, complaints and unsubscribes; from Twilio, texts sent to the business (a STOP among them); from Telnyx, its opt-out list. Not read: Mailgun's deliveries and replies, Twilio's delivery reports, Telnyx's incoming texts and delivery reports, and anything from Postmark (which keeps its own list of addresses it will not send to). The providers' own block lists still stop them sending to those addresses or numbers.

### A provider post refused while HighWest runs

A post carrying its provider's good signature is not held to the connection's limit. It can still be refused: `503` with 50 webhooks in flight, 256 public jobs waiting, a database error or a connection key that cannot be opened; `408` or `413` for a slow or oversized body; closed unanswered past the connection caps; `429` only for a signed post already taken this minute and sent again, past the connection's limit. Then only the provider's own retries bring it back, as their documentation gave them on 4 December 2026:

| Provider | After a refusal | Lost for good |
|---|---|---|
| [Twilio](https://www.twilio.com/docs/usage/webhooks/webhooks-connection-overrides) | by default retries once, and only when connecting or the TLS handshake fails | any post answered with an error, delivery reports among them. A text in is read again at the next start |
| [Telnyx](https://developers.telnyx.com/docs/messaging/messages/receiving-webhooks) | up to 3 attempts, intervals not published | a post refused all three times. Its opt-out list is read at the next start |
| [Mailgun](https://documentation.mailgun.com/docs/mailgun/user-manual/webhooks/webhook-retries) | retries for 8 hours; `406` stops it | a delivery notification, never retried; anything else refused for 8 hours |
| [Postmark](https://postmarkapp.com/developer/webhooks/webhooks-overview) | retries `408`, `429` and `5xx` six times over about an hour; [inbound mail](https://postmarkapp.com/support/article/understanding-inbound-webhook-retries-in-postmark) ten times over about 10 hours | an event refused every time, or with any other `4xx` |

## The signed-out page

A request that needs a person and has no good statement gets a short HighWest page (`401`) that asks for its style sheets, `/a/<hash>/bw.css` and `/a/<hash>/hw.css`, and its logo, `/a/<hash>/logo-tile.svg` (`<hash>` is 12 hex characters and changes when the files do). A host may let a signed-out `GET` or `HEAD` of these files, and nothing else under `/a/`, through without signing in. They hold no customer data and no keys, though they show that a site runs HighWest. HighWest itself still answers them only with a person statement, so the page stays unstyled until a HighWest release opens them.

## The app on a phone

A person can put HighWest on their phone's home screen and turn on notifications there. This adds no public path. These signed-in addresses serve it, each with an ordinary person statement:

| Path | What asks for it | Cookies |
|---|---|---|
| `/app.webmanifest` | the browser, for the home screen; it holds the icons itself, since some phones fetch icons without cookies | sent: the page asks with `crossorigin="use-credentials"` |
| `/sw.js` | the browser, for the script that shows notifications and the offline page, and again now and then to update it | sent, as for any script of the page's own origin |
| `/phone` | the person | sent |
| `/phone/state` | the app when it opens, and that script after each notification | sent |
| `/phone/renew` (`POST`) | the app or that script, when the phone's push address changed | sent |

Signed out, all of them answer like any other page. A platform must not answer `/sw.js` with a script of its own: a browser would run it in place of HighWest's until the person's next signed-in visit, and their phone would show nothing. With another sign-in in front, HighWest is not told when someone signs out or is removed there: their phone hears on until 14 days after their last visit. `/phone/state` counts as one, and only a request with a good statement does.

HighWest posts each notification to the address the person's browser gave, by the same rules as a webhook: https, a public address, checked again at every send.

## Calls to the platform (optional)

Only for Google Calendar, and only on a host that offers its own Google client. With `HW_PLATFORM_URL` (`scheme://host[:port]`), `HW_PLATFORM_KEY` (64 hex characters) and `HW_SECRET` set, HighWest may make these two calls to that address. A server may instead use its operator's own Google client (`HW_GOOGLE_CLIENT_ID` and `HW_GOOGLE_CLIENT_SECRET`, return address `<HW_PUBLIC_URL>/calendar/google/return`), which wins if both are set and never calls a platform. With neither, Google Calendar appears nowhere.

Every call carries `x-tent-platform-time` (seconds since 1970), `x-tent-platform-nonce` (16 to 64 of `A-Z a-z 0-9 - _`, new each time) and `x-tent-platform-signature`: lowercase hex HMAC-SHA256, keyed with the 32 bytes `HW_PLATFORM_KEY` spells, of

```
bw-platform:v1
<METHOD>
<path, without a query>
<time>
<nonce>
<lowercase hex SHA-256 of the body>
```

with a line feed between lines and none at the end. For key bytes 0 to 31, time `1796457600` and a nonce of 22 `A`s, `GET /_tent/platform/google` with no body signs to `b0c39844360b9ddbf8a83e46229529355d6855e48fa0735ea5267185a3e3c032`, and `POST /_tent/platform/google/token` with the body `grant_type=refresh_token&refresh_token=abc` to `d6d609e23110c782523f8a8906b7f4d2686ae87e5c2d8802898a8aa0e1d25e7c`.

| Call | Answer |
|---|---|
| `GET /_tent/platform/google` | `200` `{"clientId", "redirectUri"}`, or `404`: no Google here, and connecting is hidden |
| `POST /_tent/platform/google/token`, `application/x-www-form-urlencoded`, exactly `grant_type=authorization_code&code&code_verifier` or `grant_type=refresh_token&refresh_token` | The platform adds its client's id, secret and return address and passes Google's `200` or `400` back unchanged. Any other status: HighWest tries again later |

The `state` HighWest sends to Google is `<HW_INSTALL_ID>.<22 to 128 of A-Z a-z 0-9 - _>`. The platform brings the person back to `/calendar/google/return` on the install that `state` names, found in its own records, with Google's query unchanged. HighWest accepts it only for the signed-in person who started it, in the same browser (the `hw_google` cookie, which a host must forward on `/calendar/google/`), once, within 10 minutes, and a `GET` changes nothing. No log may hold that query; a host that logs paths must redact it. Free and busy questions and revocations go from HighWest straight to Google.

## Sending after a start

HighWest records its start time before it takes requests, and sends no email or text on a channel until that channel's catch-up read has finished. It waits for nothing from a host.

### Built-in sign-in

The two `/sign-in` paths exist only with `HW_SIGN_IN=built-in` (statements.md); otherwise they are like any other unknown path. A `POST` to either must carry `origin` equal to the origin of `HW_PUBLIC_URL`, and `sec-fetch-site`, if sent, `same-origin`; a host must forward both unchanged. Their pages send the strict policy of the other public pages, with `frame-ancestors 'none'`.

`POST /sign-in` always answers the same sentence, "If that address can sign in, a link is on its way.", whether or not the address is a person, is over a limit or was sent a link; only while email is not connected does it say so instead. One that carries `link`, the whole emailed link pasted into the app on a phone's home screen, looks nothing up and answers `303` to that link's page here, whatever host was pasted. A link is made only for a current person within the limits above, works once, for 15 minutes, and is emailed through the connected provider without waiting for approval. A link is a `<token>` of 43 characters, kept only as SHA-256; opening it uses nothing, so a mail scanner that fetches it cannot spend it, and only the `POST` from its button signs in. Neither a link nor a session id is ever written to a log, with one exception: on a start with nobody in the list, HighWest adds `HW_ADMIN_EMAIL` as the first admin and prints one setup link, valid for 24 hours. Each start until that link is used prints a new one and voids the one before; once it is used, no link is ever printed again.

