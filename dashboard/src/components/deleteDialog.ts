/**
 * Deleting a session or a device's data: a dialog in two steps. First the
 * server counts what would go (a dry run, which it records); only then,
 * and only after the last eight characters of the id are typed (the end
 * of the id: ids made at the same time share their start), can the
 * deletion be asked for. The admin token is used for these requests and never stored.
 */
import { ApiFailure, type Api } from "../api/client";
import type { Deletion } from "../api/types";
import { h, replace } from "../dom";
import { confirmWord, confirmed, deletionSummary, missingField } from "../lib/ledger";

export interface DeleteTarget {
  scope: "session" | "device";
  id: string;
  /** What the person knows it by: the device name, or the session's start. */
  name: string;
}

function problem(err: unknown): string {
  if (err instanceof ApiFailure) {
    if (err.status === 401) return "The server rejected the admin token. Check SEGCAP_ADMIN_TOKEN on the server and enter it again.";
    if (err.code === "forbidden") return "This server has no admin token set, so nothing can be deleted from here. Set SEGCAP_ADMIN_TOKEN on the server.";
    if (err.status === 409) return `${err.message}. Nothing more to do here.`;
    if (err.offline) return `${err.message} Check that the server is reachable, then try again.`;
    return `The server answered: ${err.message}.`;
  }
  return `${(err as Error)?.message ?? String(err)}`;
}

export function openDeleteDialog(api: Api, target: DeleteTarget, onDeleted?: (d: Deletion) => void): void {
  const what = target.scope === "session" ? "session" : "device data";
  const titleId = `del-title-${Math.random().toString(36).slice(2, 8)}`;
  const token = h("input", { class: "field", type: "password", id: `${titleId}-token`, autocomplete: "new-password", spellcheck: false });
  const actor = h("input", { class: "field", type: "text", id: `${titleId}-actor`, autocomplete: "name", maxlength: "128" });
  const reason = h("input", { class: "field", type: "text", id: `${titleId}-reason`, autocomplete: "off", maxlength: "1000" });
  const typed = h("input", { class: "field tc", type: "text", id: `${titleId}-confirm`, autocomplete: "off", spellcheck: false, maxlength: "8" });
  const status = h("p", { class: "dialog-status", role: "status", "aria-live": "polite" });
  const preview = h("div", { class: "dialog-preview", hidden: true });
  const checkBtn = h("button", { class: "key primary", type: "submit" }, "Check what would be deleted");
  const deleteBtn = h("button", { class: "key solid", type: "button", disabled: true }, `Delete ${what}`);
  const closeBtn = h("button", { class: "key quiet", type: "button" }, "Cancel");
  const row = (input: HTMLInputElement, label: string, hint?: string) =>
    h("div", { class: "dialog-row" }, h("label", { class: "lbl", for: input.id }, label), input, hint ? h("p", { class: "muted small" }, hint) : null);

  const form = h(
    "form",
    { class: "dialog-form", novalidate: true },
    h("h2", { id: titleId, class: "dialog-title" }, `Delete ${what}`),
    h("p", null, target.scope === "session" ? `Session ${target.name}.` : `Everything recorded by ${target.name}.`, " ", h("span", { class: "tc id" }, target.id)),
    row(token, "Admin token", "Used for this request only. It is not saved in the browser."),
    row(actor, "Your name"),
    row(reason, "Reason"),
    h("div", { class: "dialog-actions" }, checkBtn, closeBtn),
    preview,
    status,
  );
  const dialog = h("dialog", { class: "dialog", "aria-labelledby": titleId }, form);

  const request = (dry_run: boolean) =>
    api.requestDeletion(token.value.trim(), {
      scope: target.scope,
      ...(target.scope === "session" ? { session_id: target.id } : { device_id: target.id }),
      actor: actor.value.trim(),
      reason: reason.value.trim(),
      dry_run,
    });

  let busy = false;
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    if (busy) return;
    const missing = missingField(token.value, actor.value, reason.value);
    if (missing) {
      status.textContent = missing;
      return;
    }
    busy = true;
    status.textContent = "Counting.";
    try {
      const d = await request(true);
      replace(
        preview,
        h("h3", { class: "lbl" }, "This would delete"),
        h("ul", null, deletionSummary(target.scope, d.found).map((line) => h("li", null, line))),
        h("div", { class: "dialog-row" }, h("label", { class: "lbl", for: typed.id }, "Type ", h("span", { class: "tc" }, confirmWord(target.id)), ", the last 8 characters of the id, to confirm"), typed),
        h("div", { class: "dialog-actions" }, deleteBtn),
      );
      preview.hidden = false;
      status.textContent = "Nothing has been deleted yet.";
      typed.focus();
    } catch (err) {
      status.textContent = problem(err);
    } finally {
      busy = false;
    }
  });
  typed.addEventListener("input", () => {
    deleteBtn.disabled = !confirmed(typed.value, target.id);
  });
  deleteBtn.addEventListener("click", async () => {
    if (busy || !confirmed(typed.value, target.id)) return;
    busy = true;
    deleteBtn.disabled = true;
    status.textContent = "Asking the server.";
    try {
      const d = await request(false);
      replace(
        form,
        h("h2", { id: titleId, class: "dialog-title" }, "Deletion started"),
        h("p", { role: "status" }, `Deletion ${d.id} is on record. The rows are removed first, the stored files right after, and a last sweep follows once upload links issued earlier have expired.`),
        h("div", { class: "dialog-actions" }, h("button", { class: "key primary", type: "button", onclick: () => dialog.close() }, "Close")),
      );
      onDeleted?.(d);
    } catch (err) {
      status.textContent = problem(err);
      deleteBtn.disabled = !confirmed(typed.value, target.id);
    } finally {
      busy = false;
    }
  });
  closeBtn.addEventListener("click", () => dialog.close());
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
  token.focus();
}
