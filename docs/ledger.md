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
   stretches with presses, the stretches with presses that are not
   injected, the gaps between presses (count, sum, sum of
   squares), lock and unlock, input logging paused and resumed, hooks
   blind and restored, focus changes with the application name, and
   counts of events that are outside their segment, out of order or
   unreadable. The facts are stored in `segment_facts`, keyed by the
   upload they were read from. A segment uploaded again gets new facts.
   The facts of one segment are bounded whatever its events file holds:
   see "How much one device can make the server hold".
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
leave the same entries. An assessment reads the session in one
snapshot without a lock, then takes the session's lock only to compare
and append a difference; if another assessment committed in between, it
reads again.

### How much one device can make the server hold

The events file is written by the recorder, so its content is whatever
the device sends. Three bounds keep one device from making an
assessment large:

- **Per segment.** The facts of a segment are at most 16 KiB as stored
  (the table refuses more than 32 KiB, whoever writes): at most 96
  activity stretches, 128 state changes, and 32 distinct application
  names of 2 KiB together, each name stored once. An events file with
  more state changes or more names than that is not measured in part:
  the whole segment is `not_measured` (`too_many_state_changes`),
  because a dropped unlock or application change would leave the state
  before it standing. When input is too scattered for 96 stretches
  (only a segment longer than 96 s can be), neighbouring stretches are
  joined and the widest gap that was bridged is kept with the facts. A
  segment whose stretches were joined across more than the idle
  allowance is `not_measured` (`input_too_scattered`): idle time could
  be hidden inside a stretch.
- **Per assessment.** The session's segments are read as one small row
  each (a few dozen bytes; a session holds at most 100000). Their facts
  are read 128 segments at a time, given to the rules and dropped, so
  at most about 4 MiB of facts are in memory at once however long the
  session is. The rules keep running sums and sets of time spans. Each
  set holds at most 65536 spans; the sets of whole segments hold at
  most one span per segment. Past its cap a set of rejected time merges
  neighbouring spans (it can only grow; `clock_anomalies` then
  carries `sets_too_fragmented_to_keep_exactly`), and the sets of
  activity drop their shortest
  stretches (they can only shrink). Either way the capped result never
  accepts more than the exact one would.
- **Per lock.** Nothing large is read while the session's row is
  locked, and the rules run off the async runtime.

`a_hostile_session_is_assessed_a_bounded_chunk_at_a_time`
(`server/tests/ledger.rs`) and
`a_hostile_session_of_the_largest_size_is_assessed_in_bounded_memory`
(`server/src/ledger/rules.rs`) hold these numbers.

## The rules

A stretch of time that two rules would reject is counted under the first
of them in this order. The order runs from what makes the recording
itself unusable to what is said about the input in it.

| # | Reason | Rejects | Threshold (default) |
|---|---|---|---|
| 1 | `replayed` | every segment whose video file has exactly the same bytes (SHA-256) as a verified segment uploaded earlier, in any session of any device | none |
| 2 | `clock_overlap` | time claimed twice inside one session: segments whose spans overlap on the session's clock count once | none |
| 3 | `wall_clock` | every segment that ends, by the session's declared start time, later than the moment the server received it | `SEGCAP_LEDGER_WALL_CLOCK_SLACK_SECS` (120) |
| 4 | `before_enrollment` | every segment that starts, by the session's declared start time, before the device was enrolled on this server | the same slack |
| 5 | `overlap` | wall-clock time that another session of the same device, registered earlier, already covers | `SEGCAP_LEDGER_OVERLAP_SLACK_SECS` (2) at each end |
| 6 | `not_measured` | every segment whose events file could not be read: larger than 16 MiB, removed by retention before it was read, missing from storage, or holding more state changes or application names than are kept | none |
| 7 | `locked` | time between a lock and the next unlock of the workstation (see "A stretch that is never closed") | none |
| 8 | `input_off` | time for which no input was logged: the session does not log input, the segment has no events file, logging was paused, or the hooks were blind | `SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT=true` accepts this time instead |
| 9 | `blocked_app` | time a refused application was in the foreground | the application policy, see below |
| 10 | `injected` | every segment in a window in which injected events are at least a share of all buttons, wheel steps and keys, unless the device is exempt (see "Exempting a device") | `SEGCAP_LEDGER_WINDOW_SECS` (60), `SEGCAP_LEDGER_INJECTED_MIN_EVENTS` (5), `SEGCAP_LEDGER_INJECTED_SHARE` (0.5) |
| 11 | `scripted` | every segment in a window in which the gaps between presses are nearly all the same: their coefficient of variation (standard deviation over mean) is below the limit | `SEGCAP_LEDGER_WINDOW_SECS` (60), `SEGCAP_LEDGER_SCRIPTED_MIN_GAPS` (20), `SEGCAP_LEDGER_SCRIPTED_VARIATION` (0.05) |
| 12 | `idle` | a stretch without any input, past the first part of it that is allowed | `SEGCAP_LEDGER_IDLE_SECS` (120) |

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
  stretch and are not idle themselves. Said outright: **one input
  event every two minutes is enough for full acceptance** under this
  rule. It rejects an empty chair, not a slow one, and anything that
  produces an event now and then (a person, or a device that nudges
  the pointer) passes it. `pointer_only` is the hint for the second.
- **A stretch that is never closed.** A lock, a pause of input logging
  or a blind stretch normally ends with its own event (unlock, logging
  resumed, hooks restored), and then it runs to that event whatever
  input was logged in between. If the closing event never arrives (the
  recorder crashed, the event was lost) the stretch would otherwise
  run to the end of the session and reject everything after it. So an
  open stretch ends at the first input known to be more than 2 s after
  it began, when no closing event follows: either the session ends, or
  another stretch of the same kind begins. Without any such input it
  runs to the end of the session. Input in the first 2 s does not
  count (a key on its way down as the screen locks). Only a person's
  input counts here: a key, a button or a wheel step without the
  `injected` flag. Injected input is what a tool that wanted the
  stretch over would send, so it never ends one, and mouse moves,
  which carry no flag at all, do not either. (Facts stored before this
  was kept apart, version 1, whose events file is gone: where they hold
  no injected event their input counts as before; where they hold any,
  none of it ends a stretch.) Because stretches
  of input are stored as spans, "the first input known" can be up to
  the merge distance late, which errs towards rejecting. The signal
  counts these in `stretches_ended_by_input`.
- **Before enrollment and in the future.** A device cannot have
  recorded before it was enrolled here: segments that start more than
  the slack before the enrollment are rejected (`before_enrollment`).
  A session whose declared start is more than 24 h in the future is
  not registered at all (`400`); one that starts sooner in the future
  is registered and its segments fall under `wall_clock`.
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
applications (the 32 with the most time) and the time in each; and so
on. Up to 200 spans per signal
are kept for the timeline, the longest first (`spans_truncated` says
when there were more).

## Rule versions and threshold changes

`RULE_VERSION` in `rules.rs` is bumped with any change to what the
rules accept. The rule key also changes with any threshold. Every
session whose stored key differs is queued again and assessed under the
new rules. A catch-up walk does the queueing: once a minute one
instance looks at the next 500 sessions by id (a read by primary key,
its place kept in one row shared by all instances) and queues those
whose key differs or that have no ledger yet. It queues nothing while
2000 sessions or more are waiting, and reads nothing once it has
reached the end, until the rules change again. A million sessions are
walked in about a day and a half; the ledger is correct for every
session the walk has not reached, under the rules it was assessed
with. Where the result differs, a new entry
records the difference under the new key; the old entries stay as they
were. So the ledger answers both "what does this session count for
now" and "what did it count for on a given day, and under which rules".

Nothing is paid twice by this: a total over a period is the sum of the
entries made in that period, and an entry made by a rule change carries
only the difference.

`FACTS_VERSION` in `facts.rs` is bumped when the facts read from an
events file change. Facts of an older version are read again from the
events file. Where the file is gone (retention removed it, or it is
missing) the old facts stay as they are and are only marked as looked
at: time that was measured once is not turned into `not_measured` by
an upgrade.

### Exempting a device

Some devices inject input for honest reasons that are known in advance
(an accessibility tool, a remote-control setup). An administrator can
set `injected_input_exempt: true` in that device's own remote
configuration document (`PUT /v1/admin/config/devices/{id}`, with a
name and a reason, in the audit trail like every change; the default
document refuses the field). The injected rule then rejects nothing
for that device. The `injected` signal is still computed and shown,
with `rejects: false` and `evidence.exempt: true`, and entries made
under the exemption carry `+injected_exempt` at the end of their rule
key. Setting or removing the exemption queues the device's sessions,
so it applies to time already assessed too, as new entries.

## Adjustments

`POST /v1/admin/ledger/sessions/{id}/adjustments` (admin token) adds or
takes away seconds by hand, with a name and a reason that are stored in
the entry. An adjustment is its own entry and its own number
(`adjusted_seconds`): it never alters what the rules found, and a later
assessment does not undo it. A session cannot be adjusted by more than
31 days at once, nor after it was deleted, unless its final assessment
missed time (see "Deleted sessions"). There is one admin token, so
the name is a declared name, not an authenticated identity.

Every adjustment carries an `idempotency_key` chosen by the caller,
unique per session. Sending the same request again (after a timeout, a
lost answer, a double click) returns the first entry with
`replayed: true` and adds nothing. The same key with a different
amount, name or reason is refused with `409`.

**Below zero.** An adjustment that would take the session below zero
payable seconds is refused. That bound holds at the time of the
adjustment only. A later assessment can accept less than was accepted
then (a replay found afterwards, stricter rules, an exemption
withdrawn), and the adjustment stays, so a session can end up with a
negative payable time. Nothing hides that: `payable_seconds` is
negative, `GET /v1/ledger/sessions?below_zero=true` lists such
sessions, the per-device view counts them (`sessions_below_zero`), and
`segcap_ledger_sessions_below_zero` is their number. A person puts it
right with an adjustment in the other direction; while a session is
below zero, only adjustments that raise it are accepted.

## Totals over a period

Entries are numbered and timed **in commit order**. An entry gets its
`id` and `created_at` at the moment it is appended, under a lock that
the appending transaction holds until it commits, so appends are one
at a time: no entry ever becomes visible with a lower id or an earlier
time than one that was visible before it. (The time is not the start of
the transaction that wrote it. An assessment that takes seconds to
commit would otherwise put an entry into a period that was already
summed.)

Two ways to ask, and both count every entry exactly once:

- **By entry.** `GET /v1/ledger/totals?after_entry=<id>` sums the
  entries with a higher id and answers with `through_entry`, the
  newest entry it counted. The next request passes that as
  `after_entry`. This needs no clock and no waiting, and is the way to
  keep a running total or to feed another system.
  `GET /v1/ledger/entries?after=<id>` lists the entries themselves in
  the same order.
- **By time.** `GET /v1/ledger/totals?from=&to=` sums the entries
  created in `[from, to)`, at most 366 days. `to` must be at least 5 s
  in the past, and the request waits for any append that is still
  being committed, so the answer for a period is final: asked again
  later, it is the same. A period that ends "now" is refused; ask by
  entry instead.

Either is a statement of what the ledger gained, whenever the recording
happened: a session recorded in March whose last segments verified in
April adds to both months, and a correction made in May to a March
session lands in May. Summing consecutive periods, or chaining
`through_entry` into `after_entry`, therefore never counts anything
twice and never misses a later change.
`totals_for_a_period_wait_for_an_entry_that_is_still_being_committed`
and `totals_by_entry_chain_without_gaps_and_the_feed_lists_every_entry_once`
(`server/tests/ledger.rs`) hold this.

The price is that appends to the ledger are serialized across the
deployment: one at a time, each for the length of one small insert and
a commit.

A read never makes them wait for long. A totals request for a period
takes the append lock (shared) in a transaction of its own that does
two backward probes of the index on `(created_at, id)`, each reading
one entry, and commits, each statement bounded to 2 s, after a
wait for the lock of at most 5 s. It then sums the entries up to the
id it found, in another transaction that holds no such lock, bounded
to 30 s. Entries up to an id that was committed never change, so the
sums need no lock. A request that runs out of time is answered `503`
with `Retry-After`
(`a_totals_read_that_cannot_get_the_append_lock_gives_up_and_holds_nothing_up`).

The per-session and per-device routes show the standing now, and take
`from` and `to` as a filter on when sessions **started**. The two views
answer different questions and their numbers differ by design.

## Deleted sessions

Deleting a session (see [`docs/storage.md`](storage.md), "Deletion")
removes the recording and everything read from it. Before the rows go,
the session is assessed one last time, so whatever was final and not
yet assessed is on the ledger. The ledger keeps the session's numbers
and all its entries, adds a `deletion` entry with zero difference,
drops the signals (their spans and evidence describe the recording),
and closes: no more assessments, and no adjustments either unless the
last assessment missed something (below). A deleted session's time
stays in every total it was in.

What the last assessment cannot count is said, not hidden: time that
was uploaded but not final (not verified yet, or behind a gap) was
never assessed and goes with the recording. The dry run shows it as
`found.not_final_seconds`, and the `deletion` entry records it in
`detail` together with `final_assessment`:

| `final_assessment` | Meaning |
|---|---|
| `done` | everything that was final is on the ledger |
| `failed` | the assessment failed (a configuration document it cannot read, the database); the deletion went ahead without it. An assessment that only gave up waiting for a lock, ran out of time or was cancelled is tried again with its step instead, and is recorded as `failed` only after 120 such tries in a row |
| `incomplete` | it ran three times and each time more of the session had become final (the device was still uploading); `final_segments_not_assessed` says how many final segments it did not get to |
| `not_run` | the rows were removed without a final assessment (only a direct call of the row deletion does this) |

Deletion entries written before `incomplete` existed carry `not_run`
in that case too: an older `not_run` entry may mean that the
assessment ran three times and could not catch up. Its
`final_segments_not_assessed` tells the two apart only where it is
above 0. Deletion entries from the first builds with deletions carry
neither field: no final assessment was run then, and such an entry
counts as `not_run`
(`a_deletion_entry_without_an_outcome_counts_as_not_run`). A deleted
session with no deletion entry at all (not expected: every deletion
writes one) refuses adjustments.

When it is anything but `done`, final time may be missing from the
ledger, and the recording that could show it is gone. Such a session
still takes adjustments: an administrator who knows the time from
elsewhere puts it right by hand. Each such adjustment carries
`detail.after_deletion: true` and the `final_assessment` that allowed
it. A deleted session whose final assessment was `done` refuses
adjustments with `409` and says why
(`a_session_whose_final_assessment_failed_can_still_be_adjusted`).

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
- `wall_clock`, `before_enrollment` and `overlap` rest on the start
  time the client declares. They catch time that cannot have happened
  (it ends in the future, it is from before the device existed here,
  or the device was already recording); they do not prove that the
  declared time is true. A device whose clock is wrong can trip
  `wall_clock` honestly, which is what the allowance is for.
- `pointer_only` and `clock_anomalies` are hints for a person to look
  at. They change no number.

The thresholds are defaults, chosen to reject little that is honest.
They are not calibrated against labelled data: nobody has measured how
often each rule is wrong. Rejections are meant to be read by a person,
with the timeline next to them, and corrected by an adjustment where
the rule got it wrong.

## What is not measured

- **Whether the input record is true.** The events file is written by
  the recorder on the device. Every rule about input (`idle`,
  `injected`, `scripted`, `locked`, `input_off`, `blocked_app`,
  `pointer_only`) reads what that file says, so these rules bind an
  unmodified recorder only. A modified client can write any events it
  likes: plausible typing, no lock, another application's name. The
  server cannot tell, and nothing on this page should be read as if it
  could. What a modified client cannot fake this way is narrower: the
  bytes of the video (`replayed`), when the server received a segment
  (`wall_clock`), when the device was enrolled (`before_enrollment`),
  and what the same device already uploaded (`overlap`,
  `clock_overlap`).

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
  idle; `pointer_only` is the hint for that. It does not end a lock, a
  pause or a blind stretch, though: only presses without the flag do.
  A person who comes back to an unclosed lock and only moves the mouse
  keeps the stretch open until the first key or click.
- **Anything inside a window, more finely than the window.** Injected
  and scripted are decided per window and per whole segment.
- **Events files over 16 MiB** and events files that retention removed
  before the worker read them: their segments are `not_measured` and
  rejected, not guessed at.
- **Lost and failed segments** have no time in the ledger at all. They
  are neither rejected nor pending; the session view shows them.
- **Identity.** The ledger is kept per device. It does not know who sat
  at it.
- **The clock of the recorder.** A segment's duration is the one the
  verifier read from the video's own timestamps, so it is not a number
  the client states beside the file. But the client wrote those
  timestamps too: a modified client can encode a file whose timestamps
  span more time than passed. The bounds that do hold are from outside
  the file: a segment may not end after the server received it, start
  before the device was enrolled, or cover time the device already
  claimed. Within those bounds, when and for how long something was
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

Counters are per process. The standing totals are gauges read from the
database at most once a minute per process, whatever the scrape
interval, like the storage totals: a scrape in between shows the last
reading. The two queue gauges are read on every scrape; they are a
bounded count and one index lookup. Labels are closed sets.

| Metric | Type | Meaning |
|---|---|---|
| `segcap_ledger_seconds{disposition}` | gauge | standing totals: `accepted`, `adjusted`, `rejected`, `pending` |
| `segcap_ledger_sessions` | gauge | sessions with a ledger |
| `segcap_ledger_sessions_below_zero` | gauge | sessions whose adjustments outweigh their accepted time (see "Adjustments") |
| `segcap_ledger_rejected_seconds{reason}` | gauge | rejected time by reason (the twelve above) |
| `segcap_ledger_signal_sessions{kind}` | gauge | sessions that show each signal (the fourteen above) |
| `segcap_ledger_queue_sessions` | gauge | sessions waiting to be assessed |
| `segcap_ledger_queue_oldest_seconds` | gauge | how long the one that is due longest has been due |
| `segcap_ledger_assessments_total{result}` | counter | assessments by result: `entry` (the ledger gained one) or `unchanged` |

A queue whose oldest session keeps ageing means no worker is running or
every visit fails; the server log says which.

## Limits

- **Tested against Postgres and a local S3-compatible store only**, like
  the rest of the server.
- **Every assessment reads the whole session again.** Memory is
  bounded (see "How much one device can make the server hold"), time is
  not: an assessment of a session of 100000 segments reads 100000 small
  rows and their facts in 782 chunks, each time. While a session is
  recording that happens at most every
  `SEGCAP_LEDGER_ASSESS_INTERVAL_SECS`. An incremental assessment that
  keeps the rules' state between visits would avoid it and is not
  built.
- **Appends to the ledger are one at a time** across the deployment
  (see "Totals over a period").
- **Two instances with different thresholds** make the catch-up walk
  start over each time the other has run it, and each reassesses what
  the other assessed. Run all instances with the same values.
- **Facts are computed 200 segments per visit.** A long session that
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
