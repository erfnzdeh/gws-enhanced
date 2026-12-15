---
"@googleworkspace/cli": minor
---

Add scheduled send for Gmail: a `--send-at` flag on `+send`, `+reply`, `+reply-all` and `+forward`, plus `+schedule-setup`, `+schedule-list` and `+schedule-cancel`. Messages are saved as drafts and queued in a spreadsheet in the account's Drive; an Apps Script worker bound to it sends them from Google's servers, so nothing has to run locally. Adds the `gws-gmail-scheduled-send` skill.
