import { tokenStore } from "../api/client";
import { h } from "../dom";
import type { Cleanup } from "../main";

export function mountAuth(root: HTMLElement, error: string | null, done: () => void): Cleanup {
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
  const form = h(
    "form",
    {
      class: "auth",
      onsubmit: (e: Event) => {
        e.preventDefault();
        if (!input.value.trim()) return;
        tokenStore.set(input.value);
        done();
      },
    },
    h("h1", { class: "title" }, "Enter the viewer token"),
    h(
      "p",
      { id: "token-help", class: "prose" },
      "The dashboard reads sessions with the viewer token set as SEGCAP_VIEWER_TOKEN on the server. Device tokens cannot read. The token is kept in this browser only.",
    ),
    error ? h("p", { id: "token-error", class: "error-line", role: "alert" }, error) : null,
    h("label", { class: "lbl", for: "token" }, "Viewer token"),
    h("div", { class: "auth-row" }, input, h("button", { class: "key primary", type: "submit" }, "Save token")),
    h("p", { class: "prose muted" }, "No server yet? ", h("a", { href: "?demo=1" }, "Open the sample sessions"), " to see the dashboard with sample data."),
  );
  root.append(form);
  input.focus();
  return () => {};
}
