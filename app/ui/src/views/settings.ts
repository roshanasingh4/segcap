import { h } from "../dom";
import type { App, View } from "../main";
import type { CaptureMethod, EncoderPreference, Settings } from "../types";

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
  const el = h("div", { class: "page" }, h("h1", { class: "page-title", tabindex: "-1" }, "Settings"), form);
  const save = h("button", { class: "key primary", type: "submit" }, "Save settings");
  const error = h("p", { class: "form-error", role: "alert", hidden: true });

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
    const audio = toggle("Record system audio", s.audio);
    const titles = toggle("Record window titles", s.record_window_titles, "Titles often include document and file names, such as brand_spot_v7.prproj. When off, only the app name is saved.");
    const logging = toggle(
      "Log input when recording starts",
      s.input_logging,
      "Key codes, mouse activity and the focused window are saved with the video. Pause any time from the main window or with the shortcut below; pausing stops all of it.",
    );
    const hotkey = h("input", { class: "field mono-field", type: "text", value: s.pause_hotkey, readOnly: true, "aria-label": "Shortcut to pause and resume input logging. Focus and press the new keys." });
    hotkey.addEventListener("keydown", (e) => {
      if (e.key === "Tab" || e.key === "Escape") return;
      e.preventDefault();
      const combo = comboFromEvent(e);
      if (combo) hotkey.value = combo;
    });
    const dataDir = h("input", { class: "field", type: "text", value: s.data_dir, spellcheck: false, autocomplete: "off" });

    const server = h(
      "div",
      { class: "server" },
      h("div", null, h("div", { class: "lbl" }, "Address"), h("div", { class: "server-url" }, s.server_url || "Not enrolled"), app.status.enrolled ? h("div", { class: "help" }, `Enrolled as ${app.status.device_name}`) : null),
      h("button", { class: "key", type: "button", onclick: () => app.go("enroll") }, app.status.enrolled ? "Enroll again" : "Enroll"),
    );

    form.append(
      h("fieldset", null, h("legend", null, "Server"), server),
      h(
        "fieldset",
        null,
        h("legend", null, "Capture"),
        h("div", { class: "pair-fields" }, field("Frame rate", fps), field("Encoder", encoder)),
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
      h("fieldset", null, h("legend", null, "Storage"), field("Data folder", dataDir, "Segments and the journal stay here until the server has verified them.")),
      error,
      h("div", { class: "form-actions" }, save, h("button", { class: "key quiet", type: "button", onclick: () => app.go("recorder") }, "Cancel")),
    );

    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      error.hidden = true;
      save.disabled = true;
      const next: Settings = {
        ...s,
        fps: Number(fps.value),
        encoder: encoder.value as EncoderPreference,
        capture_method: capture.value as CaptureMethod,
        audio: audio.input.checked,
        record_window_titles: titles.input.checked,
        input_logging: logging.input.checked,
        pause_hotkey: hotkey.value,
        data_dir: dataDir.value.trim(),
      };
      try {
        s = await app.backend.invoke("save_settings", { settings: next });
        app.say(app.status.state === "recording" ? "Settings saved. Capture changes apply to the next session." : "Settings saved.");
        await app.refresh();
        app.go("recorder");
      } catch (err) {
        error.textContent = (err as { message?: string }).message ?? String(err);
        error.hidden = false;
      } finally {
        save.disabled = false;
      }
    });
  })();

  return { el, focus: el.querySelector("h1") ?? undefined };
}
