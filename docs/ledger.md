# The ledger: which recorded time is accepted

Recorded time is paid for by the accepted hour, so the server keeps a
ledger: for every session, how much of it was accepted, how much was
not and for which reason, and every change to those numbers since the
first one. This page defines the terms, the rules and their thresholds,
and says plainly what the ledger measures and what it does not.

The routes are in [`docs/api.md`](api.md) ("Ledger routes"). The code is
`server/src/ledger/`: `facts.rs` (what is read from a segment),
`rules.rs` (the rules; that file is the definition, this page describes
it), `mod.rs` (the worker).

## In short

- Only time the server has **verified and made final** is assessed: the
  segments below the session's watermark that verified. Anything else is
  either `pending` (uploaded, not final yet) or not in the ledger at all
  (lost, failed, never uploaded).
- Every assessed second is either **accepted** or **rejected for exactly
  one reason**. Accepted plus rejected equals the assessed time.
- A **signal** is a measurement with its numbers: what was seen, how
  often, where on the session's clock. Most signals reject time; two are
  evidence only.
- The ledger is **append-only**. A change to a session's numbers is a
  new entry; earlier entries are never changed or removed (the database
  refuses it).
- A signal is **evidence, not proof**. See "What a signal can and cannot
  show".

## Terms

| Term | Meaning |
|---|---|
| Assessed time | the summed duration of the session's final, verified segments, by their verified durations |
| Accepted | assessed time that no rule rejected (`accepted_seconds`) |
| Rejected | assessed time a rule rejected, by reason (`rejected_by_reason`, `rejected_seconds`) |
| Adjusted | the sum of the manual adjustments to the session (`adjusted_seconds`, may be negative) |
| Payable | accepted plus adjusted (`payable_seconds`). The server holds no rates and pays nothing; this is the number to pay from |
| Pending | the duration of segments that are uploaded or verified but not final, as of the last assessment (`pending_seconds`). Not accepted, not rejected, in no total |
| Signal | one kind of finding in one session, with its evidence and the spans it covers |
| Entry | one row of the ledger: an assessment whose result differs from the one before, an adjustment, or a deletion |
| Rule key | names the rules a result was computed under: `<rule version>:<12 hex digits of a hash of the thresholds>` |

All times are seconds, rounded to the millisecond. Internally they are
100 ns units, so sums do not drift.

## Where the numbers come from

1. **Facts.** When a segment is final and verified, the worker reads its
   events file once and reduces it to numbers: how many input events,
   how many of them buttons, wheel steps and keys, how many of those
   carry the `injected` flag, the stretches with any input, the
   stretches with presses, the gaps between presses (count, sum, sum of
   squares), lock and unlock, input logging paused and resumed, hooks
   blind and restored, focus changes with the application name, and
   counts of events that are outside their segment, out of order or
   unreadable. The facts are stored in `segment_facts`, keyed by the
   upload they were read from. A segment uploaded again gets new facts.
2. **Rules.** A pure function takes the session's facts, the upload
   times of its segments, the other sessions of the same device and the
   application policy, and returns accepted time, rejected time by
   reason and the signals. The same input gives the same result on any
   instance, any number of times.
3. **Entries.** The worker compares the result with where the session's
   ledger stands and appends an entry only if something differs. Each
   entry carries the difference (`accepted_delta_seconds`,
   `rejected_delta_by_reason`) and the standing after it.

A session is assessed again whenever its final prefix grows or its state
changes (a database trigger queues it, whichever code path made the
change), at most every `SEGCAP_LEDGER_ASSESS_INTERVAL_SECS` (120) while
it is still recording, and once more when the rules or thresholds
change. Any number of instances may run the worker
(`SEGCAP_LEDGER_WORKER=off` turns it off in one). Two workers on one
session, a worker that dies midway, and an assessment run twice all
leave the same entries: an assessment locks the session, compares and
appends only a difference.

## The rules

A stretch of time that two rules would reject is counted under the first
of them in this order. The order runs from what makes the recording
itself unusable to what is said about the input in it.

| # | Reason | Rejects | Threshold (default) |
|---|---|---|---|
| 1 | `replayed` | every segment whose video file has exactly the same bytes (SHA-256) as a verified segment uploaded earlier, in any session of any device | none |
| 2 | `clock_overlap` | time claimed twice inside one session: segments whose spans overlap on the session's clock count once | none |
| 3 | `wall_clock` | every segment that ends, by the session's declared start time, later than the moment the server received it | `SEGCAP_LEDGER_WALL_CLOCK_SLACK_SECS` (120) |
| 4 | `overlap` | wall-clock time that another session of the same device, registered earlier, already covers | `SEGCAP_LEDGER_OVERLAP_SLACK_SECS` (2) at each end |
| 5 | `not_measured` | every segment whose events file could not be read: larger than 16 MiB, removed by retention before it was read, or missing from storage | none |
| 6 | `locked` | time between a lock and the next unlock of the workstation | none |
| 7 | `input_off` | time for which no input was logged: the session does not log input, the segment has no events file, logging was paused, or the hooks were blind | `SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT=true` accepts this time instead |
| 8 | `blocked_app` | time a refused application was in the foreground | the application policy, see below |
| 9 | `injected` | every segment in a window in which injected events are at least a share of all buttons, wheel steps and keys | `SEGCAP_LEDGER_WINDOW_SECS` (60), `SEGCAP_LEDGER_INJECTED_MIN_EVENTS` (5), `SEGCAP_LEDGER_INJECTED_SHARE` (0.5) |
| 10 | `scripted` | every segment in a window in which the gaps between presses are nearly all the same: their coefficient of variation (standard deviation over mean) is below the limit | `SEGCAP_LEDGER_WINDOW_SECS` (60), `SEGCAP_LEDGER_SCRIPTED_MIN_GAPS` (20), `SEGCAP_LEDGER_SCRIPTED_VARIATION` (0.05) |
| 11 | `idle` | a stretch without any input, past the first part of it that is allowed | `SEGCAP_LEDGER_IDLE_SECS` (120) |

Two signals never reject anything:

| Signal | Says | Threshold (default) |
|---|---|---|
| `pointer_only` | accepted time with pointer movement but not one press for a long while | `SEGCAP_LEDGER_POINTER_ONLY_SECS` (600) |
| `clock_anomalies` | counts of events timed outside their segment (by more than 1 s), events out of order, and lines that are not events | none |

Details that decide edge cases:

- **Idle.** Any input event counts as activity: a mouse move, a button,
  a wheel step, a key. Events less than a second apart are one stretch.
  In a stretch of four minutes without input, the first two minutes are
  accepted and the last two are rejected. A hole in the recording, a
  locked stretch, and time for which input is not known end an idle
  stretch and are not idle themselves.
- **Presses.** A press is a key or button going down that was not
  already down, so a held key that auto-repeats is one press. The
  scripted rule looks only at the gaps between presses.
- **Windows.** A window is a fixed slice of the session's clock
  (`0..60 s`, `60..120 s`, ...). A segment belongs to the window its
  start falls in, and a window is accepted or rejected whole: with 10 s
  segments, one injected burst rejects up to a minute.
- **Replays.** The later upload is the replay; the earlier one keeps its
  time. When the same bytes turn up in a second session, the first
  session's holder is assessed again too, so the order of assessment
  does not matter.
- **Overlap.** Of two sessions of a device that cover the same wall-clock
  time, the one registered earlier keeps it. Wall-clock time is the
  session's declared `started_at` plus the segment's place on the
  session clock.
- **Application policy.** `blocked_app` applies the `apps` policy of the
  remote configuration (see `docs/api.md`) that was in force for the
  device when the session was registered, taken from the
  configuration's audit trail. A later change of policy does not reach
  back into sessions that were registered before it. The foreground
  application is known only from focus changes in the events file.
- **Without input logging.** By default time without an input record is
  rejected, because none of the input rules can say anything about it.
  A deployment that records sessions without input on purpose sets
  `SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT=true`; such time is then accepted
  and can never be idle, injected or scripted.

Every signal carries its evidence in numbers: for `idle` the number of
stretches, the longest and the allowance; for `injected` the injected
events, of how many, in how many windows; for `scripted` the lowest
variation seen, the mean gap and the number of gaps; for `replayed` the
segments and what they are the same as; for `blocked_app` the
applications and the time in each; and so on. Up to 200 spans per signal
are kept for the timeline, the longest first (`spans_truncated` says
when there were more).

## Rule versions and threshold changes

`RULE_VERSION` in `rules.rs` is bumped with any change to what the
rules accept. The rule key also changes with any threshold. Every
session whose stored key differs is queued again (500 per minute) and
assessed under the new rules. Where the result differs, a new entry
records the difference under the new key; the old entries stay as they
were. So the ledger answers both "what does this session count for
now" and "what did it count for on a given day, and under which rules".

Nothing is paid twice by this: a total over a period is the sum of the
entries made in that period, and an entry made by a rule change carries
only the difference.

## Adjustments

`POST /v1/admin/ledger/sessions/{id}/adjustments` (admin token) adds or
takes away seconds by hand, with a name and a reason that are stored in
the entry. An adjustment is its own entry and its own number
(`adjusted_seconds`): it never alters what the rules found, and a later
assessment does not undo it. A session cannot be adjusted below zero
payable seconds, nor by more than 31 days at once, nor after it was
deleted. There is one admin token, so the name is a declared name, not
an authenticated identity.

## Totals over a period

`GET /v1/ledger/totals?from=&to=` sums the entries **created** in
`[from, to)`, at most 366 days. It is a statement of what the ledger
gained in that period, whenever the recording happened: a session
recorded in March whose last segments verified in April adds to both
months, and a correction made in May to a March session lands in May.
Summing consecutive periods therefore never counts anything twice and
never misses a later change.

The per-session and per-device routes show the standing now, and take
`from` and `to` as a filter on when sessions **started**. The two views
answer different questions and their numbers differ by design.

## Deleted sessions

Deleting a session (see [`docs/storage.md`](storage.md), "Deletion")
removes the recording and everything read from it. The ledger keeps the
session's numbers and all its entries, adds a `deletion` entry with
zero difference, drops the signals (their spans and evidence describe
the recording), and closes: no more assessments, no adjustments. A
deleted session's time stays in every total it was in.

## What a signal can and cannot show

A signal states what the server measured. It does not state why.

- `idle` shows that no input event arrived. It cannot tell reading,
  thinking, a call or a render that runs for ten minutes from an empty
  chair.
- `injected` shows that the operating system marked events as injected.
  Remote-desktop tools, accessibility software, macro keys, password
  managers and some input drivers inject events for honest reasons. A
  tool that injects below the operating system (a hardware device, a
  driver) is not marked and is not seen.
- `scripted` shows evenly spaced presses. A script that randomizes its
  timing passes; a person holding a rhythm for a minute (a metronome
  task, stepping through frames) can trip it.
- `replayed` shows identical bytes. Re-encoding the same picture gives
  different bytes and is not seen.
- `wall_clock` and `overlap` rest on the start time the client
  declares. They catch time that cannot have happened (it ends in the
  future, or the device was already recording); they do not prove that
  the declared time is true. A device whose clock is wrong can trip
  `wall_clock` honestly, which is what the allowance is for.
- `pointer_only` and `clock_anomalies` are hints for a person to look
  at. They change no number.

The thresholds are defaults, chosen to reject little that is honest.
They are not calibrated against labelled data: nobody has measured how
often each rule is wrong. Rejections are meant to be read by a person,
with the timeline next to them, and corrected by an adjustment where
the rule got it wrong.

## What is not measured

- **The picture.** The ledger does not look at video. A frozen, black
  or repeating picture, a recording of the wrong screen, or a video
  played back in front of the recorder are not detected. Only exact
  byte repeats are (`replayed`).
- **Whether the work was the work asked for.** Nothing here judges
  content, beyond the foreground application's name under the policy.
- **Redaction and privacy.** Whether something that should not have
  been recorded was recorded is not a ledger matter and is not checked.
- **Injected pointer movement.** Mouse moves carry no `injected` flag
  in the events format, so the injected rule sees buttons, wheel steps
  and keys only. Injected movement alone keeps a session from being
  idle; `pointer_only` is the hint for that.
- **Anything inside a window, more finely than the window.** Injected
  and scripted are decided per window and per whole segment.
- **Events files over 16 MiB** and events files that retention removed
  before the worker read them: their segments are `not_measured` and
  rejected, not guessed at.
- **Lost and failed segments** have no time in the ledger at all. They
  are neither rejected nor pending; the session view shows them.
- **Identity.** The ledger is kept per device. It does not know who sat
  at it.
- **The clock of the recorder.** Durations come from the verified
  video, so a segment cannot claim to be longer than it is. When it was
  recorded is the client's word.

## The fraud run

`scripts/fraud-run.sh` uploads synthetic sessions through the real API,
verifier and ledger worker and prints what each was accepted for. Each
session is five 60 s segments. It fails if a result differs from this
table:

| Session | Accepted | Rejected | Signals |
|---|---|---|---|
| honest: uneven typing and pointer movement | 300 s | 0 | none |
| idle padding: one minute of work, four of nothing | about 179 s | about 121 s `idle` | `idle` |
| injected input: every key carries the injected flag | 0 | 300 s `injected` | `injected` |
| scripted input: a press exactly every second, not flagged | 0 | 300 s `scripted` | `scripted` |
| replayed segments: another device uploads the honest video again with fresh input | 0 | 300 s `replayed` | `replayed` |
| overlapping sessions, the first | 300 s | 0 | none |
| overlapping sessions, the second, declared to start 120 s into the first | 122 s | 178 s `overlap` | `overlap` |

```
TEST_DATABASE_URL=postgres://user:password@localhost/postgres scripts/fraud-run.sh
```

These are the cases the rules were written for, so the run shows that
the rules do what this page says. It does not show how they fare
against anyone who has read this page.

## Settings

| Variable | Default | |
|---|---|---|
| `SEGCAP_LEDGER_WORKER` | `on` | `off`: this process does not assess. The routes still answer |
| `SEGCAP_LEDGER_ASSESS_INTERVAL_SECS` | 120 | a session that is still recording is assessed at most this often (0 to 86400) |
| `SEGCAP_LEDGER_IDLE_SECS` | 120 | allowed time without input (1 to 86400) |
| `SEGCAP_LEDGER_WINDOW_SECS` | 60 | window for the injected and scripted rules (5 to 3600) |
| `SEGCAP_LEDGER_INJECTED_MIN_EVENTS` | 5 | fewer injected events in a window are ignored |
| `SEGCAP_LEDGER_INJECTED_SHARE` | 0.5 | share of injected events that rejects a window (0 to 1) |
| `SEGCAP_LEDGER_SCRIPTED_MIN_GAPS` | 20 | fewer gaps between presses in a window are not judged (at least 2) |
| `SEGCAP_LEDGER_SCRIPTED_VARIATION` | 0.05 | variation below which a window is scripted (0 to 1) |
| `SEGCAP_LEDGER_POINTER_ONLY_SECS` | 600 | evidence only: time without a press (1 to 86400) |
| `SEGCAP_LEDGER_WALL_CLOCK_SLACK_SECS` | 120 | how far ahead of its upload a segment may end (0 to 86400) |
| `SEGCAP_LEDGER_OVERLAP_SLACK_SECS` | 2 | how much two sessions of a device may overlap (0 to 3600) |
| `SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT` | `false` | accept time for which no input was logged |

All instances of a deployment must run with the same values. Instances
with different thresholds have different rule keys, and each would
queue and reassess the sessions the other assessed.

## Metrics

Gauges read from the database on each scrape, counters per process.
Labels are closed sets.

| Metric | Type | Meaning |
|---|---|---|
| `segcap_ledger_seconds{disposition}` | gauge | standing totals: `accepted`, `adjusted`, `rejected`, `pending` |
| `segcap_ledger_sessions` | gauge | sessions with a ledger |
| `segcap_ledger_rejected_seconds{reason}` | gauge | rejected time by reason (the eleven above) |
| `segcap_ledger_signal_sessions{kind}` | gauge | sessions that show each signal (the thirteen above) |
| `segcap_ledger_queue_sessions` | gauge | sessions waiting to be assessed |
| `segcap_ledger_queue_oldest_seconds` | gauge | how long the one that is due longest has been due |
| `segcap_ledger_assessments_total{result}` | counter | assessments by result: `entry` (the ledger gained one) or `unchanged` |

A queue whose oldest session keeps ageing means no worker is running or
every visit fails; the server log says which.

## Limits

- **Tested against Postgres and a local S3-compatible store only**, like
  the rest of the server.
- **Assessment reads every final segment's facts of a session in one
  query** and holds the session's row lock while the rules run. Facts
  are small (at most 256 activity spans and 512 state changes per
  segment), and a session is capped at 100000 segments, but a very long
  session makes each assessment proportionally slower.
- **Facts are read 200 segments per visit.** A long session that
  arrives at once is caught up over several visits, a few seconds
  apart.
- **A replay is found by an index on the video hash**
  (migration 0009, built concurrently). The comparison is per segment
  file; a file that differs by one byte is a different file.
- **The policy lookup needs the configuration's audit trail.** A device
  whose policy was never set has none, and nothing is refused.
- **Pending is as of the last assessment.** A session nobody touched
  since shows the pending time it had then.
- **Device sums are computed on request** from the per-session rows;
  with very many sessions per device the device list gets slower.
  Totals over a period read the entries of that period by index.
- **The per-device view includes
  `sessions_started_before_enrollment`**: sessions that declare a start
  more than five minutes before the device was enrolled. It is a count
  for a person to look at; no rule uses it.
