---
name: gws-gmail-schedule-list
description: "Gmail: List scheduled messages and the worker's health."
metadata:
  version: 0.22.5
  openclaw:
    category: "productivity"
    requires:
      bins:
        - gws
    cliHelp: "gws gmail +schedule-list --help"
---

# gmail +schedule-list

> **PREREQUISITE:** Read `../gws-shared/SKILL.md` for auth, global flags, and security rules. If missing, run `gws generate-skills` to create it.

List scheduled messages and the worker's health

## Usage

```bash
gws gmail +schedule-list
```

## Flags

| Flag | Required | Default | Description |
|------|----------|---------|-------------|
| `--all` | — | — | Include sent, cancelled and expired messages (default: queued, sending, failed) |

## Examples

```bash
gws gmail +schedule-list
gws gmail +schedule-list --all
gws gmail +schedule-list | jq '.items[] | select(.status=="failed")'
```

## Tips

- Read-only. Statuses: queued, sending, sent, failed, cancelled, expired.
- `worker.state` is active, stale, stopped or not_installed; anything but
- active means queued messages are not going out.
- Times are UTC in `sendAt` and the account timezone in `sendAtLocal`.

## See Also

- [gws-shared](../gws-shared/SKILL.md) — Global flags and auth
- [gws-gmail](../gws-gmail/SKILL.md) — All send, read, and manage email commands
