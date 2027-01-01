# Running HighWest yourself

Everything about installing, protecting and backing up HighWest. For a first look, use the [quick start](../README.md#quick-start).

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

A session lasts 30 days from its last use. Sign out is in the profile menu, and Settings, People shows each person's sessions with Sign out everywhere. Serve HighWest over HTTPS: the session cookie is then `__Host-hw_session` and is only ever sent over HTTPS. Keys, `/api/v1` and `/mcp` work as in [Keys and the API](api.md); nothing from the platform (`/_bw/`) is answered. [contract/statements.md](../contract/statements.md) has the details.

## Behind your own sign-in service

Each release publishes the image `ghcr.io/capthvnsen/highwest:<version>`, such as `:v0.2.3`, for amd64 and arm64.

HighWest has no passwords. Either it signs people in itself with emailed links ([Run it on your own](#run-it-on-your-own)), or it trusts a separate service that sits in front of it, signs people in, and adds a freshly signed statement of who is asking (email, name, and role: viewer, member or admin) to each request it forwards. It also publishes the public keys that HighWest checks those statements with. [contract/statements.md](../contract/statements.md) says exactly what to sign. The public paths must get through without sign-in ([contract/platform-calls.md](../contract/platform-calls.md)), as must `/api/v1` and `/mcp` if you turn on [keys](api.md#keys-and-the-api). The command below is for a sign-in service.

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

On [BlueWest](https://bluewest.io), a project that has `BLUEWEST_ISSUER`, `BLUEWEST_PROJECT_ID` and `BLUEWEST_KEYS_URL` needs none of these four: HighWest reads them from there, and people sign in with their BlueWest account. Set `HW_PUBLIC_URL` yourself if you use a domain of your own. In the project's Settings, Sign-in has to be on, and the project must not be open to anyone with its address, because BlueWest then names nobody.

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
- `HW_TRUSTED_PROXY` ([Behind a proxy](#behind-a-proxy)), `HW_PUBLIC_API` ([Keys and the API](api.md#keys-and-the-api)), `HW_GOOGLE_CLIENT_ID` and `HW_GOOGLE_CLIENT_SECRET` ([Google Calendar](#google-calendar)).
- `HW_HOME_URL`: where the "Back to" link goes, if not `HW_ISSUER`.

The command above listens on this machine only, for the sign-in service or your proxy to reach. The image runs as user 65532, so if you mount a folder of your own at `/data` instead of a volume, that user must be able to write to it. `GET /healthz` answers `ok` without sign-in.

## Behind a proxy

`HW_TRUSTED_PROXY` names the proxies in front of HighWest: addresses or ranges, comma separated, such as `127.0.0.1` or `10.0.0.0/8,2001:db8::/32`. Only on a connection from one of them does HighWest read `x-forwarded-for`, and it takes the right-most address there that is not itself listed. List only proxies of your own, and have them add the address they saw to that header: one that passes a visitor's header on unchanged lets visitors choose their address. A value that is not such a list stops HighWest at start. If a proxy is missing from it and online booking turns people away because they all share one limit, Today tells an admin.

Left unset behind a proxy, everyone is the proxy's one address. One stranger can then use up the per-address limits for everybody (30 form posts, 60 booking page views, 300 openings of unsubscribe links and 20 wrong links or keys a minute, and 10 bookings or changes an hour), and the whole install shares 64 open connections, past which new ones are closed.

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

## After restoring a backup

HighWest can't tell that its database was swapped for an older copy, and that copy may hold keys revoked since. If you skip step 3, every key revoked after the backup was taken works again. So, each time:

1. Stop HighWest.
2. In the data folder, delete `highwest.db` and any `highwest.db-wal`, `highwest.db-shm` or `highwest.db-journal` beside it, then copy the backup in as `highwest.db`.
3. Create an empty file named `.restored-at` in the data folder.
4. Start HighWest. Every key is turned off, and workflows and sending wait.
5. Press Resume on Today, which removes the file, then make new keys in Settings.

If you started it without that file, stop it, create the file and start it again.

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

## What strangers can do

The forms, booking pages, unsubscribe links and provider webhooks are open to anyone, within limits per address, in all, and on open connections (64 from one address, usually 768 in all). A provider's signed post is not held to its connection's limit, but when HighWest is overloaded or failing it can still be refused, and not every provider sends it again: Twilio by default does not, so a delivery report can be lost for good. [contract/platform-calls.md](../contract/platform-calls.md) lists every limit, and what each provider sends again.

Each booking type has a public page at `/b/<key>`, shown on its page under Calendar, Booking types, and every booking made there gets a private link to move or cancel it. HighWest limits how many bookings strangers can make; staff are not limited. With email connected, the customer is emailed when a booking is made, moved or cancelled, and so is the person it is with; those emails hold nothing the visitor typed, and strangers' bookings can cause at most 30 an hour and 100 a day. A booking an agent makes emails nobody by itself: the customer's email waits on Today for a person. Without it, the page asks the visitor to save the link. A draft workflow, Booking reminder, sends a reminder a day before once someone publishes it. Once a booking has started, staff can mark it as a no-show: that can start a workflow, once, and an If step can ask about it. Undoing the mark stops what it started and starts nothing.

A workflow with a Webhook received trigger has a secret address, `/h/<key>`, that admins see on the trigger. Anyone who has it can start the workflow, within limits per address and in all, and the messages it leads to send by themselves. A post sent while HighWest is not running is lost unless the sender tries again. A restored backup brings back the address it held, so if you had replaced that address, make a new one again.

A workflow can start when a known contact comes back to your website: pick the trigger Visits the website and paste the line it shows into every page of your site. Mention it in your privacy or cookie notice. What it does:

- A browser becomes known only when it sends a HighWest form from a page with the line on it. The script then keeps a random token in your site's own storage and sends it along with the form. Nothing is stored about anyone else.
- On later pages it sends the token to HighWest, which keeps no page, address or browser detail, only when the token last counted. A visit counts from 30 minutes after the form, once a day for each contact.
- Another browser or device, another domain, cleared site data, or an answer that waited on Today is not recognised. Safari may clear the token after 7 days without a visit. With Global Privacy Control or Do Not Track on, the script does nothing.
- Anyone can type somebody else's email into a form, so a visit is never proof of who came. It is no consent and no reply, and what it sends is held to the limits on strangers.
- If your site has a content security policy, allow your HighWest address in `script-src` and `connect-src` (and in `form-action`, as any HighWest form needs).

The connection caps stop one address from taking HighWest down, not many. About 12 addresses holding 64 connections each fill the 768, and until some close, every new connection is closed at once: signed-in people, unsubscribes and provider posts among them. Only something in front of HighWest that limits connections covers that.
