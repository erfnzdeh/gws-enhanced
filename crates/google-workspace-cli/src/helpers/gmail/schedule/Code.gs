/**
 * gws scheduled send worker.
 *
 * Installed by `gws gmail +schedule-setup`. This script is bound to the queue
 * spreadsheet. Every minute it sends the Gmail drafts whose time has come and
 * records the outcome in the `queue` tab. It never sends a message twice: a
 * row is marked `sending` before the send call, and only a row that is still
 * `queued` is ever picked up.
 *
 * One-time setup: in the Apps Script editor, pick `install` in the function
 * menu and press Run, then approve the permissions. That creates the
 * every-minute trigger. Run `uninstall` to stop the worker.
 *
 * Managed by gws: `gws gmail +schedule-setup` overwrites this file, so edit
 * the copy in the gws repository instead.
 */

var WORKER_VERSION = 1;

var QUEUE_TAB = 'queue';
var WORKER_TAB = 'worker';

// Queue columns (1-based), matching the header row gws writes.
var COL = {
  id: 1,
  status: 2,
  sendAt: 3,
  draftId: 4,
  threadId: 5,
  to: 6,
  subject: 7,
  createdAt: 8,
  attempts: 9,
  sentAt: 10,
  sentMessageId: 11,
  note: 12,
};
var NUM_COLS = 12;

// A transient error is retried on the next minutes, up to this many attempts.
var MAX_ATTEMPTS = 3;

// A message more than this late (the worker was stopped, or Google was down)
// is not sent: it is marked `expired` so a stale message never goes out by
// surprise. Schedule it again to send it.
var MAX_LATE_MS = 24 * 60 * 60 * 1000;

// Leave headroom under Apps Script's 6-minute execution limit.
var TIME_BUDGET_MS = 4 * 60 * 1000;

/** Run once from the editor: creates the every-minute trigger. */
function install() {
  removeTriggers_();
  ScriptApp.newTrigger('tick').timeBased().everyMinutes(1).create();
  // Touch Gmail so the permission prompt covers it now, not at the first send.
  Gmail.Users.getProfile('me');
  tick();
  Logger.log('gws scheduled send worker installed. It runs every minute.');
}

/** Stops the worker. Queued rows stay queued until install() runs again. */
function uninstall() {
  removeTriggers_();
  writeWorker_({ lastSummary: 'uninstalled', triggerInstalled: 'false' });
  Logger.log('gws scheduled send worker removed.');
}

/** The trigger entry point. */
function tick() {
  var lock = LockService.getScriptLock();
  if (!lock.tryLock(10 * 1000)) {
    return; // Another run is still working through the queue.
  }
  var started = Date.now();
  var counts = { sent: 0, failed: 0, expired: 0, retry: 0, pending: 0 };
  var lastError = '';
  try {
    var sheet = SpreadsheetApp.getActiveSpreadsheet().getSheetByName(QUEUE_TAB);
    if (!sheet) {
      throw new Error('The "' + QUEUE_TAB + '" tab is missing. Run gws gmail +schedule-setup.');
    }
    var lastRow = sheet.getLastRow();
    var rows = lastRow >= 2 ? sheet.getRange(2, 1, lastRow - 1, NUM_COLS).getValues() : [];

    // Oldest due first.
    var order = [];
    for (var i = 0; i < rows.length; i++) {
      if (String(rows[i][COL.status - 1]).trim() === 'queued') {
        order.push({ index: i, at: toMillis_(rows[i][COL.sendAt - 1]) });
      }
    }
    order.sort(function (a, b) { return (a.at || 0) - (b.at || 0); });

    for (var k = 0; k < order.length; k++) {
      var item = order[k];
      var rowNumber = item.index + 2;
      var row = rows[item.index];
      var now = Date.now();

      if (isNaN(item.at)) {
        finish_(sheet, rowNumber, 'failed', { note: 'Invalid sendAt value: ' + row[COL.sendAt - 1] });
        counts.failed++;
        continue;
      }
      if (item.at > now) {
        counts.pending++;
        continue;
      }
      if (now - started > TIME_BUDGET_MS) {
        counts.pending++;
        continue; // Picked up by the next run.
      }
      if (now - item.at > MAX_LATE_MS) {
        finish_(sheet, rowNumber, 'expired', {
          note: 'Not sent: more than 24 hours late when the worker reached it. Schedule it again to send it.',
        });
        counts.expired++;
        continue;
      }

      // Re-read the status: gws may have cancelled the row since the read above.
      var statusCell = sheet.getRange(rowNumber, COL.status);
      if (String(statusCell.getValue()).trim() !== 'queued') {
        continue;
      }
      var attempts = (Number(row[COL.attempts - 1]) || 0) + 1;
      statusCell.setValue('sending');
      sheet.getRange(rowNumber, COL.attempts).setValue(String(attempts));
      SpreadsheetApp.flush();

      var draftId = String(row[COL.draftId - 1]).trim();
      try {
        var sent = Gmail.Users.Drafts.send({ id: draftId }, 'me');
        finish_(sheet, rowNumber, 'sent', {
          sentAt: new Date().toISOString(),
          sentMessageId: sent && sent.id ? sent.id : '',
          threadId: sent && sent.threadId ? sent.threadId : String(row[COL.threadId - 1]),
          note: '',
        });
        counts.sent++;
      } catch (e) {
        var message = errorText_(e);
        lastError = message;
        if (isPermanent_(message)) {
          finish_(sheet, rowNumber, 'failed', { note: explain_(message) });
          counts.failed++;
        } else if (attempts >= MAX_ATTEMPTS) {
          finish_(sheet, rowNumber, 'failed', { note: 'Gave up after ' + attempts + ' attempts: ' + message });
          counts.failed++;
        } else {
          finish_(sheet, rowNumber, 'queued', { note: 'Attempt ' + attempts + ' failed, will retry: ' + message });
          counts.retry++;
        }
      }
      SpreadsheetApp.flush();
    }
  } catch (e) {
    lastError = errorText_(e);
    throw e;
  } finally {
    writeWorker_({
      lastRun: new Date().toISOString(),
      lastSummary:
        'sent ' + counts.sent + ', failed ' + counts.failed + ', expired ' + counts.expired +
        ', retrying ' + counts.retry + ', waiting ' + counts.pending,
      lastError: lastError,
      version: String(WORKER_VERSION),
      triggerInstalled: String(hasTrigger_()),
    });
    lock.releaseLock();
  }
}

function finish_(sheet, rowNumber, status, fields) {
  sheet.getRange(rowNumber, COL.status).setValue(status);
  Object.keys(fields).forEach(function (key) {
    sheet.getRange(rowNumber, COL[key]).setValue(fields[key]);
  });
}

function toMillis_(value) {
  if (value instanceof Date) {
    return value.getTime();
  }
  return Date.parse(String(value).trim());
}

function errorText_(e) {
  return String((e && e.message) || e).slice(0, 500);
}

// A missing draft, a bad draft or a missing recipient will not fix itself.
function isPermanent_(message) {
  return /not found|notFound|Invalid|invalidArgument|Recipient address required|failedPrecondition/i.test(message);
}

function explain_(message) {
  if (/not found|notFound/i.test(message)) {
    return 'The draft no longer exists (it was sent, deleted or edited by hand in Gmail): ' + message;
  }
  return message;
}

function hasTrigger_() {
  return ScriptApp.getProjectTriggers().some(function (t) {
    return t.getHandlerFunction() === 'tick';
  });
}

function removeTriggers_() {
  ScriptApp.getProjectTriggers().forEach(function (t) {
    if (t.getHandlerFunction() === 'tick') {
      ScriptApp.deleteTrigger(t);
    }
  });
}

// The worker tab is a key/value list that gws reads to report worker health.
function writeWorker_(fields) {
  var ss = SpreadsheetApp.getActiveSpreadsheet();
  var sheet = ss.getSheetByName(WORKER_TAB) || ss.insertSheet(WORKER_TAB);
  var keys = ['lastRun', 'lastSummary', 'lastError', 'version', 'triggerInstalled'];
  var existing = sheet.getRange(1, 1, keys.length, 2).getValues();
  var current = {};
  existing.forEach(function (pair) {
    if (pair[0]) {
      current[String(pair[0])] = pair[1];
    }
  });
  var values = keys.map(function (key) {
    var value = Object.prototype.hasOwnProperty.call(fields, key) ? fields[key] : current[key];
    return [key, value === undefined || value === null ? '' : String(value)];
  });
  var range = sheet.getRange(1, 1, keys.length, 2);
  range.setNumberFormat('@');
  range.setValues(values);
}
