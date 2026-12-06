import assert from "node:assert/strict";
import { test } from "node:test";
import { firstView, leaveEnrollment } from "./start.ts";
import type { RecorderState } from "./types.ts";

const STATES: RecorderState[] = ["idle", "starting", "recording", "stopping", "resuming"];

test("a device that is not enrolled starts on enrollment while nothing records", () => {
  assert.equal(firstView({ enrolled: false, local_only: false, restart_required: null, state: "idle" }, null), "enroll");
  assert.equal(firstView({ enrolled: false, local_only: false, restart_required: null, state: "idle" }, "settings"), "enroll");
});

test("a device whose user chose to record without a server does not start on enrollment again", () => {
  // The choice is stored with the settings, so it is still there after an
  // update or a reinstall over the old version.
  assert.equal(firstView({ enrolled: false, local_only: true, restart_required: null, state: "idle" }, null), "recorder");
  assert.equal(firstView({ enrolled: false, local_only: true, restart_required: null, state: "idle" }, "settings"), "settings");
  assert.equal(firstView({ enrolled: false, local_only: false, restart_required: null, state: "idle" }, null), "enroll");
});

test("a window opened during a recording shows the recording, enrolled or not", () => {
  for (const state of STATES.filter((s) => s !== "idle")) {
    assert.equal(firstView({ enrolled: false, local_only: false, restart_required: null, state }, null), "recorder", state);
    assert.equal(firstView({ enrolled: true, local_only: false, restart_required: null, state }, null), "recorder", state);
  }
});

test("an enrolled device, or one waiting for a restart, opens where asked", () => {
  assert.equal(firstView({ enrolled: true, local_only: false, restart_required: null, state: "idle" }, null), "recorder");
  assert.equal(firstView({ enrolled: true, local_only: false, restart_required: null, state: "idle" }, "sessions"), "sessions");
  assert.equal(firstView({ enrolled: false, local_only: false, restart_required: "Restart segcap.", state: "idle" }, null), "recorder");
});

test("a window left on enrollment by itself follows a recording that starts", () => {
  for (const state of STATES.filter((s) => s !== "idle")) {
    assert.ok(leaveEnrollment("enroll", { enrolled: false, state }, false), state);
  }
  assert.ok(!leaveEnrollment("enroll", { enrolled: false, state: "idle" }, false));
});

test("enrollment the user opened, other views and enrolled devices stay put", () => {
  for (const state of STATES) {
    assert.ok(!leaveEnrollment("enroll", { enrolled: false, state }, true), state);
    assert.ok(!leaveEnrollment("enroll", { enrolled: true, state }, false), state);
    for (const view of ["recorder", "settings", "sessions"] as const) {
      assert.ok(!leaveEnrollment(view, { enrolled: false, state }, false), `${view} ${state}`);
    }
  }
});
