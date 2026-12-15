---
name: gws-gmail-schedule-setup
description: "Gmail: Set up scheduled send (--send-at) for this account."
metadata:
  version: 0.22.5
  openclaw:
    category: "productivity"
    requires:
      bins:
        - gws
    cliHelp: "gws gmail +schedule-setup --help"
---

# gmail +schedule-setup

> **PREREQUISITE:** Read `../gws-shared/SKILL.md` for auth, global flags, and security rules. If missing, run `gws generate-skills` to create it.

Set up scheduled send (--send-at) for this account

## Usage

```bash
gws gmail +schedule-setup
```

## Flags

| Flag | Required | Default | Description |
|------|----------|---------|-------------|
| `--dry-run` | — | — | Show what would be created without doing it |

## Examples

```bash
gws gmail +schedule-setup
gws --account me@example.com gmail +schedule-setup
HOW IT WORKS:
The Gmail API cannot schedule a send, so gws keeps a queue. This command
creates a spreadsheet named 'gws scheduled send' in your Drive and an Apps
Script bound to it. The script runs every minute on Google's servers and
sends the Gmail drafts that are due, so this machine can be off.
```

## Tips

- Run it once per account. It is safe to run again: it reuses the queue,
- uploads the latest worker code, and reports the worker's health.
- First run only: turn on 'Google Apps Script API' at
- https://script.google.com/home/usersettings if asked, then open the script
- editor URL from the output, run `install`, and approve the permissions.
- Output `status` is `ready` once the worker runs, else `needs_install` with
- `nextSteps`.

## See Also

- [gws-shared](../gws-shared/SKILL.md) — Global flags and auth
- [gws-gmail](../gws-gmail/SKILL.md) — All send, read, and manage email commands
