---
name: gws-gmail-scheduled-send
description: "Gmail: Schedule emails to send later (--send-at), list and cancel them."
metadata:
  version: 0.22.5
  openclaw:
    category: "productivity"
    requires:
      bins:
        - gws
    cliHelp: "gws gmail +schedule-setup --help"
---

# gmail: Scheduled Send

> **PREREQUISITE:** Read `../gws-shared/SKILL.md` for auth, global flags, and security rules, and `../gws-accounts/SKILL.md` when several accounts are configured.

Send an email at a later time. Add `--send-at WHEN` to any sending helper:
`+send`, `+reply`, `+reply-all` or `+forward`. Everything else about those
commands stays the same.

```bash
gws gmail +send --to a@example.com --subject 'Hi' --body 'Hello' --send-at '2026-12-16T09:00:00+03:30'
gws gmail +reply --message-id 18f1a2b3c4d --body 'Thanks!' --send-at '+2h'
gws gmail +forward --message-id 18f1a2b3c4d --to b@example.com --send-at '2026-12-16 09:00'
```

## How it works

The Gmail API has no scheduled send, so gws keeps a queue per account:

1. `--send-at` saves the message as a normal Gmail **draft** and appends a row
   to a spreadsheet named `gws scheduled send` in the account's Drive.
2. An Apps Script bound to that spreadsheet runs **every minute on Google's
   servers** and sends the drafts that are due. Nothing on this machine has to
   be running.

Consequences an agent must respect:

- The message waits in **Drafts**, not in Gmail's Scheduled folder. Never
  edit, send or delete that draft by hand. To change it, cancel and schedule
  again.
- It goes out within about **one to two minutes after** `sendAt`, not to the
  second.
- A message more than 24 hours late (the worker was stopped) is marked
  `expired` and **not** sent.
- Each message is sent at most once. A crash mid-send leaves the row in
  `sending`; check the Sent folder before retrying such a message.
- Apps Script and Gmail daily sending limits apply (on a personal
  gmail.com account, plan for about 100 recipients a day).

## WHEN formats

| Form | Example | Meaning |
|------|---------|---------|
| RFC 3339 with offset | `2026-12-16T09:00:00+03:30`, `2026-12-16T05:30Z` | Exact instant (preferred) |
| Local date and time | `2026-12-16 09:00` | Read in the **account's** timezone (from Google Calendar settings) |
| Relative | `+90m`, `+2h`, `+1d`, `+1h30m`, `+1w` | From now |

Times more than a minute in the past, or more than a year ahead, are
rejected. The output echoes `sendAt` (UTC), `sendAtLocal` and `timezone`:
check them against what the user asked for.

## One-time setup (per account)

```bash
gws --account me@example.com gmail +schedule-setup
```

The output `status` is `ready`, or `needs_install` with `nextSteps`. Setup
needs the user once, in a browser, because only they can authorize the
script:

1. If the error mentions the Apps Script API, the user turns on "Google Apps
   Script API" at https://script.google.com/home/usersettings.
2. The user opens `script.editorUrl` from the output, picks `install` in the
   function menu, presses Run and approves the permissions.
3. Run `+schedule-setup` again until `status` is `ready`.

Running `+schedule-setup` again is always safe: it reuses the queue, uploads
the latest worker code and reports the worker's health. If `--send-at` says
scheduled send is not set up, run it and pass the `nextSteps` to the user.

## Checking and cancelling

```bash
gws gmail +schedule-list                 # queued, sending and failed messages + worker health
gws gmail +schedule-list --all           # also sent, cancelled and expired
gws gmail +schedule-cancel --id sch_1a2b3c4d5e6f [--delete-draft]
```

- `worker.state` is `active`, `stale`, `stopped` or `not_installed`. Anything
  but `active` means nothing is being sent: tell the user and give them
  `worker.message` and `worker.editorUrl`.
- Statuses: `queued`, `sending`, `sent`, `failed` (see `note`), `cancelled`,
  `expired`.
- Only `queued` messages can be cancelled. Cancelling keeps the draft unless
  `--delete-draft` is passed.

## Rules

1. Confirm the recipient, content and **time with timezone** with the user
   before scheduling, exactly as for sending now.
2. With several accounts, pass `--account EMAIL`; each account has its own
   queue and worker. `+schedule-list` is a read; the rest are writes.
3. Keep the `id` from the output: it is the handle for `+schedule-cancel`.
4. If the output has a `warning`, the message is queued but the worker isn't
   running. Relay it to the user.
5. Prefer `--dry-run` to preview the resolved time without creating anything.
