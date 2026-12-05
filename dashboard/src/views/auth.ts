import { authStore, DEFAULT_BASE, normalizeBase } from "../api/client";
import { h } from "../dom";
import type { Cleanup } from "../main";

export function mountAuth(root: HTMLElement, error: string | null, lastBase: string | null, done: () => void): Cleanup {
  const input = h("input", {
    id: "token",
    class: "field",
    type: "password",
    autocomplete: "off",
    spellcheck: "false",
    required: true,
    "aria-describedby": error ? "token-help token-error" : "token-help",
    "aria-invalid": error ? "true" : undefined,
  });
  const base = h("input", {
    id: "server",
    class: "field",
    type: "url",
    value: lastBase ?? DEFAULT_BASE,
    placeholder: "Same server as this dashboard",
    autocomplete: "url",
    spellcheck: "false",
    "aria-describedby": "server-help",
  });
  const keep = h("input", { id: "keep", type: "checkbox" });
  const err = h("p", { id: "token-error", class: "error-line", role: "alert", hidden: !error }, error ?? "");

  const form = h(
    "form",
    {
      class: "auth",
      novalidate: true,
      onsubmit: (e: Event) => {
        e.preventDefault();
        const b = normalizeBase(base.value);
        if (b === null) {
          err.textContent = "Enter only the server address with https://, for example https://capture.example.com, without a path. Plain http works only for localhost and 127.0.0.1.";
          err.hidden = false;
          base.setAttribute("aria-invalid", "true");
          base.focus();
          return;
        }
        if (!input.value.trim()) {
          err.textContent = "Enter the viewer token.";
          err.hidden = false;
          input.focus();
          return;
        }
        authStore.set({ base: b, token: input.value }, keep.checked);
        done();
      },
    },
    h("h1", { class: "title" }, "Enter the viewer token"),
    h(
      "p",
      { id: "token-help", class: "prose" },
      "The dashboard reads sessions with the viewer token set as SEGCAP_VIEWER_TOKEN on the server. Device tokens cannot read.",
    ),
    err,
    h("label", { class: "lbl", for: "token" }, "Viewer token"),
    input,
    h("label", { class: "lbl", for: "server" }, "Server address (optional)"),
    base,
    h("p", { id: "server-help", class: "prose muted small" }, "Leave empty when this dashboard is served by the segcap server. The token is only ever sent to this address."),
    h("label", { class: "check", for: "keep" }, keep, "Keep me signed in on this browser"),
    h("div", null, h("button", { class: "key primary", type: "submit" }, "Save token")),
    h("p", { class: "prose muted" }, "No server yet? ", h("a", { href: "?demo=1" }, "Open the sample sessions"), " to see the dashboard with sample data."),
  );
  root.append(form);
  input.focus();
  return () => {};
}
