<div align="center">

<img src="assets/logo-tile.svg" width="80" height="80" alt="">

# HighWest

**Answer every lead. Own your CRM.**

Contacts, texts, email, bookings and follow-up for a small business,<br>in one small program you host yourself.

[Quick start](#quick-start) · [What's inside](#whats-inside) · [Why not GoHighLevel?](#why-not-gohighlevel) · [Docs](#docs) · [Feedback](https://github.com/capthvnsen/highwest/issues/new)

[![Release](https://img.shields.io/github/v/release/capthvnsen/highwest?color=E39B2D)](https://github.com/capthvnsen/highwest/releases)
[![Licence: AGPL-3.0](https://img.shields.io/badge/licence-AGPL--3.0-E39B2D)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built_with-Rust-E39B2D)](Cargo.toml)

</div>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/conversations-dark.webp">
  <img src="docs/images/conversations-light.webp" alt="Conversations in HighWest: a list of customers on the left, and a text conversation about a leaking roof on the right">
</picture>

<p align="center"><sub>Every picture here shows an invented business.</sub></p>

## Why HighWest

A lead fills in your form. Do they hear back in a minute, or tomorrow? HighWest sends the first text, waits for the answer, and tells you when it is your turn.

- **Everything about a customer in one place.** Their texts, emails, calls, bookings, opportunities, notes and tasks are on one page.
- **Follow-up that runs by itself.** Draw a workflow once. It texts, emails, waits, branches and hands over to a person.
- **Your data and your accounts.** One database file on your server. Texts and email go through your own provider accounts, at their prices, and HighWest adds no charge per contact, person or message.
- **Your AI can work the whole lead.** Over MCP or the API it can look up a contact, draft the reply, book the visit, move the opportunity, and draft and test the workflow for next time. What it writes to a customer waits for a person, and only an admin can publish a workflow.
- **Simple on purpose.** Seven items in the menu, all about answering leads and following up.
- **Small enough to forget about.** The image is about 16 MB, and with a small demo business it used under 10 MB of memory. No separate database, queue or cache to run.

## Quick start

You need Docker. This runs HighWest on your own computer:

```sh
export HW_SECRET=$(openssl rand -hex 32)   # locks your provider keys: save a copy

docker run -d --name highwest --restart unless-stopped \
  -p 127.0.0.1:8080:8080 \
  -v highwest-data:/data \
  -e HW_PUBLIC_URL=http://localhost:8080 \
  -e HW_SIGN_IN=built-in \
  -e HW_ADMIN_EMAIL=you@example.com \
  -e HW_SECRET \
  ghcr.io/capthvnsen/highwest:v0.2.3

docker logs highwest   # open the SETUP LINK it prints
```

Going live needs a server, a domain with HTTPS and a backup routine: see [Running HighWest yourself](docs/self-hosting.md).

## What's inside

### Workflows you can read

Start from a form, tag, booking, reply, missed call, webhook or time of day. Every message keeps to opt-outs, sending hours and daily limits.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/workflow-dark.webp">
  <img src="docs/images/workflow-light.webp" alt="A workflow on a canvas: a form is submitted, a text is sent, an opportunity is created, then it waits up to four hours for a reply and branches">
</picture>

### A pipeline that shows what is worth chasing

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/pipeline-dark.webp">
  <img src="docs/images/pipeline-light.webp" alt="The pipeline board, with opportunities under New lead, Inspection booked, Estimate sent and Won">
</picture>

### Bookings customers make themselves

Give each kind of visit a public page. Customers pick a time, and get a private link to move or cancel it. Connect Google Calendar and nobody is booked while they are busy.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/calendar-dark.webp">
  <img src="docs/images/calendar-light.webp" alt="A week in the calendar, with inspections and calls for two people">
</picture>

### Your day, on your phone

The Dashboard lists what needs a person: replies, messages waiting for approval, bookings and tasks.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/phone-today-dark.webp">
    <img src="docs/images/phone-today-light.webp" width="300" alt="Today on a phone, with an email an assistant drafted waiting to be sent">
  </picture>
  &nbsp;&nbsp;
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/phone-conversation-dark.webp">
    <img src="docs/images/phone-conversation-light.webp" width="300" alt="A text conversation on a phone">
  </picture>
</p>

### And the rest

| | |
|---|---|
| **Texts and calls** | Your own Twilio or Telnyx account. Calls can be forwarded, answered by an AI receptionist, or followed by a text when missed. |
| **Email** | Your own Mailgun or Postmark account, with plain or designed emails. |
| **Forms** | For your own website, with custom fields. |
| **Group messages** \* | One email or text to everyone in a group you choose. Email needs Mailgun. |
| **AI replies** | Drafts written from what you told it, through your own OpenRouter key. |
| **Phone notifications** \* | A customer writes, calls or books, a new lead comes in, or something waits for you. The app goes on the home screen, with a number on its icon. |
| **API, webhooks and MCP** | For your own AI and your other apps. [How to connect them](docs/api.md) |
| **Several businesses** \* | One HighWest each, and one page that shows which needs you. |

\* On `main`, and not in v0.2.3. It comes with the next release.

## Why not GoHighLevel?

GoHighLevel does far more. If you use its funnels, courses, payments or ads, stay with it. If you mostly use it to answer leads and follow up, this is what changes:

| | HighWest | GoHighLevel |
|---|---|---|
| **What you pay** | No licence fee. Your server, and what your text, email and AI providers charge you | [A monthly plan, plus usage](https://help.gohighlevel.com/support/solutions/articles/155000001156-highlevel-pricing-guide) for texts, email and some AI |
| **What you get** | Leads, conversations, bookings, opportunities and follow-up | A whole marketing suite |
| **AI over MCP** | About 40 tools for that one job. HighWest itself holds every message an AI writes to a customer until a person sends it | [Hundreds of actions](https://marketplace.gohighlevel.com/docs/other/mcp/index.html) across the suite. Being asked first depends on the AI app you use |
| **Where your data lives** | One file, on a server you choose | Their cloud |
| **The code** | Open: read it, change it, have your AI check it | Closed |

Compared in December 2026. HighWest is not connected with GoHighLevel. If we got something wrong, [tell us](https://github.com/capthvnsen/highwest/issues/new).

## Moving from GoHighLevel

An admin pastes in a read-only key, sees what will come, and presses go. HighWest only reads the old account, and the move itself sends nothing to your customers.

- **Comes over:** contacts, notes, tasks, tags, custom fields, opt-outs, every pipeline you tick, recent texts and emails, and coming appointments.
- **Comes over as drafts:** workflows, turned off, each with a list of what to check.
- **Has its own guided steps:** [your phone number](docs/move-number.md) and [your sending email address](docs/move-email.md).
- **You set up again:** forms, email templates, opening hours and other connections. The page lists them.

This is on `main` too, and comes with the next release. [What moves, in detail](docs/guide.md#moving-an-account-in)

## Is it for you?

HighWest is for a small business that captures leads and follows them up. It leaves these out:

- Website and funnel builders, courses, communities, payments, invoices and social media messages.
- Money in anything but US dollars.
- Texting from numbers outside the US and Canada, or from toll-free ones.
- Writing bookings into Google Calendar. It only reads when people are busy.

It is young. Its tests use stand-ins for the email, text and phone providers, and [the check with live accounts](https://github.com/capthvnsen/highwest/issues/44) is still open. Try it with a few contacts before you move a business onto it.

**Tried it, or decided against it?** [Tell us what was missing](https://github.com/capthvnsen/highwest/issues/new). Reviews by AI agents are welcome too. Issues are public: leave out customers' details and keys.

## Docs

- [Running HighWest yourself](docs/self-hosting.md): settings, sign-in, HTTPS and proxies, backups, Google Calendar.
- [Move your email address](docs/move-email.md) and [move your phone number](docs/move-number.md): step by step.
- [Using HighWest](docs/guide.md): workflows, imports, moving in, custom fields, photos, notifications.
- [Keys, the API and MCP](docs/api.md)
- [Working on HighWest](CONTRIBUTING.md): building, checks and releases.

## Sponsored by BlueWest

**[BlueWest](https://bluewest.io) is where we recommend hosting HighWest.** It is a place to host what you build with AI: websites, private projects, open-source apps and agents.

HighWest and BlueWest are made by the same people, so this is our own recommendation. BlueWest is the platform HighWest is built to fit first:

- People sign in to HighWest with their BlueWest account, and their role comes with them.
- BlueWest can give one of your agents its own HighWest key. An admin can see it and turn it off in Settings.

HighWest on BlueWest is in early access: it runs for approved workspaces, and is not open to everyone yet. Until it is, use the [quick start](#quick-start). HighWest is the same program on any server.

**[See BlueWest →](https://bluewest.io)**

## Licence

[AGPL-3.0-only](LICENSE). The HighWest and BlueWest names and logos are not licensed under the AGPL (section 7(e)); you may not use them to brand a fork.
