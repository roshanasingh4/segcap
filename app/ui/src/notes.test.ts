import assert from "node:assert/strict";
import { test } from "node:test";
import { mbitText, mbitToKbps, meteredCapNote, resumingLine, selfCaptureNote, uploadsNote } from "./notes.ts";
import type { StorageStatus, UploadsStatus } from "./types.ts";

const storage: StorageStatus = { free_bytes: null, min_free_bytes: 5 * 2 ** 30, backlog_quota_bytes: null, blocked: null, message: null };
const uploads: UploadsStatus = { waiting: null, message: null, needs_enrollment: false, refused_sessions: 0, paused: false, limit_bytes_per_sec: 0, metered: false, on_battery: false };

test("a hold by the disk is said in the engine's words", () => {
  const held = resumingLine({ resuming: "Waiting for free disk space", storage: { ...storage, blocked: "disk_low", message: "3 GB free, 5 GB needed." } });
  assert.equal(held, "3 GB free, 5 GB needed. Press Stop to leave it stopped.");
  const sleep = resumingLine({ resuming: "Resuming after sleep", storage });
  assert.match(sleep, /^Resuming after sleep\. Everything recorded so far is saved/);
  assert.match(resumingLine({ resuming: null, storage }), /^Restarting the recording\./);
});

test("enrolling again is offered when the server refuses the device, and only then", () => {
  assert.equal(uploadsNote({ enrolled: true, uploads }), null);
  const refused = uploadsNote({ enrolled: true, uploads: { ...uploads, waiting: "needs_enrollment", needs_enrollment: true, message: "This device needs to be enrolled again." } });
  assert.deepEqual(refused, { text: "This device needs to be enrolled again.", enroll: true });
  // A token that is missing leaves the device not enrolled; the button is still offered.
  assert.equal(uploadsNote({ enrolled: false, uploads: { ...uploads, needs_enrollment: true } })?.enroll, true);
  assert.equal(uploadsNote({ enrolled: false, uploads }), null);
});

test("refused sessions are counted in plain words", () => {
  assert.match(uploadsNote({ enrolled: true, uploads: { ...uploads, refused_sessions: 1 } })?.text ?? "", /^The server refuses 1 session for this device/);
  assert.match(uploadsNote({ enrolled: true, uploads: { ...uploads, refused_sessions: 3 } })?.text ?? "", /refuses 3 sessions/);
});

test("a wait for power or an unmetered connection is said in the engine's words", () => {
  const waiting = uploadsNote({ enrolled: true, uploads: { ...uploads, waiting: "battery", on_battery: true, message: "Uploads wait for mains power." } });
  assert.deepEqual(waiting, { text: "Uploads wait for mains power.", enroll: false });
  // Enrolling again comes before a pause: nothing else moves until then.
  const both = uploadsNote({ enrolled: true, uploads: { ...uploads, waiting: "needs_enrollment", needs_enrollment: true, paused: true, message: "Enroll again." } });
  assert.equal(both?.enroll, true);
});

test("the metered limit is said only while it is what slows uploads", () => {
  const metered = { ...uploads, metered: true, limit_bytes_per_sec: 125_000 };
  assert.equal(meteredCapNote({ enrolled: true, uploads: metered }), "Metered connection: uploads are limited to 1 Mbit/s.");
  assert.equal(meteredCapNote({ enrolled: true, uploads: { ...metered, limit_bytes_per_sec: 0 } }), null);
  assert.equal(meteredCapNote({ enrolled: true, uploads: { ...metered, metered: false } }), null);
  assert.equal(meteredCapNote({ enrolled: true, uploads: { ...metered, waiting: "paused", message: "Paused." } }), null);
  assert.equal(meteredCapNote({ enrolled: false, uploads: metered }), null);
});

test("limits are typed in Mbit/s and kept in kbit/s", () => {
  assert.equal(mbitToKbps("0"), 0);
  assert.equal(mbitToKbps(" 1.5 "), 1500);
  assert.equal(mbitToKbps("0,064"), 64);
  assert.equal(mbitToKbps("20"), 20_000);
  for (const bad of ["", "abc", "-1", "1.2345", "1e3", "."]) assert.equal(mbitToKbps(bad), null, bad);
  assert.equal(mbitText(1500), "1.5");
  assert.equal(mbitText(0), "0");
  assert.equal(mbitText(64), "0.064");
  assert.equal(mbitToKbps(mbitText(2750)), 2750);
});

test("the window is only mentioned when it can be recorded", () => {
  assert.equal(selfCaptureNote({ self_capture: "excluded" }), null);
  assert.equal(selfCaptureNote({ self_capture: "unsupported" }), null);
  assert.match(selfCaptureNote({ self_capture: "visible" }) ?? "", /this version of Windows cannot leave it out/);
  assert.match(selfCaptureNote({ self_capture: "failed" }) ?? "", /did not accept/);
});
