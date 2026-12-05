import assert from "node:assert/strict";
import { test } from "node:test";
import { isBusy, transportCommand, transportNotice } from "./transport.ts";
import type { RecorderState } from "./types.ts";

const STATES: RecorderState[] = ["idle", "starting", "recording", "stopping", "resuming"];

test("a start is only ever sent from idle", () => {
  for (const state of STATES) {
    assert.equal(transportCommand(state) === "start_recording", state === "idle", state);
  }
});

test("a stop is sent wherever there is a recording to end", () => {
  assert.equal(transportCommand("recording"), "stop_recording");
  // A pending restart is cancelled.
  assert.equal(transportCommand("resuming"), "stop_recording");
  // The recorder may be saving an interrupted recording before it restarts.
  assert.equal(transportCommand("stopping"), "stop_recording");
  assert.equal(transportCommand("starting"), null);
});

test("a busy answer is told from a failure", () => {
  assert.ok(isBusy({ code: "busy", message: "The recording is already being saved." }));
  assert.ok(!isBusy({ code: "internal", message: "The recording ended with an error." }));
  assert.ok(!isBusy(new Error("busy")));
  assert.ok(!isBusy(null));
});

test("the notice says what happened, not what the button read", () => {
  assert.equal(transportNotice("idle", "recording", true), "Recording started.");
  assert.match(transportNotice("recording", "idle", true), /^Recording stopped\. Remaining segments keep uploading/);
  assert.match(transportNotice("recording", "idle", false), /stay on this PC/);
  assert.match(transportNotice("resuming", "idle", true), /will not restart/);
  // A stop sent while the recording is being saved has not stopped anything yet.
  for (const before of ["recording", "stopping", "resuming"] as const) {
    const said = transportNotice(before, "stopping", true);
    assert.match(said, /will not restart/, before);
    assert.doesNotMatch(said, /Recording stopped/, before);
  }
  // Once saved, it is a stopped recording like any other.
  assert.match(transportNotice("stopping", "idle", true), /^Recording stopped/);
});
