// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Scheduled send for the Gmail helpers.
//!
//! The Gmail API cannot schedule a send, so gws keeps its own queue:
//!
//! - `--send-at` on `+send`, `+reply`, `+reply-all` and `+forward` saves the
//!   message as a Gmail draft and appends a row to a queue spreadsheet in the
//!   account's Drive.
//! - An Apps Script bound to that spreadsheet (`schedule/Code.gs`) runs every
//!   minute on Google's servers and sends the drafts that are due, so nothing
//!   on this machine has to be running.
//! - `+schedule-setup` creates the spreadsheet and the script (idempotent, and
//!   it upgrades the script), `+schedule-list` shows the queue and the
//!   worker's health, `+schedule-cancel` cancels a queued message.
//!
//! The spreadsheet is found through a Drive `appProperties` marker, so there
//! is no local state and each account has its own queue.

use super::*;
use chrono::{DateTime, Duration, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;

const WORKER_SOURCE: &str = include_str!("schedule/Code.gs");
const WORKER_MANIFEST: &str = include_str!("schedule/appsscript.json");
/// Must match `WORKER_VERSION` in `schedule/Code.gs` (a test checks this).
const WORKER_VERSION: u32 = 1;

const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";
const SHEETS_SCOPE: &str = "https://www.googleapis.com/auth/spreadsheets";
const SCRIPT_SCOPE: &str = "https://www.googleapis.com/auth/script.projects";
const SCHEDULE_SCOPES: &[&str] = &[GMAIL_SCOPE, DRIVE_SCOPE, SHEETS_SCOPE, SCRIPT_SCOPE];

const GMAIL_API: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const GMAIL_UPLOAD_API: &str = "https://gmail.googleapis.com/upload/gmail/v1/users/me";
const DRIVE_API: &str = "https://www.googleapis.com/drive/v3/files";
const SHEETS_API: &str = "https://sheets.googleapis.com/v4/spreadsheets";
const SCRIPT_API: &str = "https://script.googleapis.com/v1/projects";
const SCRIPT_SETTINGS_URL: &str = "https://script.google.com/home/usersettings";

/// Drive `appProperties` marker that identifies the queue spreadsheet.
const QUEUE_MARKER_KEY: &str = "gwsScheduledSend";
const QUEUE_MARKER_VALUE: &str = "queue-v1";
/// Drive `appProperties` key holding the bound script's ID.
const SCRIPT_ID_KEY: &str = "gwsScheduledSendScriptId";

const QUEUE_TITLE: &str = "gws scheduled send";
const SCRIPT_TITLE: &str = "gws scheduled send worker";
const QUEUE_TAB: &str = "queue";
const WORKER_TAB: &str = "worker";
/// Queue columns, in order. `schedule/Code.gs` uses the same layout.
const HEADER: [&str; 12] = [
    "id",
    "status",
    "sendAt",
    "draftId",
    "threadId",
    "to",
    "subject",
    "createdAt",
    "attempts",
    "sentAt",
    "sentMessageId",
    "note",
];

/// The worker counts as running if it reported within this many seconds.
const ACTIVE_WITHIN_SECS: i64 = 5 * 60;
/// A send time this far in the past is rejected as a mistake.
const MAX_PAST_SECS: i64 = 60;
/// A send time further ahead than this is rejected as a likely typo.
const MAX_AHEAD_DAYS: i64 = 366;

const SEND_AT_FORMATS_HELP: &str = "Use an RFC 3339 time with an offset \
(2026-12-16T09:00:00+03:30 or 2026-12-16T05:30:00Z), a local time in the account's \
timezone (2026-12-16 09:00), or a relative time (+90m, +2h, +1d, +1h30m).";

// ---------------------------------------------------------------------------
// Time parsing
// ---------------------------------------------------------------------------

fn send_at_error(input: &str, problem: &str) -> GwsError {
    GwsError::Validation(format!(
        "Invalid --send-at '{}': {problem}. {SEND_AT_FORMATS_HELP}",
        crate::output::sanitize_for_terminal(input)
    ))
}

/// Parses a relative duration such as `90m`, `2h`, `1d` or `1h30m` (the part
/// after the leading `+`). Units: `m` minutes, `h` hours, `d` days, `w` weeks.
fn parse_relative(s: &str) -> Option<Duration> {
    let mut total = Duration::zero();
    let mut digits = String::new();
    let mut saw_unit = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if digits.is_empty() || digits.len() > 6 {
            return None;
        }
        let n: i64 = digits.parse().ok()?;
        digits.clear();
        total += match c.to_ascii_lowercase() {
            'm' => Duration::minutes(n),
            'h' => Duration::hours(n),
            'd' => Duration::days(n),
            'w' => Duration::weeks(n),
            _ => return None,
        };
        saw_unit = true;
    }
    if !digits.is_empty() || !saw_unit || total <= Duration::zero() {
        return None;
    }
    Some(total)
}

/// Parses a time with an explicit offset. Seconds are optional and `Z` means UTC.
fn parse_with_offset(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    let normalized = match s.strip_suffix(['Z', 'z']) {
        Some(rest) => format!("{rest}+00:00"),
        None => s.to_string(),
    };
    [
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ]
    .iter()
    .find_map(|fmt| DateTime::parse_from_str(&normalized, fmt).ok())
    .map(|dt| dt.with_timezone(&Utc))
}

/// Parses a local date and time without an offset.
fn parse_naive(s: &str) -> Option<NaiveDateTime> {
    [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|fmt| NaiveDateTime::parse_from_str(s, fmt).ok())
}

/// Resolves a `--send-at` value to a UTC instant.
///
/// A local time without an offset is read in `tz` (the account's timezone).
/// Rejects times more than a minute in the past or more than a year ahead.
pub(super) fn parse_send_at(
    input: &str,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<DateTime<Utc>, GwsError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(send_at_error(input, "it is empty"));
    }
    if s.chars().any(|c| c.is_control()) {
        return Err(send_at_error(input, "it contains control characters"));
    }

    let at = if let Some(rest) = s.strip_prefix('+') {
        let delta = parse_relative(rest)
            .ok_or_else(|| send_at_error(input, "the relative time is not understood"))?;
        now + delta
    } else if let Some(at) = parse_with_offset(s) {
        at
    } else if let Some(naive) = parse_naive(s) {
        tz.from_local_datetime(&naive)
            .earliest()
            .ok_or_else(|| {
                send_at_error(
                    input,
                    &format!("that local time does not exist in {tz} (a daylight saving gap)"),
                )
            })?
            .with_timezone(&Utc)
    } else {
        return Err(send_at_error(input, "the format is not recognized"));
    };

    if at < now - Duration::seconds(MAX_PAST_SECS) {
        return Err(send_at_error(
            input,
            &format!(
                "it is in the past (now is {})",
                now.to_rfc3339_opts(SecondsFormat::Secs, true)
            ),
        ));
    }
    if at > now + Duration::days(MAX_AHEAD_DAYS) {
        return Err(send_at_error(input, "it is more than a year away"));
    }
    Ok(at)
}

fn utc_string(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn local_string(at: DateTime<Utc>, tz: Tz) -> String {
    at.with_timezone(&tz)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Formats a stored UTC time in `tz`, or returns it unchanged if it doesn't parse.
fn stored_to_local(stored: &str, tz: Tz) -> String {
    DateTime::parse_from_rfc3339(stored.trim())
        .map(|dt| local_string(dt.with_timezone(&Utc), tz))
        .unwrap_or_else(|_| stored.to_string())
}

fn new_schedule_id() -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("sch_{}", &hex[..12])
}

// ---------------------------------------------------------------------------
// Queue model
// ---------------------------------------------------------------------------

/// One row of the queue tab.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct QueueItem {
    #[serde(skip)]
    row: usize,
    id: String,
    status: String,
    send_at: String,
    draft_id: String,
    thread_id: String,
    to: String,
    subject: String,
    created_at: String,
    attempts: String,
    sent_at: String,
    sent_message_id: String,
    note: String,
}

impl QueueItem {
    fn to_json(&self, tz: Tz) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        v["sendAtLocal"] = json!(stored_to_local(&self.send_at, tz));
        v
    }

    /// Queued, being sent, or failed: the states an agent may need to act on.
    fn is_open(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "sending" | "failed")
    }
}

fn cell(row: &[Value], i: usize) -> String {
    match row.get(i) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Parses `queue!A2:L` values (data rows only). Blank rows are skipped.
pub(super) fn parse_queue_rows(values: &Value) -> Vec<QueueItem> {
    let rows = values.as_array().cloned().unwrap_or_default();
    rows.iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let row = row.as_array()?;
            let id = cell(row, 0);
            if id.is_empty() {
                return None;
            }
            Some(QueueItem {
                row: i + 2,
                id,
                status: cell(row, 1),
                send_at: cell(row, 2),
                draft_id: cell(row, 3),
                thread_id: cell(row, 4),
                to: cell(row, 5),
                subject: cell(row, 6),
                created_at: cell(row, 7),
                attempts: cell(row, 8),
                sent_at: cell(row, 9),
                sent_message_id: cell(row, 10),
                note: cell(row, 11),
            })
        })
        .collect()
}

/// Builds the row appended for a newly scheduled message.
fn new_queue_row(
    id: &str,
    send_at: DateTime<Utc>,
    draft_id: &str,
    thread_id: &str,
    to: &str,
    subject: &str,
    now: DateTime<Utc>,
) -> Vec<String> {
    vec![
        id.to_string(),
        "queued".to_string(),
        utc_string(send_at),
        draft_id.to_string(),
        thread_id.to_string(),
        to.to_string(),
        subject.to_string(),
        utc_string(now),
        "0".to_string(),
        String::new(),
        String::new(),
        String::new(),
    ]
}

/// What the worker last reported in the `worker` tab.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct WorkerState {
    last_run: Option<String>,
    last_summary: Option<String>,
    last_error: Option<String>,
    version: Option<String>,
    trigger_installed: Option<bool>,
}

/// Parses the `worker!A1:B10` key/value pairs.
pub(super) fn parse_worker(values: &Value) -> WorkerState {
    let mut state = WorkerState::default();
    for row in values.as_array().cloned().unwrap_or_default() {
        let Some(row) = row.as_array() else { continue };
        let key = cell(row, 0);
        let value = cell(row, 1);
        let value = (!value.is_empty()).then_some(value);
        match key.as_str() {
            "lastRun" => state.last_run = value,
            "lastSummary" => state.last_summary = value,
            "lastError" => state.last_error = value,
            "version" => state.version = value,
            "triggerInstalled" => state.trigger_installed = value.map(|v| v == "true"),
            _ => {}
        }
    }
    state
}

/// Summarizes the worker's health for agents: a `state` plus what to do about it.
///
/// States: `active` (ran in the last few minutes), `stale` (installed but
/// silent), `stopped` (trigger removed) and `not_installed` (never ran).
pub(super) fn worker_health(
    state: &WorkerState,
    now: DateTime<Utc>,
    script_id: Option<&str>,
) -> Value {
    let last_run = state
        .last_run
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let editor = script_id.map(editor_url);

    let (code, message) = if state.trigger_installed == Some(false) {
        (
            "stopped",
            "The worker's trigger is removed, so queued messages will not be sent. Run `install` in the script editor.".to_string(),
        )
    } else {
        match last_run {
            None => (
                "not_installed",
                "The worker has never run. Open the script editor, pick `install`, press Run and approve the permissions.".to_string(),
            ),
            Some(at) if (now - at).num_seconds() <= ACTIVE_WITHIN_SECS => (
                "active",
                "The worker is running and sends due messages within about a minute.".to_string(),
            ),
            Some(at) => (
                "stale",
                format!(
                    "The worker last ran {} minutes ago. Check its executions in the script editor, or run `install` there again.",
                    (now - at).num_minutes()
                ),
            ),
        }
    };

    let mut v = json!({
        "state": code,
        "message": message,
        "lastRun": state.last_run,
        "lastSummary": state.last_summary,
        "lastError": state.last_error.as_deref().filter(|s| !s.is_empty()),
        "version": state.version,
        "expectedVersion": WORKER_VERSION.to_string(),
    });
    if let Some(url) = editor {
        v["editorUrl"] = json!(url);
    }
    v
}

/// Google file IDs are `[A-Za-z0-9_-]`; keep those readable in URLs shown to
/// agents and encode anything else.
fn url_id(id: &str) -> String {
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        id.to_string()
    } else {
        crate::validate::encode_path_segment(id)
    }
}

fn editor_url(script_id: &str) -> String {
    format!("https://script.google.com/d/{}/edit", url_id(script_id))
}

fn sheet_url(spreadsheet_id: &str) -> String {
    format!(
        "https://docs.google.com/spreadsheets/d/{}/edit",
        url_id(spreadsheet_id)
    )
}

fn account_email() -> Option<String> {
    crate::accounts::active_account().map(|s| s.email.clone())
}

/// `--account EMAIL ` for commands echoed back to the agent, or nothing.
fn account_flag() -> String {
    account_email()
        .map(|e| format!("--account {e} "))
        .unwrap_or_default()
}

fn not_set_up_error() -> GwsError {
    GwsError::Validation(format!(
        "Scheduled send is not set up for {}. Run `gws {}gmail +schedule-setup` first (one time per account).",
        account_email().unwrap_or_else(|| "this account".to_string()),
        account_flag()
    ))
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/// Maps an error response, adding the fix for the Apps Script API user setting.
fn api_error(status: u16, body: &str, context: &str) -> GwsError {
    let err = build_api_error(status, body, context);
    if body.contains("Apps Script API") && body.contains("enable") {
        if let GwsError::Api {
            code,
            message,
            reason,
            enable_url,
        } = err
        {
            return GwsError::Api {
                code,
                message: format!(
                    "{message} Turn on \"Google Apps Script API\" at {SCRIPT_SETTINGS_URL} \
                     (signed in as {}), then run `gws {}gmail +schedule-setup` again.",
                    account_email().unwrap_or_else(|| "this account".to_string()),
                    account_flag()
                ),
                reason,
                enable_url,
            };
        }
    }
    err
}

/// Sends a request, retrying rate limits and connection failures (the request
/// never reached Google, so retrying a POST cannot duplicate it).
async fn call(req: reqwest::RequestBuilder, context: &str) -> Result<Value, GwsError> {
    // Every body built here is in memory, so the request can be cloned per attempt.
    let sent = if req.try_clone().is_some() {
        crate::client::send_with_retry(|| req.try_clone().expect("in-memory request body")).await
    } else {
        req.send().await
    };
    let resp = sent.map_err(|e| GwsError::Other(anyhow::anyhow!("{context}: {e}")))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(api_error(status.as_u16(), &text, context));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text)
        .map_err(|e| GwsError::Other(anyhow::anyhow!("{context}: invalid JSON response: {e}")))
}

fn is_not_found(err: &GwsError) -> bool {
    matches!(err, GwsError::Api { code: 404, .. })
}

struct Session {
    client: reqwest::Client,
    token: String,
}

impl Session {
    async fn new() -> Result<Self, GwsError> {
        let token = auth::get_token(SCHEDULE_SCOPES)
            .await
            .map_err(|e| GwsError::Auth(format!("Auth failed for scheduled send: {e}")))?;
        Ok(Self {
            client: crate::client::build_client()?,
            token,
        })
    }

    async fn timezone(&self) -> Tz {
        crate::timezone::resolve_account_timezone(&self.client, &self.token, None)
            .await
            .unwrap_or(chrono_tz::UTC)
    }
}

/// The queue spreadsheet and its worker script, as recorded in Drive.
#[derive(Debug, Clone)]
struct QueueRef {
    spreadsheet_id: String,
    script_id: Option<String>,
}

fn queue_marker_query() -> String {
    format!(
        "appProperties has {{ key='{QUEUE_MARKER_KEY}' and value='{QUEUE_MARKER_VALUE}' }} \
         and trashed=false and mimeType='application/vnd.google-apps.spreadsheet'"
    )
}

async fn find_queue(s: &Session) -> Result<Option<QueueRef>, GwsError> {
    let v = call(
        s.client
            .get(DRIVE_API)
            .query(&[
                ("q", queue_marker_query().as_str()),
                ("fields", "files(id,appProperties)"),
                ("orderBy", "createdTime"),
                ("spaces", "drive"),
            ])
            .bearer_auth(&s.token),
        "Failed to look up the scheduled send queue in Drive",
    )
    .await?;
    Ok(v.get("files")
        .and_then(|f| f.as_array())
        .and_then(|f| f.first())
        .map(|file| QueueRef {
            spreadsheet_id: file["id"].as_str().unwrap_or_default().to_string(),
            script_id: file["appProperties"][SCRIPT_ID_KEY]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
        .filter(|q| !q.spreadsheet_id.is_empty()))
}

async fn require_queue(s: &Session) -> Result<QueueRef, GwsError> {
    find_queue(s).await?.ok_or_else(not_set_up_error)
}

async fn set_app_property(
    s: &Session,
    file_id: &str,
    key: &str,
    value: &str,
) -> Result<(), GwsError> {
    let url = format!(
        "{DRIVE_API}/{}",
        crate::validate::encode_path_segment(file_id)
    );
    call(
        s.client
            .patch(url)
            .query(&[("fields", "id")])
            .bearer_auth(&s.token)
            .json(&json!({ "appProperties": { key: value } })),
        "Failed to tag the queue spreadsheet in Drive",
    )
    .await?;
    Ok(())
}

/// Reads the queue rows and the worker state in one call.
async fn read_queue(
    s: &Session,
    spreadsheet_id: &str,
) -> Result<(Vec<QueueItem>, WorkerState), GwsError> {
    let url = format!(
        "{SHEETS_API}/{}/values:batchGet",
        crate::validate::encode_path_segment(spreadsheet_id)
    );
    let queue_range = format!("{QUEUE_TAB}!A2:L");
    let worker_range = format!("{WORKER_TAB}!A1:B10");
    let v = call(
        s.client
            .get(url)
            .query(&[
                ("ranges", queue_range.as_str()),
                ("ranges", worker_range.as_str()),
            ])
            .bearer_auth(&s.token),
        "Failed to read the scheduled send queue",
    )
    .await?;
    let ranges = v["valueRanges"].as_array().cloned().unwrap_or_default();
    let queue = ranges
        .first()
        .map(|r| parse_queue_rows(&r["values"]))
        .unwrap_or_default();
    let worker = ranges
        .get(1)
        .map(|r| parse_worker(&r["values"]))
        .unwrap_or_default();
    Ok((queue, worker))
}

async fn write_cells(
    s: &Session,
    spreadsheet_id: &str,
    data: Vec<(String, String)>,
) -> Result<(), GwsError> {
    let url = format!(
        "{SHEETS_API}/{}/values:batchUpdate",
        crate::validate::encode_path_segment(spreadsheet_id)
    );
    let data: Vec<Value> = data
        .into_iter()
        .map(|(range, value)| json!({ "range": range, "values": [[value]] }))
        .collect();
    call(
        s.client
            .post(url)
            .bearer_auth(&s.token)
            .json(&json!({ "valueInputOption": "RAW", "data": data })),
        "Failed to update the scheduled send queue",
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// --send-at
// ---------------------------------------------------------------------------

/// Builds a `multipart/related` body for the Gmail upload endpoint.
fn multipart_body(metadata: &Value, raw_message: &str, boundary: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(raw_message.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: message/rfc822\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(raw_message.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn header_value(message: &Value, name: &str) -> String {
    message["payload"]["headers"]
        .as_array()
        .and_then(|headers| {
            headers.iter().find(|h| {
                h["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
        })
        .and_then(|h| h["value"].as_str())
        .unwrap_or_default()
        .to_string()
}

async fn delete_draft(s: &Session, draft_id: &str) -> Result<(), GwsError> {
    let url = format!(
        "{GMAIL_API}/drafts/{}",
        crate::validate::encode_path_segment(draft_id)
    );
    match call(
        s.client.delete(url).bearer_auth(&s.token),
        "Failed to delete the draft",
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Handles `--send-at`: saves the message as a draft and queues it.
pub(super) async fn schedule_raw_email(
    matches: &ArgMatches,
    raw_message: &str,
    thread_id: Option<&str>,
    when: &str,
) -> Result<(), GwsError> {
    if matches.get_flag("dry-run") {
        return schedule_dry_run(raw_message, thread_id, when).await;
    }

    let s = Session::new().await?;
    let tz = s.timezone().await;
    let now = Utc::now();
    let send_at = parse_send_at(when, now, tz)?;
    let queue = require_queue(&s).await?;
    let (_, worker) = read_queue(&s, &queue.spreadsheet_id).await?;
    let health = worker_health(&worker, now, queue.script_id.as_deref());

    // 1. Save the draft.
    let boundary = format!("gws_schedule_{}", uuid::Uuid::new_v4().simple());
    let metadata = match thread_id {
        Some(id) => json!({ "message": { "threadId": id } }),
        None => json!({ "message": {} }),
    };
    let draft = call(
        s.client
            .post(format!("{GMAIL_UPLOAD_API}/drafts"))
            .query(&[("uploadType", "multipart")])
            .bearer_auth(&s.token)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .body(multipart_body(&metadata, raw_message, &boundary)),
        "Failed to save the message as a draft",
    )
    .await?;
    let draft_id = draft["id"].as_str().unwrap_or_default().to_string();
    let message_id = draft["message"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let draft_thread = draft["message"]["threadId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if draft_id.is_empty() {
        return Err(GwsError::Other(anyhow::anyhow!(
            "Gmail did not return a draft ID; nothing was scheduled"
        )));
    }

    // 2. Read back the decoded To and Subject for the queue (best effort).
    let draft_url = format!(
        "{GMAIL_API}/drafts/{}",
        crate::validate::encode_path_segment(&draft_id)
    );
    let details = call(
        s.client
            .get(draft_url)
            .query(&[
                ("format", "metadata"),
                ("metadataHeaders", "To"),
                ("metadataHeaders", "Subject"),
            ])
            .bearer_auth(&s.token),
        "Failed to read the draft back",
    )
    .await
    .unwrap_or(Value::Null);
    let to = header_value(&details["message"], "To");
    let subject = header_value(&details["message"], "Subject");

    // 3. Queue it. If that fails, remove the draft so nothing is half-scheduled.
    let id = new_schedule_id();
    let row = new_queue_row(&id, send_at, &draft_id, &draft_thread, &to, &subject, now);
    let append_url = format!(
        "{SHEETS_API}/{}/values/{}:append",
        crate::validate::encode_path_segment(&queue.spreadsheet_id),
        crate::validate::encode_path_segment(&format!("{QUEUE_TAB}!A:L"))
    );
    if let Err(e) = call(
        s.client
            .post(append_url)
            .query(&[
                ("valueInputOption", "RAW"),
                ("insertDataOption", "INSERT_ROWS"),
            ])
            .bearer_auth(&s.token)
            .json(&json!({ "values": [row] })),
        "Failed to add the message to the scheduled send queue",
    )
    .await
    {
        let cleanup = match delete_draft(&s, &draft_id).await {
            Ok(()) => "The draft was removed again".to_string(),
            Err(_) => format!("The draft {draft_id} was left in Drafts; delete it by hand"),
        };
        return Err(GwsError::Other(anyhow::anyhow!(
            "{e}. {cleanup}; nothing was scheduled."
        )));
    }

    let mut out = json!({
        "status": "scheduled",
        "account": account_email(),
        "id": id,
        "sendAt": utc_string(send_at),
        "sendAtLocal": local_string(send_at, tz),
        "timezone": tz.to_string(),
        "draftId": draft_id,
        "messageId": message_id,
        "threadId": draft_thread,
        "to": to,
        "subject": subject,
        "queueUrl": sheet_url(&queue.spreadsheet_id),
        "worker": health,
        "cancel": format!("gws {}gmail +schedule-cancel --id {id}", account_flag()),
        "note": "Gmail sends it from Drafts within about a minute of sendAt. Do not edit or send the draft by hand; cancel and schedule again instead.",
    });
    if health["state"] != "active" {
        out["warning"] = json!(format!(
            "Queued, but the worker is {}: {}",
            health["state"].as_str().unwrap_or("unknown"),
            health["message"].as_str().unwrap_or_default()
        ));
    }
    print_json(&out);
    Ok(())
}

async fn schedule_dry_run(
    raw_message: &str,
    thread_id: Option<&str>,
    when: &str,
) -> Result<(), GwsError> {
    // Use the account timezone if a token is at hand, else the cached or local one.
    let (client, token) = match Session::new().await {
        Ok(s) => (s.client, s.token),
        Err(_) => (crate::client::build_client()?, String::new()),
    };
    let tz = crate::timezone::resolve_account_timezone(&client, &token, None)
        .await
        .unwrap_or(chrono_tz::UTC);
    let send_at = parse_send_at(when, Utc::now(), tz)?;
    print_json(&json!({
        "dryRun": true,
        "status": "would_schedule",
        "account": account_email(),
        "sendAt": utc_string(send_at),
        "sendAtLocal": local_string(send_at, tz),
        "timezone": tz.to_string(),
        "threadId": thread_id,
        "messageBytes": raw_message.len(),
        "steps": [
            "find the queue spreadsheet in Drive (appProperties marker)",
            "POST gmail users.drafts.create (multipart upload)",
            "POST sheets values.append to queue!A:L",
        ],
    }));
    Ok(())
}

fn print_json(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
    );
}

// ---------------------------------------------------------------------------
// +schedule-setup
// ---------------------------------------------------------------------------

fn header_cells() -> Vec<Value> {
    HEADER
        .iter()
        .map(|h| {
            json!({
                "userEnteredValue": { "stringValue": h },
                "userEnteredFormat": { "textFormat": { "bold": true } },
            })
        })
        .collect()
}

fn create_spreadsheet_body() -> Value {
    json!({
        "properties": { "title": QUEUE_TITLE },
        "sheets": [
            {
                "properties": {
                    "title": QUEUE_TAB,
                    "gridProperties": { "frozenRowCount": 1, "columnCount": HEADER.len() },
                },
                "data": [{ "startRow": 0, "startColumn": 0, "rowData": [{ "values": header_cells() }] }],
            },
            {
                "properties": {
                    "title": WORKER_TAB,
                    "gridProperties": { "rowCount": 10, "columnCount": 2 },
                },
            },
        ],
    })
}

/// Plain-text format on both tabs, so Sheets never turns times into dates.
fn text_format_requests(sheet_ids: &[i64]) -> Value {
    let requests: Vec<Value> = sheet_ids
        .iter()
        .map(|id| {
            json!({
                "repeatCell": {
                    "range": { "sheetId": id },
                    "cell": { "userEnteredFormat": { "numberFormat": { "type": "TEXT" } } },
                    "fields": "userEnteredFormat.numberFormat",
                }
            })
        })
        .collect();
    json!({ "requests": requests })
}

fn script_content_body() -> Value {
    json!({
        "files": [
            { "name": "appsscript", "type": "JSON", "source": WORKER_MANIFEST },
            { "name": "Code", "type": "SERVER_JS", "source": WORKER_SOURCE },
        ]
    })
}

async fn create_queue(s: &Session) -> Result<String, GwsError> {
    let created = call(
        s.client
            .post(SHEETS_API)
            .bearer_auth(&s.token)
            .json(&create_spreadsheet_body()),
        "Failed to create the queue spreadsheet",
    )
    .await?;
    let id = created["spreadsheetId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if id.is_empty() {
        return Err(GwsError::Other(anyhow::anyhow!(
            "Sheets did not return a spreadsheet ID"
        )));
    }
    let sheet_ids: Vec<i64> = created["sheets"]
        .as_array()
        .map(|sheets| {
            sheets
                .iter()
                .filter_map(|sh| sh["properties"]["sheetId"].as_i64())
                .collect()
        })
        .unwrap_or_default();
    call(
        s.client
            .post(format!(
                "{SHEETS_API}/{}:batchUpdate",
                crate::validate::encode_path_segment(&id)
            ))
            .bearer_auth(&s.token)
            .json(&text_format_requests(&sheet_ids)),
        "Failed to format the queue spreadsheet",
    )
    .await?;
    set_app_property(s, &id, QUEUE_MARKER_KEY, QUEUE_MARKER_VALUE).await?;
    Ok(id)
}

async fn push_script(s: &Session, script_id: &str) -> Result<(), GwsError> {
    call(
        s.client
            .put(format!(
                "{SCRIPT_API}/{}/content",
                crate::validate::encode_path_segment(script_id)
            ))
            .bearer_auth(&s.token)
            .json(&script_content_body()),
        "Failed to upload the worker script",
    )
    .await?;
    Ok(())
}

/// Creates the bound script if needed and uploads the current worker code.
/// Returns the script ID and whether it was created now.
async fn ensure_script(s: &Session, queue: &QueueRef) -> Result<(String, bool), GwsError> {
    if let Some(id) = &queue.script_id {
        match push_script(s, id).await {
            Ok(()) => return Ok((id.clone(), false)),
            // The script was deleted by hand: make a new one.
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let created = call(
        s.client
            .post(SCRIPT_API)
            .bearer_auth(&s.token)
            .json(&json!({ "title": SCRIPT_TITLE, "parentId": queue.spreadsheet_id })),
        "Failed to create the worker script",
    )
    .await?;
    let id = created["scriptId"].as_str().unwrap_or_default().to_string();
    if id.is_empty() {
        return Err(GwsError::Other(anyhow::anyhow!(
            "Apps Script did not return a script ID"
        )));
    }
    set_app_property(s, &queue.spreadsheet_id, SCRIPT_ID_KEY, &id).await?;
    push_script(s, &id).await?;
    Ok((id, true))
}

fn install_steps(script_id: &str) -> Vec<String> {
    let account = account_email().unwrap_or_else(|| "the account".to_string());
    vec![
        format!(
            "Open {} in a browser signed in as {account}.",
            editor_url(script_id)
        ),
        "In the toolbar, pick `install` in the function menu next to Debug, then press Run.".to_string(),
        "Approve the permissions (Gmail drafts, this spreadsheet, triggers). If Google says the app isn't verified, choose Advanced, then Go to gws scheduled send worker; it is your own script.".to_string(),
        format!(
            "Run `gws {}gmail +schedule-setup` again: status should be `ready`.",
            account_flag()
        ),
    ]
}

pub(super) async fn handle_schedule_setup(matches: &ArgMatches) -> Result<(), GwsError> {
    if matches.get_flag("dry-run") {
        print_json(&json!({
            "dryRun": true,
            "account": account_email(),
            "steps": [
                "find the queue spreadsheet in Drive by its appProperties marker, or create it",
                "create the Apps Script bound to it, or reuse the recorded one",
                format!("upload the worker code (version {WORKER_VERSION})"),
                "read the worker tab to report whether the worker is running",
            ],
        }));
        return Ok(());
    }

    let s = Session::new().await?;
    let (queue, created_queue) = match find_queue(&s).await? {
        Some(q) => (q, false),
        None => {
            let id = create_queue(&s).await?;
            (
                QueueRef {
                    spreadsheet_id: id,
                    script_id: None,
                },
                true,
            )
        }
    };
    let (script_id, created_script) = ensure_script(&s, &queue).await?;
    let (items, worker) = read_queue(&s, &queue.spreadsheet_id).await?;
    let health = worker_health(&worker, Utc::now(), Some(&script_id));
    let ready = health["state"] == "active";

    let mut out = json!({
        "status": if ready { "ready" } else { "needs_install" },
        "account": account_email(),
        "queue": {
            "spreadsheetId": queue.spreadsheet_id,
            "url": sheet_url(&queue.spreadsheet_id),
            "created": created_queue,
            "queued": items.iter().filter(|i| i.status == "queued").count(),
        },
        "script": {
            "scriptId": script_id,
            "editorUrl": editor_url(&script_id),
            "created": created_script,
            "version": WORKER_VERSION,
        },
        "worker": health,
    });
    if ready {
        out["usage"] = json!(format!(
            "gws {}gmail +send --to a@example.com --subject 'Hi' --body 'Hello' --send-at '+2h'",
            account_flag()
        ));
    } else {
        out["nextSteps"] = json!(install_steps(&script_id));
    }
    print_json(&out);
    Ok(())
}

// ---------------------------------------------------------------------------
// +schedule-list
// ---------------------------------------------------------------------------

pub(super) async fn handle_schedule_list(matches: &ArgMatches) -> Result<(), GwsError> {
    let include_all = matches.get_flag("all");
    let s = Session::new().await?;
    let queue = require_queue(&s).await?;
    let tz = s.timezone().await;
    let (mut items, worker) = read_queue(&s, &queue.spreadsheet_id).await?;
    items.sort_by(|a, b| a.send_at.cmp(&b.send_at));

    let mut counts = serde_json::Map::new();
    for item in &items {
        let n = counts
            .get(&item.status)
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        counts.insert(item.status.clone(), json!(n + 1));
    }
    let shown: Vec<Value> = items
        .iter()
        .filter(|i| include_all || i.is_open())
        .map(|i| i.to_json(tz))
        .collect();

    print_json(&json!({
        "account": account_email(),
        "timezone": tz.to_string(),
        "worker": worker_health(&worker, Utc::now(), queue.script_id.as_deref()),
        "queueUrl": sheet_url(&queue.spreadsheet_id),
        "counts": counts,
        "filter": if include_all { "all" } else { "open (queued, sending, failed)" },
        "items": shown,
    }));
    Ok(())
}

// ---------------------------------------------------------------------------
// +schedule-cancel
// ---------------------------------------------------------------------------

/// Why a row cannot be cancelled, or `None` if it can.
pub(super) fn cancel_blocker(item: &QueueItem) -> Option<String> {
    match item.status.as_str() {
        "queued" => None,
        "sending" => Some(format!(
            "{} is being sent right now and can no longer be cancelled",
            item.id
        )),
        "sent" => Some(format!(
            "{} was already sent at {} (message {})",
            item.id, item.sent_at, item.sent_message_id
        )),
        "cancelled" => Some(format!("{} is already cancelled", item.id)),
        other => Some(format!(
            "{} has status '{other}' and is not waiting to be sent",
            item.id
        )),
    }
}

pub(super) async fn handle_schedule_cancel(matches: &ArgMatches) -> Result<(), GwsError> {
    let id = matches
        .get_one::<String>("id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if id.is_empty() || id.chars().any(|c| c.is_control()) {
        return Err(GwsError::Validation(
            "--id must be a schedule ID such as sch_1a2b3c4d5e6f".to_string(),
        ));
    }
    let delete = matches.get_flag("delete-draft");

    if matches.get_flag("dry-run") {
        print_json(&json!({
            "dryRun": true,
            "account": account_email(),
            "id": id,
            "steps": [
                "read the queue and check the row is still queued",
                "set its status to cancelled",
                if delete { "delete its Gmail draft" } else { "keep its Gmail draft" },
            ],
        }));
        return Ok(());
    }

    let s = Session::new().await?;
    let queue = require_queue(&s).await?;
    let (items, _) = read_queue(&s, &queue.spreadsheet_id).await?;
    let item = items.into_iter().find(|i| i.id == id).ok_or_else(|| {
        GwsError::Validation(format!(
            "No scheduled message with id '{}'. List them with `gws {}gmail +schedule-list --all`.",
            crate::output::sanitize_for_terminal(&id),
            account_flag()
        ))
    })?;
    if let Some(reason) = cancel_blocker(&item) {
        return Err(GwsError::Validation(format!("Cannot cancel: {reason}.")));
    }

    let note = format!("Cancelled by gws at {}", utc_string(Utc::now()));
    write_cells(
        &s,
        &queue.spreadsheet_id,
        vec![
            (
                format!("{QUEUE_TAB}!B{}", item.row),
                "cancelled".to_string(),
            ),
            (format!("{QUEUE_TAB}!L{}", item.row), note),
        ],
    )
    .await?;

    let draft_deleted = if delete && !item.draft_id.is_empty() {
        delete_draft(&s, &item.draft_id).await?;
        true
    } else {
        false
    };

    let mut out = json!({
        "status": "cancelled",
        "account": account_email(),
        "id": item.id,
        "sendAt": item.send_at,
        "to": item.to,
        "subject": item.subject,
        "draftId": item.draft_id,
        "draftDeleted": draft_deleted,
    });
    if !draft_deleted {
        out["note"] = json!("The message is still in Drafts. Pass --delete-draft to remove it, or reschedule it with a new --send-at command.");
    }
    print_json(&out);
    Ok(())
}

// ---------------------------------------------------------------------------
// Command definitions
// ---------------------------------------------------------------------------

/// The `--send-at` flag shared by `+send`, `+reply`, `+reply-all` and `+forward`.
pub(super) fn send_at_arg() -> Arg {
    Arg::new("send-at")
        .long("send-at")
        .value_name("WHEN")
        .conflicts_with("draft")
        .help(
            "Schedule instead of sending now: 2026-12-16T09:00:00+03:30, local '2026-12-16 09:00' \
             (account timezone), or relative +90m/+2h/+1d. Needs one-time `gmail +schedule-setup`",
        )
}

pub(super) fn schedule_commands() -> Vec<Command> {
    vec![
        Command::new("+schedule-setup")
            .about("[Helper] Set up scheduled send (--send-at) for this account")
            .arg(
                Arg::new("dry-run")
                    .long("dry-run")
                    .help("Show what would be created without doing it")
                    .action(ArgAction::SetTrue),
            )
            .after_help(
                "\
EXAMPLES:
  gws gmail +schedule-setup
  gws --account me@example.com gmail +schedule-setup

HOW IT WORKS:
  The Gmail API cannot schedule a send, so gws keeps a queue. This command
  creates a spreadsheet named 'gws scheduled send' in your Drive and an Apps
  Script bound to it. The script runs every minute on Google's servers and
  sends the Gmail drafts that are due, so this machine can be off.

TIPS:
  Run it once per account. It is safe to run again: it reuses the queue,
  uploads the latest worker code, and reports the worker's health.
  First run only: turn on 'Google Apps Script API' at
  https://script.google.com/home/usersettings if asked, then open the script
  editor URL from the output, run `install`, and approve the permissions.
  Output `status` is `ready` once the worker runs, else `needs_install` with
  `nextSteps`.",
            ),
        Command::new("+schedule-list")
            .about("[Helper] List scheduled messages and the worker's health")
            .arg(
                Arg::new("all")
                    .long("all")
                    .help("Include sent, cancelled and expired messages (default: queued, sending, failed)")
                    .action(ArgAction::SetTrue),
            )
            .after_help(
                "\
EXAMPLES:
  gws gmail +schedule-list
  gws gmail +schedule-list --all
  gws gmail +schedule-list | jq '.items[] | select(.status==\"failed\")'

TIPS:
  Read-only. Statuses: queued, sending, sent, failed, cancelled, expired.
  `worker.state` is active, stale, stopped or not_installed; anything but
  active means queued messages are not going out.
  Times are UTC in `sendAt` and the account timezone in `sendAtLocal`.",
            ),
        Command::new("+schedule-cancel")
            .about("[Helper] Cancel a scheduled message before it is sent")
            .arg(
                Arg::new("id")
                    .long("id")
                    .help("Schedule ID from --send-at or +schedule-list (sch_...)")
                    .required(true)
                    .value_name("ID"),
            )
            .arg(
                Arg::new("delete-draft")
                    .long("delete-draft")
                    .help("Also delete the message's Gmail draft (default: keep it in Drafts)")
                    .action(ArgAction::SetTrue),
            )
            .arg(
                Arg::new("dry-run")
                    .long("dry-run")
                    .help("Show what would change without doing it")
                    .action(ArgAction::SetTrue),
            )
            .after_help(
                "\
EXAMPLES:
  gws gmail +schedule-cancel --id sch_1a2b3c4d5e6f
  gws gmail +schedule-cancel --id sch_1a2b3c4d5e6f --delete-draft

TIPS:
  Only a `queued` message can be cancelled. To change the time or content,
  cancel with --delete-draft and schedule the message again.
  A cancel in the same minute as the send time can lose the race with the
  worker; check `+schedule-list --all` if it matters.",
            ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap()
    }

    fn tehran() -> Tz {
        "Asia/Tehran".parse().unwrap()
    }

    #[test]
    fn parses_rfc3339_with_offset() {
        let at = parse_send_at("2026-12-16T09:00:00+03:30", now(), chrono_tz::UTC).unwrap();
        assert_eq!(utc_string(at), "2026-12-16T05:30:00Z");
    }

    #[test]
    fn parses_offset_without_seconds_and_z() {
        let a = parse_send_at("2026-12-16T09:00+03:30", now(), chrono_tz::UTC).unwrap();
        assert_eq!(utc_string(a), "2026-12-16T05:30:00Z");
        let b = parse_send_at("2026-12-16T05:30Z", now(), chrono_tz::UTC).unwrap();
        assert_eq!(utc_string(b), "2026-12-16T05:30:00Z");
        let c = parse_send_at("2026-12-16 09:00+03:30", now(), chrono_tz::UTC).unwrap();
        assert_eq!(utc_string(c), "2026-12-16T05:30:00Z");
    }

    #[test]
    fn local_time_uses_account_timezone() {
        let at = parse_send_at("2026-12-16 09:00", now(), tehran()).unwrap();
        assert_eq!(utc_string(at), "2026-12-16T05:30:00Z");
        let at = parse_send_at("2026-12-16T09:00:30", now(), chrono_tz::UTC).unwrap();
        assert_eq!(utc_string(at), "2026-12-16T09:00:30Z");
    }

    #[test]
    fn relative_times() {
        assert_eq!(
            utc_string(parse_send_at("+90m", now(), chrono_tz::UTC).unwrap()),
            "2026-12-15T13:30:00Z"
        );
        assert_eq!(
            utc_string(parse_send_at("+1h30m", now(), chrono_tz::UTC).unwrap()),
            "2026-12-15T13:30:00Z"
        );
        assert_eq!(
            utc_string(parse_send_at(" +1d ", now(), chrono_tz::UTC).unwrap()),
            "2026-12-16T12:00:00Z"
        );
        assert_eq!(
            utc_string(parse_send_at("+2w", now(), chrono_tz::UTC).unwrap()),
            "2026-12-29T12:00:00Z"
        );
    }

    #[test]
    fn rejects_bad_relative_times() {
        for bad in ["+", "+2", "+h", "+2x", "+0m", "+-5m", "+9999999m"] {
            assert!(parse_send_at(bad, now(), chrono_tz::UTC).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_garbage_past_and_far_future() {
        assert!(parse_send_at("", now(), chrono_tz::UTC).is_err());
        assert!(parse_send_at("tomorrow", now(), chrono_tz::UTC).is_err());
        assert!(parse_send_at("2026-12-16\n09:00", now(), chrono_tz::UTC).is_err());
        assert!(parse_send_at("2026-12-15T11:00:00Z", now(), chrono_tz::UTC).is_err());
        assert!(parse_send_at("2028-01-01T00:00:00Z", now(), chrono_tz::UTC).is_err());
        // A few seconds late is fine (clock skew, slow agent).
        assert!(parse_send_at("2026-12-15T11:59:30Z", now(), chrono_tz::UTC).is_ok());
    }

    #[test]
    fn error_names_the_accepted_formats() {
        let err = parse_send_at("next week", now(), chrono_tz::UTC).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("+2h"), "{msg}");
        assert!(msg.contains("RFC 3339"), "{msg}");
    }

    #[test]
    fn dst_gap_is_rejected() {
        let ny: Tz = "America/New_York".parse().unwrap();
        let now = Utc.with_ymd_and_hms(2027, 3, 1, 0, 0, 0).unwrap();
        assert!(parse_send_at("2027-03-14 02:30", now, ny).is_err());
        assert!(parse_send_at("2027-03-14 03:30", now, ny).is_ok());
    }

    #[test]
    fn schedule_ids_are_short_and_unique() {
        let a = new_schedule_id();
        let b = new_schedule_id();
        assert!(a.starts_with("sch_") && a.len() == 16, "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn queue_row_matches_header() {
        let row = new_queue_row(
            "sch_x",
            now() + Duration::hours(1),
            "r-1",
            "t1",
            "a@b.c",
            "Hi",
            now(),
        );
        assert_eq!(row.len(), HEADER.len());
        assert_eq!(row[1], "queued");
        assert_eq!(row[2], "2026-12-15T13:00:00Z");
        assert_eq!(row[7], "2026-12-15T12:00:00Z");
    }

    #[test]
    fn parses_queue_rows_and_skips_blanks() {
        let values = json!([
            [
                "sch_a",
                "queued",
                "2026-12-16T05:30:00Z",
                "r-1",
                "t1",
                "a@b.c",
                "Hi",
                "2026-12-15T12:00:00Z",
                "0"
            ],
            [],
            ["", "queued"],
            [
                "sch_b",
                "sent",
                "2026-12-15T05:30:00Z",
                "r-2",
                "t2",
                "x@y.z",
                "Yo",
                "c",
                "1",
                "s",
                "m2",
                ""
            ]
        ]);
        let items = parse_queue_rows(&values);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "sch_a");
        assert_eq!(items[0].row, 2);
        assert_eq!(items[0].sent_at, "");
        assert_eq!(items[1].row, 5);
        assert_eq!(items[1].sent_message_id, "m2");
        assert!(items[0].is_open());
        assert!(!items[1].is_open());
    }

    #[test]
    fn queue_item_json_has_local_time() {
        let items = parse_queue_rows(&json!([["sch_a", "queued", "2026-12-16T05:30:00Z"]]));
        let v = items[0].to_json(tehran());
        assert_eq!(v["sendAtLocal"], "2026-12-16T09:00:00+03:30");
        assert_eq!(v["sendAt"], "2026-12-16T05:30:00Z");
        assert!(v.get("row").is_none());
    }

    #[test]
    fn worker_health_states() {
        let fresh = WorkerState {
            last_run: Some("2026-12-15T11:59:00Z".into()),
            trigger_installed: Some(true),
            ..Default::default()
        };
        assert_eq!(worker_health(&fresh, now(), Some("abc"))["state"], "active");
        assert_eq!(
            worker_health(&fresh, now(), Some("abc"))["editorUrl"],
            "https://script.google.com/d/abc/edit"
        );

        let old = WorkerState {
            last_run: Some("2026-12-15T11:00:00Z".into()),
            ..Default::default()
        };
        assert_eq!(worker_health(&old, now(), None)["state"], "stale");

        let stopped = WorkerState {
            last_run: Some("2026-12-15T11:59:00Z".into()),
            trigger_installed: Some(false),
            ..Default::default()
        };
        assert_eq!(worker_health(&stopped, now(), None)["state"], "stopped");

        assert_eq!(
            worker_health(&WorkerState::default(), now(), None)["state"],
            "not_installed"
        );
    }

    #[test]
    fn parses_worker_tab() {
        let v = json!([
            ["lastRun", "2026-12-15T11:59:00Z"],
            ["lastSummary", "sent 1"],
            ["lastError", ""],
            ["version", "1"],
            ["triggerInstalled", "true"],
            ["unknown"]
        ]);
        let w = parse_worker(&v);
        assert_eq!(w.last_run.as_deref(), Some("2026-12-15T11:59:00Z"));
        assert_eq!(w.last_error, None);
        assert_eq!(w.trigger_installed, Some(true));
        assert_eq!(w.version.as_deref(), Some("1"));
    }

    #[test]
    fn cancel_only_queued() {
        let mut item = parse_queue_rows(&json!([["sch_a", "queued"]])).remove(0);
        assert!(cancel_blocker(&item).is_none());
        for status in ["sending", "sent", "cancelled", "failed", "expired"] {
            item.status = status.to_string();
            assert!(cancel_blocker(&item).is_some(), "{status}");
        }
    }

    #[test]
    fn multipart_body_has_both_parts() {
        let body = multipart_body(
            &json!({"message": {"threadId": "t1"}}),
            "Subject: x\r\n\r\nhi",
            "B",
        );
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with("--B\r\nContent-Type: application/json"));
        assert!(text.contains("{\"message\":{\"threadId\":\"t1\"}}"));
        assert!(text.contains("Content-Type: message/rfc822\r\n\r\nSubject: x"));
        assert!(text.ends_with("\r\n--B--\r\n"));
    }

    #[test]
    fn header_value_is_case_insensitive() {
        let msg = json!({"payload": {"headers": [{"name": "subject", "value": "سلام"}]}});
        assert_eq!(header_value(&msg, "Subject"), "سلام");
        assert_eq!(header_value(&msg, "To"), "");
    }

    #[test]
    fn worker_version_matches_script() {
        assert!(WORKER_SOURCE.contains(&format!("var WORKER_VERSION = {WORKER_VERSION};")));
        let manifest: Value = serde_json::from_str(WORKER_MANIFEST).unwrap();
        assert_eq!(
            manifest["dependencies"]["enabledAdvancedServices"][0]["serviceId"],
            "gmail"
        );
    }

    #[test]
    fn worker_columns_match_header() {
        for (i, name) in HEADER.iter().enumerate() {
            assert!(
                WORKER_SOURCE.contains(&format!("{name}: {},", i + 1)),
                "Code.gs COL.{name} should be {}",
                i + 1
            );
        }
    }

    #[test]
    fn spreadsheet_body_has_tabs_and_header() {
        let body = create_spreadsheet_body();
        assert_eq!(body["sheets"][0]["properties"]["title"], QUEUE_TAB);
        assert_eq!(body["sheets"][1]["properties"]["title"], WORKER_TAB);
        let header = &body["sheets"][0]["data"][0]["rowData"][0]["values"];
        assert_eq!(header.as_array().unwrap().len(), HEADER.len());
        assert_eq!(header[2]["userEnteredValue"]["stringValue"], "sendAt");
        let fmt = text_format_requests(&[0, 7]);
        assert_eq!(fmt["requests"].as_array().unwrap().len(), 2);
        assert_eq!(fmt["requests"][1]["repeatCell"]["range"]["sheetId"], 7);
    }

    #[test]
    fn script_body_has_manifest_and_code() {
        let body = script_content_body();
        assert_eq!(body["files"][0]["name"], "appsscript");
        assert_eq!(body["files"][1]["type"], "SERVER_JS");
    }

    #[test]
    fn apps_script_api_off_error_names_the_fix() {
        let body = r#"{"error":{"code":403,"message":"User has not enabled the Apps Script API. Enable it by visiting https://script.google.com/home/usersettings then retry.","status":"PERMISSION_DENIED"}}"#;
        let err = api_error(403, body, "Failed to create the worker script");
        let msg = err.to_string();
        assert!(msg.contains("usersettings"), "{msg}");
        assert!(msg.contains("+schedule-setup"), "{msg}");
    }

    #[test]
    fn urls_keep_google_ids_readable() {
        assert_eq!(
            sheet_url("17fM0_tD-x"),
            "https://docs.google.com/spreadsheets/d/17fM0_tD-x/edit"
        );
        assert_eq!(editor_url("a/b"), "https://script.google.com/d/a%2Fb/edit");
    }

    #[test]
    fn marker_query_is_well_formed() {
        let q = queue_marker_query();
        assert!(q.contains("key='gwsScheduledSend' and value='queue-v1'"));
        assert!(q.contains("trashed=false"));
    }

    #[test]
    fn send_at_conflicts_with_draft() {
        let cmd = Command::new("t")
            .arg(Arg::new("draft").long("draft").action(ArgAction::SetTrue))
            .arg(send_at_arg());
        assert!(cmd
            .clone()
            .try_get_matches_from(["t", "--draft", "--send-at", "+1h"])
            .is_err());
        assert!(cmd.try_get_matches_from(["t", "--send-at", "+1h"]).is_ok());
    }

    #[test]
    fn schedule_commands_register() {
        let names: Vec<String> = schedule_commands()
            .iter()
            .map(|c| c.get_name().to_string())
            .collect();
        assert_eq!(
            names,
            ["+schedule-setup", "+schedule-list", "+schedule-cancel"]
        );
        let cancel = schedule_commands().remove(2);
        assert!(cancel
            .clone()
            .try_get_matches_from(["+schedule-cancel"])
            .is_err());
        assert!(cancel
            .try_get_matches_from(["+schedule-cancel", "--id", "sch_x"])
            .is_ok());
    }
}
