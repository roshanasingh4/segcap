import { h } from "../dom";
import { abandonConfirmation, backlogAtRisk, errorMessage, type App, type View } from "../main";

/** First-run (and re-) enrollment against a segcap server. */
export function enrollView(app: App): View {
  const url = h("input", { id: "server-url", class: "field", type: "url", placeholder: "https://capture.example.com", autocomplete: "url", spellcheck: false, required: true });
  const key = h("input", { id: "enroll-key", class: "field", type: "password", autocomplete: "off", required: true, "aria-describedby": "key-help" });
  const submit = h("button", { class: "key primary wide", type: "submit" }, "Enroll this device");
  const local = h("button", { class: "key quiet wide", type: "button", onclick: () => void recordWithoutServer() }, "Record without a server");
  const error = h("p", { class: "form-error", role: "alert", hidden: true });
  // Holds the confirmation step when moving servers would leave segments behind.
  const confirm = h("div", { hidden: true });
  const first = !app.status.enrolled;

  const steps = h(
    "ol",
    { class: "steps" },
    h("li", null, "Ask whoever runs your segcap server for its address and the enrollment key."),
    h("li", null, "Enter both below. The key is used once to issue this computer its own upload token."),
    h("li", null, "Press Record. Segments upload in the background and survive crashes."),
  );

  const form = h(
    "form",
    { class: "enroll", novalidate: true },
    h("h1", { class: "page-title" }, first ? "Connect to a segcap server" : "Enroll again"),
    first ? steps : h("p", { class: "help" }, "Enrolling again issues a new token. A different server gets a new data folder, used after segcap restarts; everything recorded so far stays in the current folder and on the old server."),
    h("div", { class: "field-row" }, h("label", { class: "lbl", for: "server-url" }, "Server address"), url),
    h("div", { class: "field-row" }, h("label", { class: "lbl", for: "enroll-key" }, "Enrollment key"), key, h("p", { id: "key-help", class: "help" }, "SEGCAP_ENROLL_KEY on the server. It is not stored on this computer.")),
    confirm,
    error,
    submit,
    first && !app.status.simulated
      ? h(
          "div",
          { class: "field-row" },
          local,
          h("p", { class: "help" }, "Recordings stay on this PC until you connect to a server in Settings."),
        )
      : null,
  );

  // Stored with the settings, so later starts, updates and reinstalls do
  // not open on this page again. Recording works either way: a choice
  // that could not be stored is said, and this run goes on.
  const recordWithoutServer = async () => {
    // One request at a time, like the Enroll button.
    local.disabled = true;
    try {
      await app.backend.invoke("choose_local_only");
      await app.refresh();
    } catch (err) {
      app.fail(err);
    }
    app.go("recorder");
  };

  const closeConfirm = () => {
    confirm.hidden = true;
    confirm.replaceChildren();
  };
  // A different server is a different question: ask again.
  url.addEventListener("input", closeConfirm);

  // `confirmed` is true only when the user pressed the confirmation button.
  const enroll = async (confirmed: boolean) => {
    error.hidden = true;
    closeConfirm();
    submit.disabled = true;
    submit.textContent = "Enrolling";
    try {
      const args = { serverUrl: url.value, enrollKey: key.value };
      const r = await app.backend.invoke("enroll", confirmed ? { ...args, confirmAbandonBacklog: true } : args);
      await app.refresh();
      // Decided by what the engine did, not by what was asked: any change of
      // server continues in a new data folder after a restart.
      const restart = app.status.restart_required;
      app.say(restart ? `Enrolled as ${r.device_name}. ${restart}` : `Enrolled as ${r.device_name}. Press Record to start.`);
      app.go("recorder");
    } catch (err) {
      const backlog = backlogAtRisk(err);
      if (backlog && !confirmed) {
        const step = abandonConfirmation(backlog, "Uploads to that server stop now. The new server gets a new data folder, used after segcap restarts.", "Leave them and connect", () => void enroll(true), () => {
          closeConfirm();
          url.focus();
        });
        confirm.replaceChildren(step.el);
        confirm.hidden = false;
        step.focus.focus();
        return;
      }
      error.textContent = errorMessage(err);
      error.hidden = false;
      url.setAttribute("aria-invalid", /address|https/i.test(error.textContent) ? "true" : "false");
      key.setAttribute("aria-invalid", /key/i.test(error.textContent) ? "true" : "false");
    } finally {
      submit.disabled = false;
      submit.textContent = "Enroll this device";
    }
  };
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    void enroll(false);
  });

  return { el: h("div", { class: "page" }, form), focus: url };
}
