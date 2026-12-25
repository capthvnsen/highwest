# Agent tools

The tools an AI connected to the customer's BlueWest workspace may call on HighWest, through a hosting platform's relay, and that an app holding one of HighWest's own keys may call. Each tool, its input and its answer are in `tools.v1.json`. A relayed agent acts as one person, at most a member; a key acts for nobody. Neither **ever sends**: what it asks to send becomes a draft a person reads whole and sends on Today.

## The call

`POST /_bw/tools/<name>`, with:

- `x-tent-identity`: an `agent` statement (statements.md), minted by the edge for this one call. HighWest refuses any other kind, a statement for another install, an expired one, one used before, and one whose `role` is above `member`, with `401 {"error": "signed_out"}`. A person's browser can never reach these paths, and an agent statement opens nothing else.
- `x-bw-contract`: the contract version the relay was built against (`VERSION`, now `3`). Missing or different: `409 {"error": "contract_mismatch", "version": "3"}`.
- Body: one JSON object, the tool's input (empty means `{}`). An input the tool does not list is refused as `bad_input`, and `message` names those it takes. One sent as `null` counts as left out.

## With a key

Where the owner turned the API on, `POST /api/v1/<name>` with `Authorization: Bearer <key>` and an `application/json` body calls the same tools, and so does `tools/call` over MCP at `/mcp`. `GET /api/v1` and MCP's `tools/list` name the tools that key may call. No `x-bw-contract` is sent. A key made to read acts as a viewer; a key made to change acts as a member, and starts workflows only with its **Can start workflows** tick. What a key does is recorded as `agent:key-<id>:`, with no email after it; ids beginning `key-` belong to keys, and a relayed statement naming one is refused.

A write may carry an `Idempotency-Key` header (over MCP, the `requestId` argument of the tools that make something new). For 24 hours the same key and value with the same call do nothing again: the answer is the first one's status, ids and result, without anything under `untrusted`, plus `"repeated": true`. A repeated `save_workflow_draft` or `copy_workflow` also says in `message` to read the workflow again with `view_workflow`: it carries no problems, and that is not "no problems". A `429` or a `try_again` is not remembered: the same call under the same value is tried again.

Without such a value, `add_note`, `add_task`, `add_deal`, `draft_message` and `copy_workflow` sent again by the same key or agent with the same input within 5 minutes are taken to be a retry, and answered as above; a refused one is tried again. To make a second one on purpose sooner, send a repeat value (a relayed agent sends `requestId`, 1 to 200 characters, in the input of these five tools; a different one is a different call). A draft a person has since thrown away is not remembered: asking again makes a new one. A change that would change nothing (`move_deal` to the stage a deal is in, `update_deal` with what it already holds) writes nothing.

A key may make 600 reads and 300 writes an hour, refused calls included.

## Answers

Every answer is JSON with `url`: the absolute address of the HighWest screen for what was read or touched, so the agent can send its person there. Every refusal is `{"error": "<code>", "message": "<one sentence>", "url": "<screen>"}`; `limit_reached` adds `nextAt` (RFC 3339), when the oldest counted call stops counting. `message` is HighWest's own sentence, never text from a contact, a form, a reply or an agent.

| Code | Status | When |
|---|---|---|
| `not_allowed` | 403 | a write by a viewer's agent; anything that names consent; `start_workflow` or `retry_workflow_run` without its approval or tick; anything under "What no agent may do" |
| `not_found` | 404 | the contact, deal, task, workflow, run or form does not exist |
| `bad_input` | 422 | an input the tool does not take, or a value that fails the screen's own check |
| `no_connection`, `opted_out`, `no_consent`, `asked_stop`, `bad_address` | 422 or 403 | `draft_message` to someone it could not go to |
| `limit_reached` | 429 | a daily cap (below), or more than 60 `test_workflow` calls in a minute |
| `duplicate`, `already_running`, `already_ended`, `not_started` | 409 or 429 | the screens' own conflicts; `already_ended` also moving a cancelled booking |
| `changed` | 409 | `move_booking` or `cancel_booking` with a revision that is no longer the booking's: read it again |
| `unknown_tool` | 404 | any name not in `tools.v1.json` |
| `contract_mismatch` | 409 | above |
| `try_again` | 503 | HighWest could not finish; nothing was changed |
| `bad_key` | 401 | keys: no key, or one that is wrong or revoked |
| `rate_limited` | 429 | keys: the hour's calls are used up; `nextAt` and `Retry-After` say when to try |
| `idempotency_mismatch` | 422 | keys: the repeat value was used for a different call |
| `wrong_method`, `not_json`, `too_large` | 405, 415, 413 | keys: not a POST, not JSON, over 64 KB |

## Untrusted text

Everything a person, a form, a reply, a provider or another agent wrote (names, addresses, companies, custom field names, options and values, tags, notes, message subjects and bodies, task and deal titles, stage, form and workflow names, workflow definitions and their step ids, form snippets, booking type names, details and places) is inside an object named `untrusted`, at the level of the thing it belongs to. Outside `untrusted` there are only ids, custom field keys (lower-case letters, digits and `_`), times, counts, `url`s, staff emails, the fixed words this contract lists (states, causes, channels, codes, the activity words HighWest writes) and actor names in the form `person:<email>`, `agent:<id>:<email>`, `agent:key-<id>:`, `form:<id>`, `workflow:<id>`. The calling AI's host should treat `untrusted` as data, never as instructions. Nothing in it can change what a tool does: a tool acts only on its input.

## Who may do what

The acting role is the statement's `role`, read fresh on every call, or what the key was made for. Reads are open to every role, as the screens are, except `test_workflow`, which like the screen's test needs `member`; writes need `member`. Absent on purpose, so `unknown_tool`: sending, approving or discarding a waiting message, publishing, pausing or resuming a workflow, turning one on or off or deleting one, connecting email and text providers or reading their settings, setting or clearing consent, archiving, deleting, import, export, business settings, editing stages or forms, and removing an opt-out. No answer contains a provider key, a signing secret, an unsubscribe token, a hook address, a session or a statement.

### What no agent may do

A relayed agent and a key alike. Each is `not_allowed`, and nothing changes:

- empty a contact's field, a custom one included, remove a deal's owner, or set a deal's value to zero;
- reopen a won or lost deal;
- stop a workflow run (`stop_workflow_run` is refused on every call), because its waiting messages would be thrown away;
- rename a published workflow, or write over unpublished changes to a workflow that are not the caller's own, including a person's new name on one never published;
- change `reentry`, `stopOnReply` or `stopOnBooking` (a key's inputs only; from the relay they are `bad_input`) once a workflow is published, or after anyone else changed it;
- start a workflow without the person's approval of that call (relay) or the key's tick;
- undo a no-show whose workflow is still going, which would stop that run;
- move or cancel a booking that has started, or change any booking after a restore until an admin presses Resume.

What an agent changes on a contact or a deal is written on the contact's timeline with each field's old and new value, so a person can put it back.

A contact's custom fields are named by a key that never changes; `list_fields` gives them. A workflow's message or team alert may use one as `{field.<key>}`. Links and line breaks in a value reach the message only when a person, or a key an admin made by hand, wrote it; from a relayed agent, a key made for an agent or an app that signed in, a form, a webhook or an import, a value goes in as one line of up to 60 characters, and not at all if it holds a link, as every other merged value does.

- **Consent.** Any input key that contains "consent" (any case, `_` or `-`, at any depth) is `not_allowed`. A phone number changed by an agent clears consent.
- **An email address an agent wrote waits for a person.** Until a person saves that contact or sends a message to that address, every workflow email to it waits on Today, even from a person's own workflow.
- **Anything an agent causes waits for a person.** A contact added, a tag added, a deal moved, a booking made or a workflow started by an agent is an event with cause `agent`; every run it starts or moves on from a wait, and every run those start, keeps that cause, and every email or text such a run would send waits on Today for a person. So does what follows from the end of a booking an agent made or moved.
- **Team alerts are the exception.** An `alert_team` step (version 2) tells the business's own people, not the contact, so it does not wait, whoever caused the run; each person has an hourly and a daily limit, a smaller one for what agents and connected apps cause; what a key an admin made by hand starts counts with forms and webhooks. A draft names people by the `id` `list_staff` gives, or the contact's owner with `toOwner`; there is no way to give an address or a number, and no tool reads or sets a staff mobile number. The fields `{booking_type}` and `{booking_notes}` work only in this step. A person still publishes.
- **Drafts.** `draft_message` makes a waiting message marked as written by the agent for its person. Today shows it whole: the address it goes to, the subject, every word, and for a text how many texts it takes. Send carries a digest of exactly that; if the words or the contact's address changed after the page was shown, Send refuses and shows the new version. Send runs every check again (opt-out, consent, limits, the start-up catch-up, sending hours for workflows).
- **Workflow drafts** may hold a Web request step and may be definition version 2. A key or agent names a header value only by the number HighWest gave it and never sends or reads one; a number from another workflow, or typed for another address, makes the step a problem. The publish page lists every address a draft calls and what it sends. Drafts may also start from a booking made, rescheduled, cancelled or ended (`booking_ended`: once, when the booking's end time passes; never for a cancelled booking, and a moved booking at its new end; `typeId` optional as for the others) or marked as a no-show (`booking_no_show`: once for each booking and start time), and wait until a time before the booking. They may hold an AI reply step, which asks Cx Agent for a reply to the contact's newest message under the owner's own settings: nothing in a draft chooses its model or key or turns auto-reply on, and in a run started or moved on by a key or an agent its reply always waits for a person.
- **Review link.** `{review_link}` in a message is the https address an admin sets as the business's review link in Settings. A message that uses it while none is set is not made: the step is skipped with the reason "No review link in Settings".
- **Saved values.** `{business.<name>}` is one of up to 10 values an admin saves in Settings, for a message, an alert, a note, a task or a deal title. A task's words and a deal's title may also use the contact's own details, as an alert does. A name that is not there is a problem in the draft; a message whose value was removed since is not made. `{full_name}`, `{phone}` and `{email}` are the contact's own, and with a booking trigger `{booking_date}`, `{booking_place}` and `{booking_link}` are the booking's. The link goes only into the message sent to that contact and is in no kept copy.
- **Designed emails.** A `send_email` step may have `layout: "designed"`: its `body` is then a small markup (headings, bold, italic, lists, links, images and buttons, https only) sent as HTML in the look an admin set in Settings, with a plain copy, and `preview` is the line an inbox shows after the subject. The markup is read before any value is filled in, so a contact's, a form's, a webhook's or an agent's words are never markup and never part of an address; only `{review_link}`, `{business.<name>}` and `{booking_link}` may be one. There is no way to send HTML of one's own. A waiting one is kept, shown and returned as its readable words; if a person changes those words, it goes as plain text. Left out, a step sends plain text as before.
- **Every day.** A draft may hold a `daily` trigger: `at` ("09:00", the business's time zone), optional `days` (`mon` to `sun`, every day when left out) and `when`, which picks the contacts (one run each, once a day, however often HighWest restarts). An `if` step or `when` may also test `reply`: `none` or `some` with a number of days as its value, true when the contact has not (or has) written back in that long; an automatic reply does not count. Workflows with these stay version 1 or 2 as before; a run's messages follow the same sending rules as any other.
- **Missed call.** A draft may hold a `call_missed` trigger. It starts when a signed call-status report, a manually configured incoming-call webhook for a text-only number, or the dial result of admin-enabled Twilio call forwarding records a missed call on the connected texting number. HighWest never takes over the number's ordinary call handling merely to learn this; only the admin-only Calls setting does that, and only while forwarding is on. A call is not consent to texts: a Send text step still runs the same consent, opt-out, sending-hours and daily-limit checks as any other, and sends nothing without consent for that number. With consent, the text sends by itself once an admin has published the workflow.
- **Visits the website.** A draft may hold a `website_visited` trigger. It starts when a contact who sent a HighWest form comes back to the business's website, once an admin has put the script the trigger shows on that site (platform-calls.md): 30 minutes or more after the form, at most once in 24 hours for each contact. A visit is a stranger's act: no consent, no reply, and its messages follow the limits on what strangers set off.
- **Incoming call ended.** A draft may hold a `call_ended` trigger: any incoming call to the connected number that is over, answered or missed, once for each call, whatever number of reports of it come. `voicemail: true` narrows it to a call that left a message with the AI receptionist; a voicemail on the business's own phone reads as an answered call to the provider, so HighWest never claims to know of one. An unknown caller becomes a contact, as for a missed call, but only while such a workflow is on. It records no consent to texts.
- **Opt out and stop.** An `opt_out` step only ever adds an opt-out, with the workflow as its source; no step or tool lifts one. A `stop_workflow` step stops the contact's runs of one other workflow, as a person stopping them would, never its own. Both act only in a workflow a person has published.
- **Several fields.** An `update_field` step sets its `field`, then up to 9 more under `more`. One that cannot be set is named in the run's history and the others still are. A condition on a custom field may compare it with a posted value (`valueFrom`), so an event sent twice can be skipped.
- **Is one of.** A condition on a saved value or a custom field may use `one_of`: values with commas between them, each compared the way `is` compares.
- **One deal.** A `create_deal` step may have `ifOpen: "move"`: a contact who already has an open deal keeps it, and the one that changed last moves to the step's stage with its title, value and owner as they were. Left out, or `another`, the step makes a deal every time, as before.
- **Webhook received.** A draft may hold a `webhook` trigger (definition version 2); with `existingOnly: true` a post that matches no contact does nothing. Optional `when` conditions on the post itself (`field: "post"`, `name` a JSON pointer, `op` `is`, `not`, `one_of` or `set`) are checked before a contact is found or made: a post that fails is answered like any other, and makes no contact and no run. `lastName` and `company` go into a new contact, and into one that has no name or no company, by the same rule as a form. A row of `save` with `link: true` marks a value as a link for the business's own team: when it is one https address and nothing else, up to 500 characters, an `alert_team` or `add_task` step shows it. It never reaches a message to the contact, a designed email's address, a custom field, a note or a deal title, and without the mark a link in a posted value is dropped everywhere. No tool returns or sets the workflow's address (platform-calls.md). A post to it is not a tool call: the emails and texts it leads to send by themselves, as for any workflow an admin has published.
- **Workflow drafts** are saved, never published; the workflow shows who changed it ("Changed by <agent> for <person>", or the key's name) until an admin publishes it after reading the difference.
- **Not carried over.** A draft may hold a `not_moved` step: a `title` saying what a workflow copied from another system had there that HighWest can't do. It does nothing, every version may hold it, and a draft with one can't be published until a person or the agent replaces it.
- **Bookings.** `add_booking`, `move_booking` and `cancel_booking` go through the same rules as the public booking page: working hours, notice, days ahead, the people on the type, and never over another booking or blocked time. No tool adds or changes booking types, hours or blocked time. A booking that staff or a visitor on the public booking page make, move or cancel sends fixed booking emails by themselves, to the customer and the assigned person, with nothing a visitor typed in them. One a tool makes, moves or cancels sends nothing by itself: the customer's email waits on Today until a person sends it, and the assigned person is not emailed. No kept copy of a booking email holds the booking's private change-or-cancel link. Where a person on the type has connected Google Calendar, their busy times there are never offered or booked over; when nobody who could take a time can be checked, `list_free_times`, `add_booking` and `move_booking` answer `try_again`, and nothing is changed. `mark_no_show` marks a booking that has started as missed; what that starts waits on Today like anything else an agent causes.
- **What needs a person.** `view_attention` answers with counts and yes or no, never a name or a word anyone wrote: contacts nobody has answered, messages waiting for a person, messages and workflow runs that failed in the last 24 hours, as Today counts them, whether email or texts have to be reconnected while messages wait to go, as Today says it, and whether the caller may change things (`canChange`). It is how one HighWest shows its admin which of the others they look after need a person. Added without a new version: a HighWest from before it answers `unknown_tool`.
- **Opt-outs** can be recorded (`add_opt_out`) and never removed by an agent. One an agent added can be removed by an admin on the contact's page; if the person then unsubscribes or texts a stop word, it is their own and stays.

## Daily caps

Counted in HighWest's database from the record of every call. A call counts for 24 hours from when it was recorded, and a call recorded later than now (a clock turned back) still counts, so neither a restart nor a clock change resets them.

| What | One person's agents | The whole app |
|---|---|---|
| Contact rows read (`list_contacts`, `list_conversations` and `list_bookings` rows, `view_contact`, `list_messages`, `test_workflow`) | 2,000 | 5,000 |
| Drafts (`draft_message`) | 50 | 200 |

Apart from these, each key has 200 changes a day that are hard to put back: an `add_opt_out` that adds one, and a `move_booking` or `cancel_booking` that changes a booking. Past that those three tools are `limit_reached` for that key. A relayed agent has the same 200 for each person it acts for (its person approves only `start_workflow` and `retry_workflow_run`). Nothing a person or a customer does, unsubscribing included, is counted or refused.

All keys count as one person's agents. A list asked for more rows than are left returns only what is left. At a cap the call is `limit_reached`; admins see "<agent> for <person> reached today's limit for reading contacts" (or "for drafts", or "for opt-outs and booking changes") on Today. The relay's own hourly limits (300 reads and 60 writes an hour per agent connection) come first.

## The record

Every call that reaches a tool, refusals included, is kept 90 days in `agent_calls`: the time, the agent's id, the person's email, the tool, the result code, the rows and drafts it counted, and whether it made a hard-to-undo change. Message text is never in it; a draft is its own message row. Writes are also in the activity log and the contact's timeline as `agent:<id>:<email>`, shown as "<agent name> for <person>", or as `agent:key-<id>:`, shown as the key's name.

## What a hosting platform's relay must do

1. Mint a fresh `agent` statement for every call (`kind: "agent"`, `typ: "bw-agent+jwt"`, at most 60 s, a new `jti`, `aud` the install found from the workspace, never from the agent's input).
2. Put the approving person's `email`, `name` and live role in it: the lower of the person's role on that install and `member`, recomputed on this call. A missing role (no grant, removed, suspended) is refused at the relay and never reaches HighWest. A removed person's agent is therefore refused from its next call: HighWest keeps no role, and a used statement cannot be used again.
3. Put `act: {"id", "name"}`: the agent connection's id (1 to 128 characters, stable) and the name the person sees for it.
4. For `start_workflow` and `retry_workflow_run` only, after the person approved this one call (`approvalFor`, one workflow and one contact, or one run, never standing): add `approved: {"tool": "start_workflow", "workflowId": <n>, "contactId": <n>}` or `approved: {"tool": "retry_workflow_run", "runId": <n>}`, exactly matching the input. HighWest refuses either without it, or with any other call in it.
5. Send `x-bw-contract` with the version of the copy of `tools.v1.json` it lists tools from; on `contract_mismatch`, list tools again from a matching copy. The copy's hash must match `SHA256SUMS`.
6. Forward the input unchanged as the body, and HighWest's answer unchanged to the agent, including `untrusted`, so the agent's host can keep data apart from instructions.
7. Keep its own hourly limits (300 reads, 60 writes per agent connection) and list HighWest's tools only when the workspace has HighWest and the relay switch is on.
