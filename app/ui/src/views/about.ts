import { h, replace } from "../dom";
import { bytes, stamp } from "../format";
import type { App } from "../main";
import type { Channel, Status, UpdateStatus } from "../types";

const CHANNEL: Record<Channel, string> = {
  canary: "Canary. Built from every change, before wider testing.",
  dev: "Dev. Pre-releases picked for testing.",
  stable: "Stable.",
};

/** The same sentences the app shell uses (install_blocker in engine/src/update.rs). */
function blocker(s: Status): string | null {
  if (s.state === "idle") return null;
  if (s.state === "recording") return "Stop recording to install the update. It is also installed when you quit segcap.";
  if (s.state === "resuming") {
    return "The recording is about to restart on its own. Stop recording to install the update. It is also installed when you quit segcap.";
  }
  return "The recorder is busy. Try again in a moment.";
}

/**
 * Version, channel and updates, at the end of Settings. Updates are
 * downloaded in the background; installing restarts segcap, so it is offered
 * only while nothing is recording.
 */
export function aboutSection(app: App): { el: HTMLElement; update(s: Status): void; destroy(): void } {
  const version = h("dd", { class: "tc about-version" });
  const channel = h("dd");
  // The live region sits inside the dd: a dd may not take another role.
  const state = h("span", { role: "status", "aria-live": "polite" });
  const stateDd = h("dd", null, state);
  const check = h("button", { class: "key", type: "button" }, "Check for updates");
  const offer = h("div", { class: "update-offer", hidden: true });
  const actions = h("div", { class: "form-actions" }, check);
  const el = h(
    "section",
    { class: "about", "aria-labelledby": "about-title" },
    h("h2", { id: "about-title", class: "about-title" }, "About"),
    h("dl", { class: "about-facts" }, h("dt", null, "Version"), version, h("dt", null, "Channel"), channel, h("dt", null, "Updates"), stateDd),
    offer,
    actions,
  );

  let u: UpdateStatus | null = null;
  let recorder = app.status;

  const install = async (button: HTMLButtonElement) => {
    button.disabled = true;
    try {
      // On success the app exits and the installer starts the new version.
      await app.backend.invoke("install_update");
    } catch (e) {
      app.fail(e);
      u = await app.backend.invoke("get_update_status");
      paint();
    }
  };

  const paint = () => {
    if (!u) return;
    replace(version, u.version, u.commit ? ` (${u.commit})` : null);
    channel.textContent = u.channel ? CHANNEL[u.channel] : "None.";

    const checked = u.last_check ? `Last checked ${stamp(u.last_check)}.` : "Not checked yet.";
    const a = u.available;
    let line: string;
    if (!u.enabled) line = u.disabled_reason ?? "This build does not update itself.";
    else if (u.phase === "checking") line = "Checking for updates.";
    else if (u.phase === "downloading" && a) line = `Downloading version ${a.version}: ${bytes(u.downloaded_bytes)}${u.total_bytes ? ` of ${bytes(u.total_bytes)}` : ""}. Recording is not affected.`;
    else if (u.phase === "installing" && a) line = `Installing version ${a.version}. segcap restarts when it is done.`;
    else if (u.phase === "ready" && a) line = `Version ${a.version} is downloaded and verified. ${checked}`;
    else line = u.outcome ? `${u.outcome.message} ${checked}` : checked;
    state.textContent = line;
    // Things that went wrong or were refused get the cue edge; a held or
    // halted rollout is the publisher's choice and stays plain.
    stateDd.classList.toggle("about-cue", u.enabled && u.phase === "idle" && (u.outcome?.kind === "failed" || u.outcome?.kind === "refused"));

    actions.hidden = !u.enabled;
    check.disabled = u.phase !== "idle" && u.phase !== "ready";

    offer.hidden = !(a && (u.phase === "ready" || u.phase === "installing"));
    if (a && !offer.hidden) {
      const why = blocker(recorder);
      const go = h("button", { class: "key primary", type: "button", disabled: u.phase === "installing" || why !== null }, u.phase === "installing" ? "Installing" : "Install and restart");
      go.addEventListener("click", () => void install(go));
      if (why !== null) go.classList.add("blocked");
      replace(
        offer,
        h("p", { class: "update-head" }, a.required ? `Version ${a.version} is ready to install. This version is no longer supported.` : `Version ${a.version} is ready to install.`),
        a.notes ? h("div", { class: "update-notes", tabindex: "0", role: "group", "aria-label": `What is new in version ${a.version}` }, a.notes) : null,
        h("div", { class: "form-actions" }, go),
        h("p", { class: "help" }, why ?? "The current segment is sealed first. Uploads continue after the restart."),
      );
    }
  };

  const unlisten = app.backend.listen("update", (next) => {
    u = next;
    paint();
  });
  void app.backend
    .invoke("get_update_status")
    .then((first) => {
      u ??= first;
      paint();
    })
    .catch(app.fail);

  check.addEventListener("click", () => {
    check.disabled = true;
    app.backend
      .invoke("check_for_updates")
      .then((next) => {
        u = next;
        paint();
      })
      .catch((e) => {
        app.fail(e);
        paint();
      });
  });

  return {
    el,
    update(s) {
      const changed = blocker(s) !== blocker(recorder);
      recorder = s;
      if (changed) paint();
    },
    destroy() {
      void unlisten.then((off) => off());
    },
  };
}
