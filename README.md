# HighWest

A small, fast CRM. Sister app to BlueWest.

## What it does, and what it doesn't

HighWest is for one small business that captures leads and follows them up. It is one program with one database file.

It has:

- Contacts with tags, custom fields, notes, tasks and a timeline, and one pipeline of deals.
- Conversations: email through your own Mailgun or Postmark account, and texts through your own Twilio or Telnyx account. With Twilio, calls can be forwarded, answered by an AI receptionist, or followed by a text when missed.
- Workflows on a canvas, started by forms, tags, bookings, replies, calls, webhooks or a time of day.
- Forms for your own website, and public booking pages.
- One email or text to everyone in a chosen group (email needs Mailgun).
- An AI agent that drafts replies from what you wrote, through your own OpenRouter key.
- An API, webhooks and MCP, so your own AI or another app can work in it. Messages an AI writes that way wait for a person.
- [Moving in](#moving-an-account-in) from an account elsewhere.

It doesn't have:

- A website or funnel builder, courses, communities, payments, invoices, or social media messages.
- More than one pipeline, or money in anything but US dollars.
- Texting from numbers outside the US and Canada, or from toll-free ones.
- Several businesses in one install. Each has its own, and [one can list the others](#several-highwests).
- Bookings written into Google Calendar. It only reads when people are busy.

It is young. Its tests use stand-ins for the email, text and phone providers; [the check with live accounts](https://github.com/capthvnsen/highwest/issues/44) is still open. This page describes the code on `main`, which can be ahead of the latest release.

Tried it, or decided against it? Say what was missing in [an issue](https://github.com/capthvnsen/highwest/issues/new). Issues are public: leave out customers' details and keys.

## Run it

Each release publishes the image `ghcr.io/capthvnsen/highwest:<version>`, such as `:v0.2.3`, for amd64 and arm64.

**Choose how people sign in.** HighWest has no passwords. Either it signs people in itself with emailed links ([Run it on your own](#run-it-on-your-own)), or it trusts a separate service that sits in front of it, signs people in, and adds a freshly signed statement of who is asking (email, name, and role: viewer, member or admin) to each request it forwards. It also publishes the public keys that HighWest checks those statements with. [contract/statements.md](contract/statements.md) says exactly what to sign. The public paths must get through without sign-in ([contract/platform-calls.md](contract/platform-calls.md)), as must `/api/v1` and `/mcp` if you turn on [keys](#keys-and-the-api). The command below is for a sign-in service.

```sh
docker run -d --name highwest --restart unless-stopped \
  -p 127.0.0.1:8080:8080 \
  -v highwest-data:/data \
  -e HW_PUBLIC_URL=https://crm.example.com \
  -e HW_ISSUER=https://signin.example.com \
  -e HW_INSTALL_ID=my-highwest \
  -e HW_IDENTITY_URL=https://signin.example.com/keys \
  -e HW_SECRET \
  ghcr.io/capthvnsen/highwest:v0.2.3
```

With a sign-in service, HighWest does not start without these four. It stops with, for example, `HW_ISSUER is not set` (see `docker logs highwest`).

| Setting | What it is |
|---|---|
| `HW_PUBLIC_URL` | The address people open HighWest at, exactly `https://host` or `https://host:port` (`http` works too). Saving anything from another address is refused. |
| `HW_ISSUER` | The sign-in service's name, equal to the `iss` of its statements. Use its web address: the "Back to" link goes there. |
| `HW_INSTALL_ID` | A name you give this install, equal to the `aud` of its statements. |
| `HW_IDENTITY_URL` | Where HighWest reads the sign-in service's public keys (a JWKS). |

Optional:

- `HW_SECRET`: at least 16 characters, needed to connect email, texts or Google Calendar, and for phone notifications. Make one once, for example with `openssl rand -hex 32`, keep a copy somewhere safe, and `export HW_SECRET=...` before the command above. A different value later cannot open what was saved, and each connection has to be made again.
- `HW_LISTEN` (default `0.0.0.0:8080`) and `HW_DATA_DIR` (default `/data`): the address and port HighWest listens on, and the folder it keeps everything in.
- `HW_TRUSTED_PROXY` ([Behind a proxy](#behind-a-proxy)), `HW_PUBLIC_API` ([Keys and the API](#keys-and-the-api)), `HW_GOOGLE_CLIENT_ID` and `HW_GOOGLE_CLIENT_SECRET` ([Google Calendar](#google-calendar)).
- `HW_HOME_URL`: where the "Back to" link goes, if not `HW_ISSUER`.

The command above listens on this machine only, for the sign-in service or your proxy to reach. The image runs as user 65532, so if you mount a folder of your own at `/data` instead of a volume, that user must be able to write to it. `GET /healthz` answers `ok` without sign-in.

## Back it up

HighWest has no backup button, and holds its database locked while it runs, so another program cannot take a safe copy either. Stop it, copy the data folder, and start it again:

```sh
docker stop highwest
docker cp highwest:/data "highwest-backup-$(date +%Y%m%d-%H%M%S)"
docker start highwest
```

If the copy holds a `highwest.db-wal` or `highwest.db-journal` file, HighWest did not stop cleanly: start it, then back up again. The copy holds all your customers' data, the photos in their texts included, so keep it private. `HW_SECRET` is not in it; keep that too. The CSV export is not a backup.

To restore, follow [After restoring a backup](#after-restoring-a-backup): old backups can bring revoked keys back. With the volume above, this does its steps 1 to 4 (put your backup folder's name on the first line):

```sh
BACKUP="$PWD/highwest-backup-YYYYMMDD-HHMMSS"
docker stop highwest
docker run --rm -v highwest-data:/data -v "$BACKUP":/backup:ro alpine:3 sh -c \
  'ls /backup/highwest.db && cd /data && rm -f highwest.db highwest.db-wal highwest.db-shm highwest.db-journal && cp /backup/highwest.db . && touch .restored-at && chown 65532:65532 highwest.db .restored-at' \
  && docker start highwest
```

If it says there is no `highwest.db`, nothing was changed: fix the folder name and run it again. Then do step 5.

## Working on it

Every cargo step runs inside the pinned Rust build image, never on the host.

- `scripts/check.sh`: format, clippy, tests, the page scripts' tests, `cargo deny`, brand lock, contract hashes, release image.
- `scripts/release-check.sh`: the release proofs, benches, budgets and local architecture builds.
- `dev/smoke.sh`: runs HighWest locally behind the test-only sign-in at http://localhost:48480 (`KEEP=1` leaves it running).
- `BRAND.lock`: the sha256 of the logo, fonts and style sheet in `assets/`; `scripts/check.sh` fails if one changes without the lock being updated.
- Licence: AGPL-3.0-only; see `LICENSE`.

## Cutting a release

Push a tag such as `v0.2.3`. `.github/workflows/release.yml` then runs `scripts/release-check.sh` on an amd64 and an arm64 machine, publishes both images and one multi-arch index to this repository's container registry, and drafts a release holding the index digest; publish the draft by hand. Starting the workflow by hand checks and builds only, unless "publish" is ticked.

## Behind a proxy

`HW_TRUSTED_PROXY` names the proxies in front of HighWest: addresses or ranges, comma separated, such as `127.0.0.1` or `10.0.0.0/8,2001:db8::/32`. Only on a connection from one of them does HighWest read `x-forwarded-for`, and it takes the right-most address there that is not itself listed. List only proxies of your own, and have them add the address they saw to that header: one that passes a visitor's header on unchanged lets visitors choose their address. A value that is not such a list stops HighWest at start. If a proxy is missing from it and online booking turns people away because they all share one limit, Today tells an admin.

Left unset behind a proxy, everyone is the proxy's one address. One stranger can then use up the per-address limits for everybody (30 form posts, 60 booking page views, 300 openings of unsubscribe links and 20 wrong links or keys a minute, and 10 bookings or changes an hour), and the whole install shares 64 open connections, past which new ones are closed.

## Run it on your own

Without a sign-in service, HighWest keeps its own list of people and signs them in with a link it emails. Set `HW_SIGN_IN=built-in` and `HW_ADMIN_EMAIL` in place of `HW_ISSUER`, `HW_INSTALL_ID` and `HW_IDENTITY_URL`:

```sh
docker run -d --name highwest --restart unless-stopped \
  -p 127.0.0.1:8080:8080 \
  -v highwest-data:/data \
  -e HW_PUBLIC_URL=https://crm.example.com \
  -e HW_SIGN_IN=built-in \
  -e HW_ADMIN_EMAIL=you@example.com \
  -e HW_SECRET \
  ghcr.io/capthvnsen/highwest:v0.2.3
```

1. Start it and run `docker logs highwest`. The first time, with nobody in its list yet, HighWest makes `HW_ADMIN_EMAIL` an admin and prints one line starting `SETUP LINK`. Open that link and press Sign in. It works once, for 24 hours; restart HighWest for a new one if it runs out. Once an admin has signed in, with it or with an emailed link, it stops working and HighWest prints another only after a backup is restored: a restore signs everyone out, and the next start prints one setup link for the first admin. `HW_ADMIN_EMAIL` is not read again.
2. Connect email in Settings, Email (this needs `HW_SECRET`). Until you do, nobody else can sign in: the sign-in page says email isn't set up yet.
3. Add people in Settings, People, each with an email and a role: viewer, member or admin. Change a role or remove someone there too; a change applies on their next click, and removing someone signs them out at once, stops new bookings with them and removes their Google Calendar access. There is always at least one admin.
4. People sign in at `<HW_PUBLIC_URL>/sign-in`: they type their email and get a link that works once, for 15 minutes. The page says the same whatever address is typed, so it never tells a stranger who works with you. Links are limited to 5 an hour for one address and 30 an hour in all.

A session lasts 30 days from its last use. Sign out is in the profile menu, and Settings, People shows each person's sessions with Sign out everywhere. Serve HighWest over HTTPS: the session cookie is then `__Host-hw_session` and is only ever sent over HTTPS. Keys, `/api/v1` and `/mcp` work as below; nothing from the platform (`/_bw/`) is answered. [contract/statements.md](contract/statements.md) has the details.

## What strangers can do

The forms, booking pages, unsubscribe links and provider webhooks are open to anyone, within limits per address, in all, and on open connections (64 from one address, usually 768 in all). A provider's signed post is not held to its connection's limit, but when HighWest is overloaded or failing it can still be refused, and not every provider sends it again: Twilio by default does not, so a delivery report can be lost for good. [contract/platform-calls.md](contract/platform-calls.md) lists every limit, and what each provider sends again.

Each booking type has a public page at `/b/<key>`, shown on its page under Calendar, Booking types, and every booking made there gets a private link to move or cancel it. HighWest limits how many bookings strangers can make; staff are not limited. With email connected, the customer is emailed when a booking is made, moved or cancelled, and so is the person it is with; those emails hold nothing the visitor typed, and strangers' bookings can cause at most 30 an hour and 100 a day. A booking an agent makes emails nobody by itself: the customer's email waits on Today for a person. Without it, the page asks the visitor to save the link. A draft workflow, Booking reminder, sends a reminder a day before once someone publishes it. Once a booking has started, staff can mark it as a no-show: that can start a workflow, once, and an If step can ask about it. Undoing the mark stops what it started and starts nothing.

A workflow with a Webhook received trigger has a secret address, `/h/<key>`, that admins see on the trigger. Anyone who has it can start the workflow, within limits per address and in all, and the messages it leads to send by themselves. A post sent while HighWest is not running is lost unless the sender tries again. A restored backup brings back the address it held, so if you had replaced that address, make a new one again.

A workflow can start when a known contact comes back to your website: pick the trigger Visits the website and paste the line it shows into every page of your site. Mention it in your privacy or cookie notice. What it does:

- A browser becomes known only when it sends a HighWest form from a page with the line on it. The script then keeps a random token in your site's own storage and sends it along with the form. Nothing is stored about anyone else.
- On later pages it sends the token to HighWest, which keeps no page, address or browser detail, only when the token last counted. A visit counts from 30 minutes after the form, once a day for each contact.
- Another browser or device, another domain, cleared site data, or an answer that waited on Today is not recognised. Safari may clear the token after 7 days without a visit. With Global Privacy Control or Do Not Track on, the script does nothing.
- Anyone can type somebody else's email into a form, so a visit is never proof of who came. It is no consent and no reply, and what it sends is held to the limits on strangers.
- If your site has a content security policy, allow your HighWest address in `script-src` and `connect-src` (and in `form-action`, as any HighWest form needs).

The connection caps stop one address from taking HighWest down, not many. About 12 addresses holding 64 connections each fill the 768, and until some close, every new connection is closed at once: signed-in people, unsubscribes and provider posts among them. Only something in front of HighWest that limits connections covers that.

## What workflows send

Only an admin can publish a workflow or turn it on, and that is the permission to send: once it is on, its emails and texts go by themselves. Every message still keeps to consent, opt-outs, sending hours and the daily limits. One that meets a daily limit goes when the limit lifts, or waits on Today if that is more than 3 days after it was written.

An admin can pause a workflow that is on. Nobody starts, nobody moves on and nothing of it is sent, messages already queued included; replies, bookings and opt-outs still stop people as usual. Resume carries on what fell due meanwhile, within the same limits and hours. A booking reminder whose time passed during the pause is skipped, and whoever would have started during it does not start later.

These wait on Today for a person instead: anything an agent or a key caused, anything more than a day late or from before a restore, and an email to an address nobody has checked. Messages set off by strangers (forms, webhooks, online bookings, website visits, replies and calls) send by themselves up to 60 an hour; past that they wait on Today, and once 200 messages wait there, more are skipped and Today says so.

A “Send email” step can be plain or designed. A designed email has headings, links, lists, pictures and buttons, typed as short marks in the same box, and the step shows how it looks. Your logo, colour and postal address for it are in Settings, Business. HighWest adds no tracking to either.

An “Alert the team” step emails or texts your own people, never a customer. It names people who have opened HighWest, or the contact's owner; an admin saves their mobile numbers in Settings, Texts, Team mobile numbers. Alerts go by themselves at any hour, whatever set them off, and don't use up the limits on messages to customers. One person gets at most 60 an hour and 300 a day by email, and the same by text; of those, strangers and keys an admin made by hand can cause 30 an hour and 150 a day, and agents and connected apps 10 and 50. More are dropped, and the run and Today say so.

Importing contacts starts no workflows and sends nothing.

## Moving contacts in

An admin imports a CSV file in Settings, Import: up to 5 MB, 50,000 rows and 200 columns. Name the columns in the first row. These are read, and the preview lists the rest and counts everything before anything is written:

- Name (or First name and Last name), Email, Phone, Company. With no such column, common names for email and phone such as Primary email, Mobile phone and Cell are read too, unless a custom field has that name.
- Tags, split on commas and semicolons, up to 50 characters each.
- Owner email. It has to be the email of someone on the team; otherwise the contact gets no owner, and the preview says so. Without this column, new contacts belong to the admin importing them.
- Archived at (or Archived, unless a custom field has that name). A new contact with anything here but no stays archived. An import never brings an archived contact back.
- Email opt out, Text opt out (or SMS opt out), and Do not contact, DND or Unsubscribed, which name no channel and so cover both. Yes, true, 1, y, on, x, opted out, unsubscribed and stop mean opted out; no, false, 0, off and empty mean not. Any other value is shown on the preview and taken as opted out. Opt-outs are recorded for every row with a valid address, even one that is skipped, and an import never removes one.
- Text consent (or SMS consent, SMS opt in). It is recorded only when the admin ticks the box saying the file is the business's record of it, and never for a number that is opted out, already has a consent decision or can't get texts.
- Custom fields, by name. The preview can also send any other column to one, or add a new field for it. A row that matches a contact fills only the fields that are empty there. In a file parted by semicolons or tabs, a number such as 1.200 can be a thousand or a fraction: the preview lists it, and the contact is added without it.

Export contacts writes the same columns, so an export can be imported again. An opt-out whose email or phone no contact has, such as a deleted contact's, gets a row of its own at the end, with "opt-out only" as its source: importing it records the opt-out and adds no contact.

## Moving an account in

An admin can bring a GoHighLevel account over in Settings, Import, "Move to HighWest". The page lists the read-only key it needs and how to make it. HighWest only reads the old account, shows what will come before anything is written, and the move itself sends nothing.

- What comes: contacts with their notes, open tasks, tags, custom fields and opt-outs, one pipeline's deals, the last 12 months of texts and emails (the newest 10,000 and 2,000), and appointments in the next 12 months.
- Workflows come as drafts that are off, each with a list of what to check. A step with no match is marked and stops the draft from being published. The old account may not let its workflows be read; the page then has instructions for doing it with an AI agent instead.
- Text consent comes only from a tag or custom field that an admin says is the business's record of it.
- The phone number and the sending address have their own steps, in Settings, Texts and Settings, Email.
- Forms, email templates, opening hours and connections to other apps are set up again by hand. The page lists them.

Running it again adds only what is new. The key is kept sealed and deleted when the move is finished or cancelled.

## Copying a setup

An admin downloads one file in Settings, Import, "Copy a setup", and an admin of another HighWest brings it in there. It holds pipeline stages, custom fields, forms, booking types, saved values, sending hours and workflows. It never holds contacts, messages, people, keys, connections, webhook addresses or what a web request step sends to and signs in with. The business's name, logo, sending addresses and numbers and the postal address in its email footer, and its people's emails, phone numbers and full names, are taken out of the words too, with a mark such as `[phone number]` left in their place. Everything else somebody typed goes along as it is, links and saved values included, so read the file before you send it to anyone.

The other HighWest shows what the file would do first. It adds only what is missing by name and changes nothing that is there. Forms, booking types and workflows come in turned off, workflows as drafts, each with a list of what to check. Sending hours are shown and never changed. The same file twice adds nothing twice.

## Custom fields

An admin adds fields to contacts in Settings, Custom fields: short text, long text, number, date, choice or yes/no, up to 100. Each gets a fixed key from its first name, and archiving one keeps every value. Fields show on the contact's page and can be shown on forms, filled from a file, read and written over the API, and used in workflows: in conditions, in the Update field step, and in messages, team alerts, tasks, notes and deal titles as `{field.<key>}`.

A form or an import never overwrites a value a contact already has. A message keeps the links and line breaks in a value only when a person, or a key an admin made by hand, wrote it. What came from a form, a webhook, an import or an agent goes in as one line of up to 60 characters, and not at all if it holds a link.

## Photos in texts

Photos people text you show in Conversations, and you can add one photo to a text you send. HighWest keeps them in `highwest.db`, so a backup of it holds them too. It takes JPEG, PNG, GIF and WebP up to 5 MB each, at most 50 a day from one contact; one you send is a JPEG, PNG or GIF up to 1 MB, and on most phones it is made smaller for you.

All photos together may take 500 MB. When that is full nothing is deleted: a new photo is not kept and the conversation says so, and no photo can be sent. Deleting a contact deletes their photos.

Your text provider fetches a photo you send from `HW_PUBLIC_URL`, at a random address that works for an hour, so it must be able to reach HighWest, as it already does to deliver texts.

Files that come with an email are not kept. The conversation says how many there were and their names, so you can ask for a photo by text or a link. Where HighWest is hosted, an email with more than about 7 MB of files may be turned away before it gets here. It then doesn't show in Conversations: look for it in Mailgun under Logs, or in Postmark under your inbound stream's Activity.

## Phone notifications

HighWest can tell a person's phone when a customer writes, or when a message waits for their approval. Each person turns it on for their own phone, under their letter at the top, then Phone notifications: that page has the steps. An iPhone needs HighWest on its Home Screen first (iOS 16.4 or later); Android and computers do not. The contact's owner hears; when a contact has no owner, or the owner has it off, the people your live workflows alert hear, and if none of them has it on, everyone who has.

The phone shows the contact's name, and the message only for a person who chose that. It needs `HW_SECRET` and an https `HW_PUBLIC_URL`; with a new `HW_SECRET` each person turns it on again. Notifications travel through the phone maker's own push service (Apple, Google, Mozilla or Microsoft), encrypted so only that phone can read them, and HighWest must be able to reach it.

A phone stops hearing when its person turns it off or signs out, when they are removed under built-in sign-in, and when they have not opened HighWest for 14 days.

## Google Calendar

Each person can connect their own Google Calendar under Calendar, Hours, so they are never booked while Google shows them busy. HighWest asks Google only when they are busy, never for titles, guests or details. Nothing is written to their calendar. If Google can't be asked about someone, they are not offered until it can.

On your own server you need your own Google client. HighWest needs `HW_PUBLIC_URL` (an https address) and `HW_SECRET` set already. Without a client, Google Calendar appears nowhere.

1. Open https://console.cloud.google.com and make a new project.
2. In APIs and services, Library, turn on "Google Calendar API".
3. Set up the OAuth consent screen: choose "External", then give the app name, your support email, your home page and a privacy policy on the same domain that says what is done with Google data. Prove you own the domain in Google Search Console.
4. Under scopes, add `openid`, `email` and `https://www.googleapis.com/auth/calendar.freebusy`.
5. Under Credentials, create an OAuth client of type "Web application". Add this authorised redirect URI, with your own address: `<HW_PUBLIC_URL>/calendar/google/return`
6. Set `HW_GOOGLE_CLIENT_ID` and `HW_GOOGLE_CLIENT_SECRET` to the values Google shows, and restart HighWest.
7. On the consent screen press "Publish app". While it says "Testing", every connection expires after 7 days.
8. Submit the app for verification if Google asks for it. Until it is approved, people may see an "unverified app" warning and the number who can connect is limited.

You are done when Calendar, Hours shows "Connect Google Calendar", and after connecting shows "Connected as" and your address.

## Keys and the API

`HW_PUBLIC_API=1` adds keys to Settings, Connect other apps, and answers `POST /api/v1/<tool>` with `Authorization: Bearer <key>` and a JSON body. The tools and answers are those in `contract/tools.md`. `GET /api/v1` lists the tools the key may call, each with the JSON Schema of its input; use it to try a key.

With the same switch, the hosting platform can make and rotate a key for one of its agents through `POST /_bw/keys` and `POST /_bw/keys/revoke`, using one-off signed platform statements; such a key appears in the same Settings list, made by the person who clicked, and can be revoked there like any other. The exact claims and answers are in `contract/platform-calls.md`.

A write may carry an `Idempotency-Key` header (1 to 255 plain characters). For 24 hours the same key and value get the first answer's result and ids again, marked `"repeated": true`, and nothing is done twice; what the first answer had under `untrusted` is not kept. The same value with a different tool or body is refused with `idempotency_mismatch`.

### Several HighWests

If you look after several businesses, each with a HighWest of its own, one of them can list the others in Settings, Apps, "See your clients". Add each by its https address and a key made there with "Read only" picked. The list says how many conversations, messages and workflow runs need a person in each, whether its email or texts need attention and when it was last seen, those who need somebody first. It asks for counts only (`view_attention`), when an admin opens the page, and can change nothing. A HighWest from before this has to be updated before it shows there.

### MCP

The same switch answers MCP (Streamable HTTP, revisions 2026-07-28, 2025-11-25 and 2025-06-18) at `/mcp`. Give the AI tool that address and the header `Authorization: Bearer <key>`. A tool that connects only through OAuth uses OAuth 2.1 with PKCE at the same address: it discovers HighWest's metadata, registers itself, and sends its person to `/oauth/authorize`. Only an admin can approve, choosing read-only or read-and-change access just as for a key. The token the tool receives is an ordinary HighWest key named `<client name> (connected tool)`, marked "connected tool" in the keys list, with the same ten-live-keys limit and the same revocation. It has no refresh token and lives until revoked.

A key has the same role, limits and refusals here as in the API: messages wait for a person, a workflow is only ever a draft, and nothing is deleted. The tools that make something new take an optional `requestId` argument, which does what `Idempotency-Key` does; without one, a client that sends a call again after a lost answer may write twice.

A key belongs to the workspace, not to the person who made it. It keeps working when that person's role changes or they leave, until an admin revokes it: revoke a person's keys when they go if they may have copied one. What a key does is recorded under the key's name (`agent:key-<id>:`, with no email after it), and all keys share one daily allowance for reading contacts and drafting messages, so one busy key can use it up for the others.

Nothing is lost through a key. A change to a contact or a deal is written on the contact's timeline with the old and new value of each field. A key can't empty a field, remove a deal's owner or set its value to zero, reopen a won or lost deal, stop a workflow run, rename or change the settings of a published workflow, or write over unpublished changes to a workflow that are not its own: each is refused with `not_allowed`.

A key can record that a contact asked not to be emailed or texted (`add_opt_out`), which stops messages still waiting for that address. No key can remove an opt-out. An admin can remove one an app added, on the contact's page, until the person unsubscribes or texts a stop word themselves.

On your own server: serve it over HTTPS only and limit the request rate in front of it. Set `HW_HOME_URL` to a web address to send the "Back to" link there; without it the link goes to the page that signs people in.

### After restoring a backup

HighWest can't tell that its database was swapped for an older copy, and that copy may hold keys revoked since. If you skip step 3, every key revoked after the backup was taken works again. So, each time:

1. Stop HighWest.
2. In the data folder, delete `highwest.db` and any `highwest.db-wal`, `highwest.db-shm` or `highwest.db-journal` beside it, then copy the backup in as `highwest.db`.
3. Create an empty file named `.restored-at` in the data folder.
4. Start HighWest. Every key is turned off, and workflows and sending wait.
5. Press Resume on Today, which removes the file, then make new keys in Settings.

If you started it without that file, stop it, create the file and start it again.

## Notice

HighWest and BlueWest names and logos are not licensed under the AGPL (section 7(e)); you may not use them to brand a fork.
