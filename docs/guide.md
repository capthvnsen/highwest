# Using HighWest

How the parts behave, and the limits they keep to.

## What workflows send

Only an admin can publish a workflow or turn it on, and that is the permission to send: once it is on, its emails and texts go by themselves. Every message still keeps to consent, opt-outs, sending hours and the daily limits. One that meets a daily limit goes when the limit lifts, or waits on the Dashboard if that is more than 3 days after it was written.

An admin can pause a workflow that is on. Nobody starts, nobody moves on and nothing of it is sent, messages already queued included; replies, bookings and opt-outs still stop people as usual. Resume carries on what fell due meanwhile, within the same limits and hours. A booking reminder whose time passed during the pause is skipped, and whoever would have started during it does not start later.

These wait on the Dashboard for a person instead: anything an agent or a key caused, anything more than a day late or from before a restore, and an email to an address nobody has checked. Messages set off by strangers (forms, webhooks, online bookings, website visits, replies and calls) send by themselves up to 60 an hour; past that they wait on the Dashboard, and once 200 messages wait there, more are skipped and the Dashboard says so.

A “Send email” step can be plain or designed. A designed email has headings, links, lists, pictures and buttons, typed as short marks in the same box, and the step shows how it looks. Your logo, colour and postal address for it are in Settings, Business. HighWest adds no tracking to either.

An “Alert the team” step emails or texts your own people, never a customer. It names people who have opened HighWest, or the contact's owner; an admin saves their mobile numbers in Settings, Texts, Team mobile numbers. Alerts go by themselves at any hour, whatever set them off, and don't use up the limits on messages to customers. One person gets at most 60 an hour and 300 a day by email, and the same by text; of those, strangers and keys an admin made by hand can cause 30 an hour and 150 a day, and agents and connected apps 10 and 50. More are dropped, and the run and the Dashboard say so.

Importing contacts starts no workflows and sends nothing.

## The AI receptionist

On a Twilio or Telnyx number, an admin can have an assistant answer every call, in Settings, Texts, Calls. It answers questions, takes messages, books times and puts callers through to a person. It needs an OpenRouter key, saved in Settings, Cx Agent. You choose:

- **How it answers:** the greeting. It has to say it's an automated assistant.
- **How to handle calls:** what to ask, what to say, and when to put a caller through. It also knows what the Cx Agent settings say about your business, and it won't make up prices, times or promises.
- **What it may book:** one booking type, or none.
- **Phone to put callers through to:** rings for 20 seconds when a caller asks for a person or presses 0. If nobody picks up, it takes a message.
- **Voice.**

Each call leaves a note with what was said on the contact, and a task on the Dashboard. No sound is recorded. One number takes 20 calls an hour, and one call lasts up to 10 minutes.

Calls are live: the caller can interrupt, and the voice is natural. That needs HighWest on a public `https` address and your provider's Conversation Relay, billed by the minute; Twilio also asks you to accept terms for it. Without either, or if the live line breaks, the same assistant carries on in a plain voice, one turn at a time.

Turning Calls off connects the number to whatever answered it before. With Telnyx, HighWest adds a TeXML application named HighWest to your account; putting callers through to a person needs an outbound voice profile there.

## Contacts

Contacts is a table you can search, filter and sort. "Add list" saves the search, filters and sort you are looking at under a name, for the whole team; there can be 20. Saving or deleting a list needs the right to change contacts.

Tick contacts on a page to add or remove a tag, set their owner or archive them together. Adding a tag and archiving ask first: a tag can start workflows that text or email people, and the question names them.

## Pipelines

An admin adds, renames, reorders and removes pipelines in Settings, Pipeline stages. Each has its own stages and its own Won and Lost, and the Opportunities board switches between them. An opportunity moves to another pipeline when you pick one of that pipeline's stages. A pipeline can't be removed while it holds opportunities or a workflow uses it, and the last one stays.

A workflow can start when an opportunity is added, in any pipeline, one pipeline or one stage. It can also start another workflow for the same contact, if that one is on and not paused. In a chain of workflows starting each other, by this step or by new opportunities, each one runs once, and the chain stops after four.

## Moving an account in

An admin can bring a GoHighLevel account over in Settings, Import, "Move to HighWest". The page lists the read-only key it needs and how to make it. HighWest only reads the old account, shows what will come before anything is written, and the move itself sends nothing.

- What comes: contacts with their notes, open tasks, tags, custom fields and opt-outs, the pipelines you tick with their stages and opportunities, the last 12 months of texts and emails (the newest 10,000 and 2,000), and appointments in the next 12 months.
- Workflows come as drafts that are off, each with a list of what to check. A step with no match is marked and stops the draft from being published. The old account may not let its workflows be read; the page then has instructions for doing it with an AI agent instead.
- Text consent comes only from a tag or custom field that an admin says is the business's record of it.
- The phone number and the sending address have their own steps: [move your phone number](move-number.md) and [move your email address](move-email.md).
- Forms, email templates, opening hours and connections to other apps are set up again by hand. The page lists them.

Running it again adds only what is new. The key is kept sealed and deleted when the move is finished or cancelled.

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

## Copying a setup

An admin downloads one file in Settings, Import, "Copy a setup", and an admin of another HighWest brings it in there. It holds pipelines and their stages, custom fields, forms, booking types, saved values, sending hours and workflows. It never holds contacts, messages, people, keys, connections, webhook addresses or what a web request step sends to and signs in with. The business's name, logo, sending addresses and numbers and the postal address in its email footer, and its people's emails, phone numbers and full names, are taken out of the words too, with a mark such as `[phone number]` left in their place. Everything else somebody typed goes along as it is, links and saved values included, so read the file before you send it to anyone.

The other HighWest shows what the file would do first. It adds only what is missing by name and changes nothing that is there. Forms, booking types and workflows come in turned off, workflows as drafts, each with a list of what to check. Sending hours are shown and never changed. The same file twice adds nothing twice.

## Custom fields

An admin adds fields to contacts in Settings, Custom fields: short text, long text, number, date, choice or yes/no, up to 100. Each gets a fixed key from its first name, and archiving one keeps every value. Fields show on the contact's page and can be shown on forms, filled from a file, read and written over the API, and used in workflows: in conditions, in the Update field step, and in messages, team alerts, tasks, notes and opportunity titles as `{field.<key>}`.

A form or an import never overwrites a value a contact already has. A message keeps the links and line breaks in a value only when a person, or a key an admin made by hand, wrote it. What came from a form, a webhook, an import or an agent goes in as one line of up to 60 characters, and not at all if it holds a link.

## Photos in texts

Photos people text you show in Conversations, and you can add one photo to a text you send. HighWest keeps them in `highwest.db`, so a backup of it holds them too. It takes JPEG, PNG, GIF and WebP up to 5 MB each, at most 50 a day from one contact; one you send is a JPEG, PNG or GIF up to 1 MB, and on most phones it is made smaller for you.

All photos together may take 500 MB. When that is full nothing is deleted: a new photo is not kept and the conversation says so, and no photo can be sent. Deleting a contact deletes their photos.

Your text provider fetches a photo you send from `HW_PUBLIC_URL`, at a random address that works for an hour, so it must be able to reach HighWest, as it already does to deliver texts.

Files that come with an email are not kept. The conversation says how many there were and their names, so you can ask for a photo by text or a link. Where HighWest is hosted, an email with more than about 7 MB of files may be turned away before it gets here. It then doesn't show in Conversations: look for it in Mailgun under Logs, or in Postmark under your inbound stream's Activity.

## Phone notifications

HighWest can tell a person's phone when something needs them. Each person turns it on for their own phone, under their letter at the top, then Phone notifications: that page has the steps, and a switch for each of these:

- a customer writes;
- a new lead comes in, from a form, a booking, a call, a text, an email or a webhook. Contacts you add by hand, import or move in never ring, nor do those an agent or an API key adds;
- you miss a call;
- a customer books, moves or cancels;
- a message waits for your approval;
- a message couldn't be sent;
- your own tasks for the day, at 8 in the morning on the business's clock, once a time zone is chosen.

A new lead who calls or books rings once. Messages to approve, messages that failed and tasks ring once, then together every 15 minutes at most. The contact's owner hears; when a contact has no owner, or the owner has that switch off, the people your live workflows alert hear, and if none of them has it on, everyone who has. A task rings only for its owner.

An iPhone needs HighWest on its Home Screen first (iOS 16.4 or later); Android and computers do not. The Dashboard offers to put it there once, and to turn notifications on once it is there. The number on its icon counts customers to answer, messages to approve, messages that failed and your tasks that are due.

**Send me a test** on that page rings the phone you hold and says whether its push service took it. The page also shows when each phone was last reached and whether the last one failed. When a phone drops its address, as iPhones sometimes do, opening HighWest on it puts it right. With HighWest's own sign-in a phone stays on until you sign out, or 30 days after you last opened HighWest or had a notification; with another sign-in in front it is 14 days.

Without a connection, the app says so and offers to try again. It keeps no customer data on the phone.

The phone shows the contact's name, and the words only for a person who chose that. It needs `HW_SECRET` and an https `HW_PUBLIC_URL`; with a new `HW_SECRET` each person turns it on again. Notifications travel through the phone maker's own push service (Apple, Google, Mozilla or Microsoft), encrypted so only that phone can read them, and HighWest must be able to reach it.

A phone also stops hearing when its person turns it off or signs out, and when they are removed under built-in sign-in.
