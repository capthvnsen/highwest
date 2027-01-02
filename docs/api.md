# Keys, the API and MCP

How your own AI, another app or another HighWest works in HighWest.

## Keys and the API

`HW_PUBLIC_API=1` adds keys to Settings, Connect other apps, and answers `POST /api/v1/<tool>` with `Authorization: Bearer <key>` and a JSON body. The tools and answers are those in [contract/tools.md](https://github.com/capthvnsen/highwest/blob/main/contract/tools.md). `GET /api/v1` lists the tools the key may call, each with the JSON Schema of its input; use it to try a key.

With the same switch, the hosting platform can make and rotate a key for one of its agents through `POST /_bw/keys` and `POST /_bw/keys/revoke`, using one-off signed platform statements; such a key appears in the same Settings list, made by the person who clicked, and can be revoked there like any other. The exact claims and answers are in [contract/platform-calls.md](https://github.com/capthvnsen/highwest/blob/main/contract/platform-calls.md).

A write may carry an `Idempotency-Key` header (1 to 255 plain characters). For 24 hours the same key and value get the first answer's result and ids again, marked `"repeated": true`, and nothing is done twice; what the first answer had under `untrusted` is not kept. The same value with a different tool or body is refused with `idempotency_mismatch`.

### Several HighWests

If you look after several businesses, each with a HighWest of its own, one of them can list the others in Settings, Apps, "See your clients". Add each by its https address and a key made there with "Read only" picked. The list says how many conversations, messages and workflow runs need a person in each, whether its email or texts need attention and when it was last seen, those who need somebody first. It asks for counts only (`view_attention`), when an admin opens the page, and can change nothing. A HighWest from before this has to be updated before it shows there.

### MCP

The same switch answers MCP (Streamable HTTP, revisions 2026-07-28, 2025-11-25 and 2025-06-18) at `/mcp`. Give the AI tool that address and the header `Authorization: Bearer <key>`. A tool that connects only through OAuth uses OAuth 2.1 with PKCE at the same address: it discovers HighWest's metadata, registers itself, and sends its person to `/oauth/authorize`. Only an admin can approve, choosing read-only or read-and-change access just as for a key. The token the tool receives is an ordinary HighWest key named `<client name> (connected tool)`, marked "connected tool" in the keys list, with the same ten-live-keys limit and the same revocation. It has no refresh token and lives until revoked.

A key has the same role, limits and refusals here as in the API: messages wait for a person, a workflow is only ever a draft, and nothing is deleted. The tools that make something new take an optional `requestId` argument, which does what `Idempotency-Key` does; without one, a client that sends a call again after a lost answer may write twice.

A key belongs to the workspace, not to the person who made it. It keeps working when that person's role changes or they leave, until an admin revokes it: revoke a person's keys when they go if they may have copied one. What a key does is recorded under the key's name (`agent:key-<id>:`, with no email after it), and all keys share one daily allowance for reading contacts and drafting messages, so one busy key can use it up for the others.

Nothing is lost through a key. A change to a contact or an opportunity is written on the contact's timeline with the old and new value of each field. A key can't empty a field, remove an opportunity's owner or set its value to zero, reopen a won or lost opportunity, stop a workflow run, rename or change the settings of a published workflow, or write over unpublished changes to a workflow that are not its own: each is refused with `not_allowed`.

A key can record that a contact asked not to be emailed or texted (`add_opt_out`), which stops messages still waiting for that address. No key can remove an opt-out. An admin can remove one an app added, on the contact's page, until the person unsubscribes or texts a stop word themselves.

On your own server: serve it over HTTPS only and limit the request rate in front of it. Set `HW_HOME_URL` to a web address to send the "Back to" link there; without it the link goes to the page that signs people in.
