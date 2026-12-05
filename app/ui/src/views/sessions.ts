import { h, replace } from "../dom";
import { duration, plural, when } from "../format";
import type { App, View } from "../main";

const STATE: Record<string, string> = { recording: "Recording", stopped: "Stopped", interrupted: "Interrupted" };

export function sessionsView(app: App): View {
  const list = h("ol", { class: "sessions" }, h("li", { class: "help" }, "Loading recent sessions"));
  const el = h("div", { class: "page" }, h("h1", { class: "page-title", tabindex: "-1" }, "Recent sessions"), list);

  void app.backend
    .invoke("list_recent_sessions")
    .then((sessions) => {
      if (!sessions.length) {
        replace(list, h("li", { class: "help" }, "No sessions yet. Press Record on the main screen to start one."));
        return;
      }
      replace(
        list,
        sessions.map((s) =>
          h(
            "li",
            { class: `session session-${s.state}` },
            h(
              "div",
              { class: "session-main" },
              h("span", { class: "session-when" }, when(s.started_at)),
              h("span", { class: "session-state" }, h("span", { class: `lamp lamp-${s.state}`, "aria-hidden": "true" }), STATE[s.state]),
            ),
            h(
              "div",
              { class: "session-sub" },
              `${duration(s.duration_hns)}, ${plural(s.segments, "segment")}`,
              s.lost_segments
                ? `, ${s.lost_segments} lost`
                : s.verified_segments < s.segments
                  ? app.status.enrolled
                    ? `, ${s.segments - s.verified_segments} still uploading`
                    : `, ${s.segments - s.verified_segments} on this PC, not uploaded`
                  : ", all verified",
            ),
            h("button", { class: "key quiet", type: "button", onclick: () => app.backend.invoke("open_dashboard", { sessionId: s.session_id }).catch(app.fail) }, "Open in dashboard"),
          ),
        ),
      );
    })
    .catch(app.fail);

  return { el, focus: el.querySelector("h1") ?? undefined };
}
