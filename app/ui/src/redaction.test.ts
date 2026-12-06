import assert from "node:assert/strict";
import { test } from "node:test";
import { inputLoggingLine, normalizeRuleText, parseRule, rulesFromText, rulesToText, withBuiltIn } from "./redaction.ts";
import type { RedactionReason } from "./types.ts";

test("a rule is a file name, optionally with text from the window title", () => {
  assert.deepEqual(parseRule(" notepad.exe "), { exe: "notepad.exe" });
  assert.deepEqual(parseRule("msedge.exe: [InPrivate]"), { exe: "msedge.exe", title: "[InPrivate]" });
  // Only the first colon separates; the title keeps the rest.
  assert.deepEqual(parseRule("app.exe:a: b"), { exe: "app.exe", title: "a: b" });
  assert.deepEqual(parseRule("notepad.exe:C:\\notes\\todo.txt"), { exe: "notepad.exe", title: "C:\\notes\\todo.txt" });
});

test("a pasted path becomes a rule for its file name", () => {
  for (const line of [
    "C:\\Program Files\\1Password\\app\\8\\1Password.exe",
    '"C:\\Program Files\\1Password\\app\\8\\1Password.exe"',
    '  "C:\\Program Files\\1Password\\app\\8\\1Password.exe"  ',
    "C:/Program Files/1Password/app/8/1Password.exe",
    "\\\\server\\share\\tools\\1Password.exe",
    "..\\app\\1Password.exe",
    "d:\\1Password.exe",
  ]) {
    assert.deepEqual(parseRule(line), { exe: "1Password.exe" }, line);
  }
  assert.deepEqual(parseRule("C:\\Apps\\msedge.exe: [InPrivate]"), { exe: "msedge.exe", title: "[InPrivate]" });
  assert.deepEqual(parseRule('"C:\\Apps\\msedge.exe":a: b'), { exe: "msedge.exe", title: "a: b" });
  // In single quotes, as a shell writes a path, and as a file URL, as a browser does.
  for (const line of [
    "'C:\\Program Files\\1Password\\app\\8\\1Password.exe'",
    "'1Password.exe'",
    "file:///C:/Program%20Files/1Password/app/8/1Password.exe",
    "FILE:///C:/Program Files/1Password/app/8/1Password.exe",
    "file://server/share/tools/1Password.exe",
    "file:/C:/1Password.exe",
    '"file:///C:/Program%20Files/1Password/app/8/1Password.exe"',
  ]) {
    assert.deepEqual(parseRule(line), { exe: "1Password.exe" }, line);
  }
  assert.deepEqual(parseRule("file:///C:/Apps/My%20App/my%20app%C3%A9.exe: Private"), { exe: "my app\u00e9.exe", title: "Private" });
  assert.deepEqual(parseRule("'C:\\Apps\\msedge.exe': [InPrivate]"), { exe: "msedge.exe", title: "[InPrivate]" });
  // A percent sign that is not an escape stays.
  assert.deepEqual(parseRule("file:///C:/x/100%.exe"), { exe: "100%.exe" });
  assert.deepEqual(parseRule("file:///C:/x/a%FFb.exe"), { exe: "a%FFb.exe" });
  // A program that is called "file" is still a program.
  assert.deepEqual(parseRule("file: notes"), { exe: "file", title: "notes" });
  // What no file name contains is kept as written, and the engine refuses the rule with a message.
  assert.deepEqual(parseRule("a?.exe"), { exe: "a?.exe" });
  assert.deepEqual(parseRule("<app>.exe"), { exe: "<app>.exe" });
  // A path that names no file gives an empty name, which the engine refuses.
  assert.deepEqual(parseRule("C:\\Program Files\\App\\"), { exe: "" });
});

test("a list is shown back the way it is stored", () => {
  const typed = '\n"C:\\Program Files\\1Password\\app\\8\\1Password.exe"\n\n  KeePass.exe  \nC:\\Apps\\msedge.exe:[InPrivate]\n';
  assert.equal(normalizeRuleText(typed), "1Password.exe\nKeePass.exe\nmsedge.exe: [InPrivate]");
  const rules = rulesFromText(typed);
  assert.deepEqual(rules, [{ exe: "1Password.exe" }, { exe: "KeePass.exe" }, { exe: "msedge.exe", title: "[InPrivate]" }]);
  // Stable: text that was normalised once does not change again.
  assert.equal(normalizeRuleText(rulesToText(rules)), rulesToText(rules));
  assert.deepEqual(rulesFromText("  \n\n"), []);
});

test("restoring the built-in list adds what is missing and keeps the rest", () => {
  const builtIn = [{ exe: "KeePass.exe" }, { exe: "msedge.exe", title: "[InPrivate]" }];
  assert.deepEqual(withBuiltIn([{ exe: "mine.exe" }, { exe: "keepass.exe" }], builtIn), [{ exe: "mine.exe" }, { exe: "keepass.exe" }, { exe: "msedge.exe", title: "[InPrivate]" }]);
  assert.deepEqual(withBuiltIn([], builtIn), builtIn);
  // The same program with another title is another rule.
  assert.deepEqual(withBuiltIn([{ exe: "msedge.exe" }], builtIn), [{ exe: "msedge.exe" }, ...builtIn]);
});

test("the input line never says input is being saved while it is left out", () => {
  const saved = /are being saved\.$/;
  assert.match(inputLoggingLine(true, true, null), /^On\. Keys, mouse and the focused window are being saved\.$/);
  for (const reason of ["blocked_app", "not_allowed_app", "secure_desktop", "unknown_app", "other"] as RedactionReason[]) {
    const line = inputLoggingLine(true, true, reason);
    assert.doesNotMatch(line, saved, reason);
    assert.match(line, /nothing is being saved/, reason);
  }
  for (const reason of ["password_field", "unknown_focus"] as RedactionReason[]) {
    const line = inputLoggingLine(true, true, reason);
    assert.match(line, /^On\. Keys are only counted/, reason);
    assert.doesNotMatch(line, /Keys, mouse/, reason);
  }
  // Paused or not recording: the redaction state does not matter.
  assert.match(inputLoggingLine(false, true, "blocked_app"), /^Paused\./);
  assert.match(inputLoggingLine(true, false, null), /are saved while recording\.$/);
});
