---
name: gws-gmail-schedule-cancel
description: "Gmail: Cancel a scheduled message before it is sent."
metadata:
  version: 0.22.5
  openclaw:
    category: "productivity"
    requires:
      bins:
        - gws
    cliHelp: "gws gmail +schedule-cancel --help"
---

# gmail +schedule-cancel

> **PREREQUISITE:** Read `../gws-shared/SKILL.md` for auth, global flags, and security rules. If missing, run `gws generate-skills` to create it.

Cancel a scheduled message before it is sent

## Usage

```bash
gws gmail +schedule-cancel --id <ID>
```

## Flags

| Flag | Required | Default | Description |
|------|----------|---------|-------------|
| `--id` | ✓ | — | Schedule ID from --send-at or +schedule-list (sch_...) |
| `--delete-draft` | — | — | Also delete the message's Gmail draft (default: keep it in Drafts) |
| `--dry-run` | — | — | Show what would change without doing it |

## Examples

```bash
gws gmail +schedule-cancel --id sch_1a2b3c4d5e6f
gws gmail +schedule-cancel --id sch_1a2b3c4d5e6f --delete-draft
```

## Tips

- Only a `queued` message can be cancelled. To change the time or content,
- cancel with --delete-draft and schedule the message again.
- A cancel in the same minute as the send time can lose the race with the
- worker; check `+schedule-list --all` if it matters.

## See Also

- [gws-shared](../gws-shared/SKILL.md) — Global flags and auth
- [gws-gmail](../gws-gmail/SKILL.md) — All send, read, and manage email commands
