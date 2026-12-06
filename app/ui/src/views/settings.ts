import { h } from "../dom";
import { abandonConfirmation, backlogAtRisk, type App, type View } from "../main";
import { mbitText, mbitToKbps } from "../notes";
import { normalizeRuleText, rulesFromText, rulesToText, withBuiltIn } from "../redaction";
import type { AppRule, CaptureMethod, EncoderPreference, MeteredPolicy, Settings } from "../types";
import { aboutSection } from "./about";

let uid = 0;
const id = (p: string) => `${p}-${++uid}`;

function field(label: string, control: HTMLElement, help?: string): HTMLElement {
  const helpId = help ? id("help") : undefined;
  if (helpId) control.setAttribute("aria-describedby", helpId);
  if (!control.id) control.id = id("f");
  return h("div", { class: "field-row" }, h("label", { class: "lbl", for: control.id }, label), control, help ? h("p", { id: helpId, class: "help" }, help) : null);
}

function toggle(label: string, checked: boolean, help?: string) {
  const input = h("input", { type: "checkbox", class: "switch", role: "switch", checked });
  const helpId = help ? id("help") : undefined;
  if (helpId) input.setAttribute("aria-describedby", helpId);
  const row = h("div", { class: "field-row" }, h("label", { class: "toggle" }, h("span", null, label), input), help ? h("p", { id: helpId, class: "help" }, help) : null);
  return { row, input };
}

function select<T extends string | number>(options: [T, string][], value: T) {
  const s = h("select", { class: "field" });
  for (const [v, label] of options) s.append(h("option", { value: String(v), selected: v === value }, label));
  return s;
}

function ruleList(rules: AppRule[], label: string) {
  const rows = Math.min(10, Math.max(3, rules.length + 1));
  const list = h("textarea", { class: "field", rows, spellcheck: false, autocomplete: "off", "aria-label": label }, rulesToText(rules));
  // Show each rule the way it is stored as soon as the field is left: a pasted path becomes its file name.
  list.addEventListener("change", () => {
    const text = normalizeRuleText(list.value);
    if (text !== list.value) list.value = text;
  });
  return list;
}

/** Turns a keydown into "Ctrl+Shift+F9" style text, or null for lone modifiers. */
export function comboFromEvent(e: KeyboardEvent): string | null {
  const key = e.key;
  if (["Control", "Shift", "Alt", "Meta", "OS"].includes(key)) return null;
  const parts: string[] = [];
  if (e.ctrlKey) parts.push("Ctrl");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  if (e.metaKey) parts.push("Super");
  let name: string;
  if (/^F\d{1,2}$/.test(key)) name = key;
  else if (/^[a-z0-9]$/i.test(key)) name = key.toUpperCase();
  else if (e.code.startsWith("Key")) name = e.code.slice(3);
  else if (e.code.startsWith("Digit")) name = e.code.slice(5);
  else return null;
  // A bare letter would fire while typing; require a modifier unless it is a function key.
  if (!parts.length && !/^F\d+$/.test(name)) return null;
  return [...parts, name].join("+");
}

export function settingsView(app: App): View {
  const form = h("form", { class: "settings", novalidate: true });
  // Not part of the form: nothing in it is saved with the settings.
  const about = aboutSection(app);
  const el = h("div", { class: "page" }, h("h1", { class: "page-title", tabindex: "-1" }, "Settings"), form, about.el);
  const save = h("button", { class: "key primary", type: "submit" }, "Save settings");
  const error = h("p", { class: "form-error", role: "alert", hidden: true });
  // Holds the confirmation step when a save would leave segments behind.
  const confirm = h("div", { hidden: true });

  void (async () => {
    let s: Settings;
    try {
      s = await app.backend.invoke("get_settings");
    } catch (e) {
      app.fail(e);
      return;
    }
    const fps = select<number>(
      [
        [15, "15 fps"],
        [24, "24 fps"],
        [30, "30 fps"],
        [60, "60 fps"],
      ],
      s.fps,
    );
    const encoder = select<EncoderPreference>(
      [
        ["auto", "Automatic"],
        ["hardware", "Hardware only"],
        ["software", "Software only"],
      ],
      s.encoder,
    );
    const capture = select<CaptureMethod>(
      [
        ["auto", "Automatic"],
        ["graphics_capture", "Windows Graphics Capture"],
        ["desktop_duplication", "Desktop Duplication"],
      ],
      s.capture_method,
    );
    const lengths = [...new Set([2, 4, 6, 10, s.segment_seconds])].sort((a, b) => a - b);
    const segment = select<number>(
      lengths.map((n) => [n, `${n} s`]),
      s.segment_seconds,
    );
    const bitrate = h("input", { class: "field", type: "number", min: "100", max: "200000", step: "100", inputMode: "numeric", placeholder: "Automatic", value: s.bitrate_kbps === null ? "" : String(s.bitrate_kbps) });
    const audio = toggle("Record system audio", s.audio);
    const titles = toggle("Record window titles", s.record_window_titles, "Titles often include document and file names, such as brand_spot_v7.prproj. When off, only the app name is saved.");
    const logging = toggle(
      "Log input when recording starts",
      s.input_logging,
      "Key codes, mouse activity and the focused window are saved with the video. Pause any time from the main window or with the shortcut below; pausing stops all of it.",
    );
    // Not a choice: shown so nobody has to wonder.
    const passwords = toggle("Leave out keys typed into password fields", true, "Always on. Those keys are counted, never saved. Keys are also left out whenever segcap cannot tell whether the focus is in a password field.");
    passwords.input.disabled = true;
    const blocked = ruleList(s.redaction.blocklist, "Programs that are never recorded, one per line");
    const restore = h("button", { class: "key quiet", type: "button" }, "Add the built-in programs back");
    restore.addEventListener("click", () => {
      void (async () => {
        try {
          const builtIn = await app.backend.invoke("builtin_blocklist");
          const before = rulesFromText(blocked.value);
          const after = withBuiltIn(before, builtIn);
          blocked.value = rulesToText(after);
          const added = after.length - before.length;
          app.say(added ? `Added ${added} built-in ${added === 1 ? "program" : "programs"} to the list. Save to apply.` : "The list already has every built-in program.");
        } catch (e) {
          app.fail(e);
        }
      })();
    });
    const allowOnly = toggle("Record only the programs listed below", s.redaction.allow_only, "Every other program is treated like one on the list above.");
    const allowed = ruleList(s.redaction.allowlist, "The only programs that are recorded, one per line");
    const allowedRow = field("Programs to record", allowed, "One per line, in the same form.");
    const showAllowed = () => {
      allowedRow.hidden = !allowOnly.input.checked;
    };
    allowOnly.input.addEventListener("change", showAllowed);
    showAllowed();
    const hotkey = h("input", { class: "field mono-field", type: "text", value: s.pause_hotkey, readOnly: true, "aria-label": "Shortcut to pause and resume input logging. Focus and press the new keys." });
    hotkey.addEventListener("keydown", (e) => {
      if (e.key === "Tab" || e.key === "Escape") return;
      e.preventDefault();
      const combo = comboFromEvent(e);
      if (combo) hotkey.value = combo;
    });
    const dataDir = h("input", { class: "field", type: "text", value: s.data_dir, spellcheck: false, autocomplete: "off" });
    const minFree = h("input", { class: "field", type: "number", min: "1", max: "1024", step: "1", inputMode: "numeric", value: String(s.storage.min_free_gb) });
    const quota = h("input", { class: "field", type: "number", min: "0", max: "16384", step: "1", inputMode: "numeric", value: String(s.storage.backlog_quota_gb) });
    const autostart = toggle("Start segcap when I sign in to Windows", s.startup.autostart, "Starts in the tray, without this window. It does not start a recording unless the next option is on.");
    const resume = toggle(
      "Resume recording after a restart",
      s.startup.resume_recording,
      "If a recording was running when Windows shut down, segcap was updated or the PC lost power, recording starts again the next time segcap starts. Stop and Quit end a recording for good.",
    );

    const limit = h("input", { class: "field", type: "text", inputMode: "decimal", autocomplete: "off", value: mbitText(s.uploads.limit_kbps) });
    const metered = select<MeteredPolicy>(
      [
        ["pause", "Wait for an unmetered connection"],
        ["limit", "Upload with the metered limit"],
        ["allow", "Upload as on any connection"],
      ],
      s.uploads.metered,
    );
    const meteredLimit = h("input", { class: "field", type: "text", inputMode: "decimal", autocomplete: "off", value: mbitText(s.uploads.metered_limit_kbps) });
    const onBattery = toggle("Upload on battery", s.uploads.on_battery, "When off, uploads wait for mains power. Recording is not affected.");

    const server = h(
      "div",
      { class: "server" },
      h("div", null, h("div", { class: "lbl" }, "Address"), h("div", { class: "server-url" }, s.server_url || "Not connected to a server. Recordings stay on this PC."), app.status.enrolled ? h("div", { class: "help" }, `Enrolled as ${app.status.device_name}`) : null),
      h("button", { class: "key", type: "button", onclick: () => app.go("enroll") }, app.status.enrolled ? "Enroll again" : "Enroll"),
    );

    form.append(
      h("fieldset", null, h("legend", null, "Server"), server),
      h(
        "fieldset",
        null,
        h("legend", null, "Capture"),
        h("div", { class: "pair-fields" }, field("Frame rate", fps), field("Encoder", encoder)),
        h("div", { class: "pair-fields" }, field("Segment length", segment), field("Bitrate, kbit/s", bitrate)),
        h("p", { class: "help" }, "A crash loses at most the fragment being written, never a sealed segment. Leave the bitrate empty to match the screen size and frame rate."),
        field("Capture method", capture, "Automatic uses Windows Graphics Capture and falls back to Desktop Duplication. Changes apply to the next session."),
        audio.row,
      ),
      h("fieldset", null, h("legend", null, "Privacy"), logging.row, field(
          "Pause shortcut",
          hotkey,
          app.status.hotkey_registered
            ? "Works from any app. Focus the field and press the new keys."
            : `${s.pause_hotkey} is not working: another app may already use it. Press different keys and save.`,
        ), titles.row),
      h(
        "fieldset",
        null,
        h("legend", null, "Never recorded"),
        passwords.row,
        field(
          "Programs that are never recorded",
          blocked,
          "One per line, by file name: notepad.exe. A pasted path is shortened to the file name. To name only some windows, add text from their title after a colon: msedge.exe: [InPrivate]. While one of these is in front the video is black, the audio is silent and input is only counted. Changes apply at once, also to a running recording.",
        ),
        h("div", { class: "field-row" }, restore),
        h("p", { class: "help" }, "This goes by the window in front. A listed program that is visible behind or beside another window is still in the picture. Private windows of Chrome cannot be told apart from normal ones; list chrome.exe to leave Chrome out entirely."),
        allowOnly.row,
        allowedRow,
      ),
      h("fieldset", null, h("legend", null, "Storage"), field("Data folder", dataDir, "Segments and the journal stay here until the server has verified them. The folder can be changed only while nothing is recording; restart segcap to record into the new folder. Segments still waiting to upload stay in the old folder and are no longer uploaded; segcap asks before leaving them there. A folder that holds recordings for a different server cannot be chosen."),
        h("div", { class: "pair-fields" }, field("Keep free, GB", minFree), field("Backlog limit, GB", quota)),
        h("p", { class: "help" }, "Recording is held, with everything recorded kept, while the disk has less than this free or more than the limit waits to upload. It starts again on its own when there is room. A backlog limit of 0 means no limit."),
      ),
      h(
        "fieldset",
        null,
        h("legend", null, "Uploads"),
        field("Upload limit, Mbit/s", limit, "For all uploads together. 0 means no limit. Recording is not affected; segments wait on this PC until they are uploaded."),
        h("div", { class: "pair-fields" }, field("On a metered connection", metered), field("Metered limit, Mbit/s", meteredLimit)),
        h("p", { class: "help" }, "Windows marks mobile hotspots and capped plans as metered. The metered limit is used when uploads continue with a limit."),
        onBattery.row,
      ),
      h("fieldset", null, h("legend", null, "Startup"), autostart.row, resume.row),
      confirm,
      error,
      h("div", { class: "form-actions" }, save, h("button", { class: "key quiet", type: "button", onclick: () => app.go("recorder") }, "Cancel")),
    );

    const closeConfirm = () => {
      confirm.hidden = true;
      confirm.replaceChildren();
    };
    // A different folder is a different question: ask again.
    dataDir.addEventListener("input", closeConfirm);

    // `confirmed` is true only when the user pressed the confirmation button.
    const submit = async (confirmed: boolean) => {
      error.hidden = true;
      closeConfirm();
      const gb = (input: HTMLInputElement) => (/^\d+$/.test(input.value.trim()) ? Number(input.value.trim()) : null);
      const minFreeGb = gb(minFree);
      const quotaGb = gb(quota);
      if (minFreeGb === null || quotaGb === null) {
        error.textContent = "Enter the disk limits as whole numbers of GB.";
        error.hidden = false;
        (minFreeGb === null ? minFree : quota).focus();
        return;
      }
      const limitKbps = mbitToKbps(limit.value);
      const meteredKbps = mbitToKbps(meteredLimit.value);
      if (limitKbps === null || meteredKbps === null) {
        error.textContent = "Enter the upload limits in Mbit/s, for example 2.5.";
        error.hidden = false;
        (limitKbps === null ? limit : meteredLimit).focus();
        return;
      }
      save.disabled = true;
      const next: Settings = {
        ...s,
        fps: Number(fps.value),
        segment_seconds: Number(segment.value),
        bitrate_kbps: bitrate.value.trim() ? Math.round(Number(bitrate.value)) : null,
        encoder: encoder.value as EncoderPreference,
        capture_method: capture.value as CaptureMethod,
        audio: audio.input.checked,
        record_window_titles: titles.input.checked,
        input_logging: logging.input.checked,
        pause_hotkey: hotkey.value,
        data_dir: dataDir.value.trim(),
        redaction: {
          blocklist: rulesFromText(blocked.value),
          allow_only: allowOnly.input.checked,
          // Kept while the mode is off, so turning it on again finds the list.
          allowlist: rulesFromText(allowed.value),
        },
        storage: { min_free_gb: minFreeGb, backlog_quota_gb: quotaGb },
        startup: { autostart: autostart.input.checked, resume_recording: resume.input.checked },
        // Paused is not a setting on this page: it is switched in the main window.
        uploads: { ...s.uploads, limit_kbps: limitKbps, metered: metered.value as MeteredPolicy, metered_limit_kbps: meteredKbps, on_battery: onBattery.input.checked },
      };
      try {
        s = await app.backend.invoke("save_settings", confirmed ? { settings: next, confirmAbandonBacklog: true } : { settings: next });
        app.say(app.status.state === "recording" ? "Settings saved. Capture changes apply to the next session." : "Settings saved.");
        await app.refresh();
        app.go("recorder");
      } catch (err) {
        const backlog = backlogAtRisk(err);
        if (backlog && !confirmed) {
          const step = abandonConfirmation(backlog, "Uploads from this folder stop now. Changing the folder back before restarting segcap resumes them.", "Leave them and change the folder", () => void submit(true), () => {
            closeConfirm();
            dataDir.focus();
          });
          confirm.replaceChildren(step.el);
          confirm.hidden = false;
          step.focus.focus();
        } else {
          error.textContent = (err as { message?: string }).message ?? String(err);
          error.hidden = false;
        }
      } finally {
        save.disabled = false;
      }
    };
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      void submit(false);
    });
  })();

  return { el, focus: el.querySelector("h1") ?? undefined, update: about.update, destroy: about.destroy };
}
