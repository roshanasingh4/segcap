import { h, replace } from "../dom";
import { bytes, plural, rate, timecode } from "../format";
import type { App, View } from "../main";
import { meteredCapNote, resumingLine, selfCaptureNote, uploadsNote } from "../notes";
import { isBusy, transportCommand, transportNotice } from "../transport";
import { inputLoggingLine } from "../redaction";
import type { RedactionReason, SegmentState, Status } from "../types";

const TILE_LABEL: Record<SegmentState, string> = {
  recording: "Recording",
  sealed: "Waiting to upload",
  uploading: "Uploading",
  uploaded: "Uploaded, verifying",
  verified: "Verified",
  lost: "Lost",
};

/** A sealed segment only waits to upload when something will upload it. */
function tileLabel(state: SegmentState, uploading: boolean): string {
  return state === "sealed" && !uploading ? "Saved on this PC" : TILE_LABEL[state];
}

/** What is being left out right now, and why, in one line. */
const REDACTING: Record<RedactionReason, string> = {
  blocked_app: "Not recording this window: the program is on your never-recorded list. Video is black, audio is silent, input is not saved.",
  not_allowed_app: "Not recording this window: the program is not on your list of programs to record. Video is black, audio is silent, input is not saved.",
  secure_desktop: "Not recording: the PC is locked or a Windows security prompt is open.",
  unknown_app: "Not recording this window: segcap cannot tell which program it belongs to.",
  password_field: "Leaving out keys: a password field has the focus.",
  unknown_focus: "Leaving out keys: segcap cannot tell whether this is a password field.",
  other: "Part of the recording is being left out.",
};

const METER_CELLS = 24;
/** Percent per meter cell: 24 cells span 0 to 24 %, enough for a recorder. */
const METER_STEP = 1;

function meter(label: string) {
  const cells = h("span", { class: "meter", "aria-hidden": "true" });
  for (let i = 0; i < METER_CELLS; i++) cells.append(h("span"));
  const value = h("span", { class: "meter-value num" });
  const row = h("div", { class: "meter-row", role: "meter", "aria-label": `${label} overhead`, "aria-valuemin": "0", "aria-valuemax": "100" }, h("span", { class: "lbl" }, label), cells, value);
  const peaks: { t: number; v: number }[] = [];
  return {
    row,
    set(pct: number | null) {
      // Not measured: no row, rather than a meter stuck at zero.
      row.hidden = pct === null;
      if (pct === null) return;
      const now = performance.now();
      peaks.push({ t: now, v: pct });
      while (peaks.length && now - peaks[0].t > 3000) peaks.shift();
      const hold = Math.max(...peaks.map((p) => p.v));
      const lit = Math.min(METER_CELLS, Math.round(pct / METER_STEP));
      const holdCell = Math.min(METER_CELLS, Math.round(hold / METER_STEP)) - 1;
      cells.childNodes.forEach((c, i) => {
        const el = c as HTMLElement;
        el.className = i < lit ? (i >= 18 ? "on hot" : "on") : i === holdCell ? "hold" : "";
      });
      value.textContent = `${pct.toFixed(1)} %`;
      row.setAttribute("aria-valuenow", pct.toFixed(1));
    },
  };
}

export function recorderView(app: App): View {
  /* Recovery banner */
  const banner = h("section", { class: "banner", hidden: true, "aria-label": "Crash recovery" });

  /* Transport */
  const recLabel = h("span", { class: "rec-label" }, "Record");
  // The visible label flips between Record and Stop, so no aria-pressed.
  const recKey = h("button", { class: "rec-key", type: "button" }, h("span", { class: "rec-lamp", "aria-hidden": "true" }), recLabel);
  const tc = h("div", { class: "tc big", "aria-hidden": "true" }, "00:00:00:00");
  const tcLive = h("span", { class: "visually-hidden", role: "timer", "aria-live": "off" });
  const sub = h("p", { class: "sub" });
  // What the running session wants known that is not an error.
  const notes = h("p", { class: "priv-warn", hidden: true });
  // What is being left out of the recording right now.
  const redacting = h("p", { class: "priv-warn redacting", role: "status", hidden: true });
  // Said only when this window can end up in the recording.
  const selfNote = h("p", { class: "priv-warn", hidden: true });
  const transport = h("section", { class: "unit transport", "aria-label": "Recording" }, recKey, h("div", { class: "readout" }, tc, tcLive, sub, redacting, notes, selfNote));

  /* Overhead */
  const cpu = meter("CPU");
  const gpu = meter("GPU");
  const encoderName = h("span", { class: "enc-name" });
  const encoderBadge = h("span", { class: "badge" });
  const overhead = h(
    "section",
    { class: "unit", "aria-label": "Overhead" },
    h("h2", { class: "unit-title" }, "Overhead"),
    cpu.row,
    gpu.row,
    h("div", { class: "enc" }, h("span", { class: "lbl" }, "Encoder"), h("span", { class: "enc-value" }, encoderName, " ", encoderBadge)),
  );

  /* Segments */
  const strip = h("ol", { class: "strip", "aria-label": "Last 12 segments" });
  const segTitle = h("span", { class: "unit-aside num" });
  const backlogLabel = h("dt", null, "Backlog");
  const backlog = h("span", { class: "num" });
  const upRate = h("span", { class: "num" });
  const upError = h("p", { class: "priv-warn", hidden: true });
  // Why uploads wait, when it is something the user can act on. The link
  // is made once and only shown or hidden: a status arrives twice a
  // second, and a link made again with each one would lose the keyboard
  // focus as soon as it had it.
  const upNoteText = h("span");
  const enrollAgain = h("button", { class: "link", type: "button", hidden: true, onclick: () => app.go("enroll") }, "Enroll again");
  const upNote = h("p", { class: "priv-warn", hidden: true }, upNoteText, enrollAgain);
  // Uploads can be paused without touching the recording.
  const upPause = h("button", { class: "link", type: "button" });
  const upCap = h("span");
  const upControl = h("p", { class: "help", hidden: true }, upCap, upPause);
  // Busy is said with aria-disabled, not `disabled`: a disabled button
  // drops the keyboard focus, and it is not given back when the button
  // is enabled again.
  let pausing = false;
  upPause.addEventListener("click", async () => {
    if (pausing) return;
    pausing = true;
    upPause.setAttribute("aria-disabled", "true");
    try {
      app.status = await app.backend.invoke("set_uploads_paused", { paused: !app.status.uploads.paused });
      update(app.status);
    } catch (e) {
      app.fail(e);
    } finally {
      pausing = false;
      upPause.removeAttribute("aria-disabled");
    }
  });
  // Segments whose files are not where they were sealed. Each row shows
  // only while there is something to say.
  const fileRow = (label: string) => {
    const dt = h("dt", { hidden: true }, label);
    const figure = h("span", { class: "num" });
    const rest = h("span");
    const dd = h("dd", { hidden: true }, figure, rest);
    return {
      dt,
      dd,
      // The count is a figure like the backlog's; the sentence after it
      // is prose.
      set(count: number, text: string) {
        dt.hidden = dd.hidden = !count;
        figure.textContent = count ? String(count) : "";
        rest.textContent = count ? ` ${text}` : "";
      },
    };
  };
  const waiting = fileRow("Missing");
  const noEvents = fileRow("No events");
  const keptFiles = fileRow("Kept");
  const segments = h(
    "section",
    { class: "unit", "aria-label": "Segments" },
    h("div", { class: "unit-head" }, h("h2", { class: "unit-title" }, "Segments"), segTitle),
    strip,
    h("dl", { class: "pairs" }, backlogLabel, h("dd", null, backlog, upRate), waiting.dt, waiting.dd, noEvents.dt, noEvents.dd, keptFiles.dt, keptFiles.dd),
    upNote,
    upError,
    upControl,
  );

  /* Input logging */
  const privState = h("p", { class: "priv-state" });
  const pauseKey = h("button", { class: "key wide pause", type: "button", "aria-pressed": "false" });
  // Made once, like the link under the uploads.
  const hotkeyWarnText = h("span");
  const hotkeyWarn = h("p", { class: "priv-warn", hidden: true }, hotkeyWarnText, h("button", { class: "link", type: "button", onclick: () => app.go("settings") }, "Choose another in Settings"));
  const pauseLabel = h("span");
  const pauseKbd = h("kbd", { hidden: true });
  pauseKey.append(pauseLabel, pauseKbd);
  const privacy = h(
    "section",
    { class: "unit privacy", "aria-label": "Input logging" },
    h("h2", { class: "unit-title" }, "Input logging"),
    privState,
    h("p", { class: "priv-line" }, "Logs key codes, mouse activity and the focused window with the video. Pausing stops all of it: keys, mouse, focus and window titles. Video keeps recording."),
    pauseKey,
    hotkeyWarn,
  );

  /* Footer */
  const footer = h(
    "nav",
    { class: "foot", "aria-label": "More" },
    h("button", { class: "key quiet", type: "button", onclick: () => app.go("sessions") }, "Recent sessions"),
    h("button", { class: "key quiet", type: "button", onclick: () => app.backend.invoke("open_dashboard", { sessionId: app.status.session_id }).catch(app.fail) }, "Open dashboard"),
  );

  const el = h("div", { class: "recorder" }, banner, transport, overhead, segments, privacy, footer);

  let busy = false;
  recKey.addEventListener("click", async () => {
    if (busy) return;
    busy = true;
    // Not `disabled`: that would take the keyboard focus off the key.
    recKey.setAttribute("aria-disabled", "true");
    // A stop wins in every state with a recording to end, also while one
    // is being saved; a start is only sent from idle (see transport.ts).
    const before = app.status.state;
    const command = transportCommand(before);
    try {
      if (!command) return;
      app.status = await app.backend.invoke(command);
      app.say(transportNotice(before, app.status.state, app.status.enrolled));
      update(app.status);
    } catch (e) {
      // The recording was already being saved because it was stopped:
      // that is what was asked for.
      if (command === "stop_recording" && before === "stopping" && isBusy(e)) await app.refresh();
      else app.fail(e);
    } finally {
      busy = false;
      recKey.removeAttribute("aria-disabled");
    }
  });

  pauseKey.addEventListener("click", async () => {
    try {
      app.status = await app.backend.invoke("set_input_logging", { enabled: !app.status.input_logging });
      update(app.status);
    } catch (e) {
      app.fail(e);
    }
  });

  let hotkey = "Ctrl+Shift+F9";
  void app.backend.invoke("get_settings").then((s) => {
    hotkey = s.pause_hotkey;
    update(app.status);
  });

  /* Timecode runs locally between 500 ms status pushes, only while recording. */
  let base = { elapsed: 0, at: performance.now(), recording: false, fps: 30 };
  let raf = 0;
  const reduce = matchMedia("(prefers-reduced-motion: reduce)");
  let lastPaint = 0;
  const frame = (now: number) => {
    raf = requestAnimationFrame(frame);
    if (reduce.matches && now - lastPaint < 500) return;
    lastPaint = now;
    tc.textContent = timecode(base.elapsed + (now - base.at) * 10_000, base.fps);
  };
  const clock = (recording: boolean) => {
    if (recording && !raf) raf = requestAnimationFrame(frame);
    if (!recording) {
      cancelAnimationFrame(raf);
      raf = 0;
      tc.textContent = timecode(base.elapsed, base.fps);
    }
  };

  let lastAnnounced = -1;

  const renderBanner = (s: Status) => {
    const r = s.recovery;
    banner.hidden = !r;
    if (!r) return;
    const parts = [`${plural(r.kept_segments, "segment")} kept`];
    if (r.missing_segments) parts.push(`${plural(r.missing_segments, "file")} not found`);
    if (r.unreachable_segments) parts.push(`${plural(r.unreachable_segments, "segment")} on storage that is not connected`);
    const notes = [
      r.missing_segments ? " A segment whose file is not found is uploaded if the file returns. If it stays away, the segment is given up as lost." : "",
      r.unreachable_segments ? " Segments on storage that is not connected are uploaded when it is back." : "",
    ].join("");
    if (r.repaired_segments) parts.push(`${plural(r.repaired_segments, "partial segment")} repaired`);
    if (r.lost_segments) parts.push(`${plural(r.lost_segments, "segment")} lost`);
    replace(
      banner,
      h("p", null, `Recovered after an unexpected shutdown: ${parts.join(", ")}.${notes}`),
      h(
        "div",
        { class: "banner-actions" },
        h("button", { class: "key quiet", type: "button", onclick: () => app.backend.invoke("open_dashboard", { sessionId: r.session_id }).catch(app.fail) }, "Review in dashboard"),
        h(
          "button",
          {
            class: "key quiet",
            type: "button",
            onclick: async () => {
              await app.backend.invoke("dismiss_recovery");
              await app.refresh();
            },
          },
          "Dismiss",
        ),
      ),
    );
  };

  const update = (s: Status) => {
    const recording = s.state === "recording";
    const resuming = s.state === "resuming";
    base = { elapsed: s.elapsed_hns, at: performance.now(), recording, fps: s.fps };
    clock(recording);
    const secs = Math.floor(s.elapsed_hns / 10_000_000);
    if (recording && secs % 60 === 0 && secs !== lastAnnounced) {
      lastAnnounced = secs;
      tcLive.textContent = timecode(s.elapsed_hns, s.fps).slice(0, 8);
    }

    if (!banner.hidden !== !!s.recovery || (s.recovery && !banner.childElementCount)) renderBanner(s);

    transport.classList.toggle("on-air", recording);
    // The accessible name always contains the visible label.
    recLabel.textContent = recording || resuming ? "Stop" : s.state === "starting" ? "Starting" : s.state === "stopping" ? "Stopping" : "Record";
    recKey.setAttribute("aria-label", recording ? "Stop recording" : resuming ? "Stop: do not restart the recording" : s.state === "stopping" ? "Stopping: press to keep the recording from restarting" : s.state === "starting" ? "Starting the recording" : "Start recording");
    sub.textContent = recording
      ? `Writing segment ${s.current_segment ?? 0}. Closing this window keeps recording in the tray.`
      : resuming
        ? resumingLine(s)
        : s.state === "stopping"
        ? "Saving the last segment."
        : s.last_error || s.restart_required
          ? [s.last_error, s.restart_required].filter(Boolean).join(" ")
          : s.enrolled
            ? "Ready to record. Start and stop here or from the tray icon."
            : s.simulated
              ? "Enroll this device in Settings before recording."
              : "Not connected to a server. Recordings stay on this PC.";

    notes.hidden = !s.notices.length;
    notes.textContent = s.notices.join(" ");
    const leftOut = recording && s.redaction ? (REDACTING[s.redaction] ?? REDACTING.other) : "";
    redacting.hidden = !leftOut;
    // Only on a change: a status arrives twice a second.
    if (redacting.textContent !== leftOut) redacting.textContent = leftOut;
    const self = selfCaptureNote(s);
    selfNote.hidden = !self;
    selfNote.textContent = self ?? "";

    cpu.set(s.cpu_percent);
    gpu.set(s.gpu_percent);
    // The encoder is only known once a recording has started.
    encoderName.textContent = s.encoder_name || "Chosen when recording starts";
    encoderBadge.hidden = !s.encoder_name;
    encoderBadge.textContent = s.hardware_encoder ? "Hardware" : "Software";
    encoderBadge.className = `badge ${s.hardware_encoder ? "badge-hw" : "badge-sw"}`;

    const tiles = s.recent_segments;
    const cells: HTMLElement[] = [];
    for (let i = 0; i < 12 - tiles.length; i++) cells.push(h("li", { class: "tile tile-empty", "aria-hidden": "true" }));
    for (const t of tiles) {
      const label = `Segment ${t.index}: ${tileLabel(t.state, s.enrolled)}${t.recovered ? ", recovered after crash" : ""}`;
      cells.push(h("li", { class: `tile tile-${t.state}${t.recovered ? " tile-recovered" : ""}`, title: label, "aria-label": label }));
    }
    replace(strip, cells);
    segTitle.textContent = s.current_segment !== null ? `Segment ${s.current_segment}` : tiles.length ? `Last ${tiles[tiles.length - 1].index}` : "None yet";
    // Never claim an upload without a server: say where the segments are.
    backlogLabel.textContent = s.enrolled ? "Backlog" : "Server";
    if (s.enrolled) backlog.textContent = s.backlog_segments ? `${plural(s.backlog_segments, "segment")}, ${bytes(s.backlog_bytes)}` : "Empty. Every sealed segment is uploaded.";
    // "Uploads are off" only makes sense with a server: the device has a name once it is enrolled with one.
    else if (s.restart_required && s.device_name) backlog.textContent = `Uploads are off until segcap restarts${s.backlog_segments ? `. ${plural(s.backlog_segments, "segment")}, ${bytes(s.backlog_bytes)}, stay in the current folder` : ""}.`;
    else backlog.textContent = `Not connected. Recordings stay on this PC${s.backlog_segments ? `: ${plural(s.backlog_segments, "segment")}, ${bytes(s.backlog_bytes)}` : ""}.`;
    upRate.textContent = s.enrolled && s.backlog_segments && s.upload_rate_bps ? `, uploading at ${rate(s.upload_rate_bps)}` : "";
    const one = (n: number, single: string, many: string) => (n === 1 ? single : many);
    waiting.set(
      s.waiting_for_files_segments,
      `${one(s.waiting_for_files_segments, "segment waits", "segments wait")} for a file that is not in the data folder. Uploaded if the file returns, given up if it does not.`,
    );
    noEvents.set(
      s.events_lost_segments,
      `${one(s.events_lost_segments, "segment", "segments")} uploaded without input events: the events file was gone.${s.events_files_returned ? ` ${plural(s.events_files_returned, "events file is", "events files are")} back and kept on this PC.` : ""}`,
    );
    keptFiles.set(
      s.lost_files_kept,
      `${one(s.lost_files_kept, "lost segment has its file", "lost segments have their files")} back. Kept on this PC, not uploaded.`,
    );
    const note = uploadsNote(s);
    upNote.hidden = !note;
    const noteText = note ? `${note.text} ` : "";
    if (upNoteText.textContent !== noteText) upNoteText.textContent = noteText;
    enrollAgain.hidden = !note?.enroll;
    // Nothing to pause without a server, or while the server refuses the device.
    upControl.hidden = !s.enrolled || s.uploads.needs_enrollment;
    const cap = meteredCapNote(s);
    const capText = cap ? `${cap} ` : "";
    if (upCap.textContent !== capText) upCap.textContent = capText;
    // Only on a change: the button may have the keyboard focus, and
    // rewriting its text twice a second makes screen readers repeat it.
    const upPauseText = s.uploads.paused ? "Resume uploads" : "Pause uploads";
    if (upPause.textContent !== upPauseText) upPause.textContent = upPauseText;
    upError.hidden = !(s.enrolled && s.upload_error);
    if (s.enrolled && s.upload_error) upError.textContent = `Uploads are not getting through and will be retried: ${s.upload_error}`;

    privacy.classList.toggle("paused", !s.input_logging);
    const inputLine = inputLoggingLine(s.input_logging, recording, recording ? s.redaction : null);
    if (privState.textContent !== inputLine) privState.textContent = inputLine;
    pauseKey.setAttribute("aria-pressed", String(!s.input_logging));
    // Advertise the shortcut only when it is registered and works. Text
    // is only written on a change, so the focused key is left alone.
    const pauseText = s.input_logging ? "Pause input logging" : "Resume input logging";
    if (pauseLabel.textContent !== pauseText) pauseLabel.textContent = pauseText;
    pauseKbd.hidden = !s.hotkey_registered;
    if (pauseKbd.textContent !== hotkey) pauseKbd.textContent = hotkey;
    hotkeyWarn.hidden = s.hotkey_registered;
    const warnText = `The shortcut ${hotkey} is not working: another app may already use it. `;
    if (!s.hotkey_registered && hotkeyWarnText.textContent !== warnText) hotkeyWarnText.textContent = warnText;
  };

  return {
    el,
    focus: recKey,
    update,
    destroy: () => cancelAnimationFrame(raf),
  };
}
