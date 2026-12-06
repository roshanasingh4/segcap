/**
 * Redaction rules as text, and what the recorder says while it leaves
 * something out. No DOM in here, so it can be tested with plain Node.
 */
import type { AppRule, RedactionReason } from "./types";

const isSeparator = (c: string | undefined) => c === "\\" || c === "/";

/** What follows the last path separator; the text itself when it has none. */
function fileName(path: string): string {
  return path.slice(Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/")) + 1).trim();
}

/**
 * One rule from one line: `program.exe`, or `program.exe: text in the window title`.
 * A pasted path, quoted or not, is reduced to its file name; the colon after a
 * drive letter is part of the path. Mirrors AppRule::parse in segcap-core.
 */
export function parseRule(text: string): AppRule {
  const line = text.trim();
  let program: string;
  let title: string;
  if (line.startsWith('"')) {
    // "Copy as path" puts the path in double quotes.
    const end = line.indexOf('"', 1);
    program = end < 0 ? line.slice(1) : line.slice(1, end);
    const rest = end < 0 ? "" : line.slice(end + 1).trimStart();
    title = rest.startsWith(":") ? rest.slice(1) : rest;
  } else {
    const from = /^[a-z]:/i.test(line) && isSeparator(line[2]) ? 2 : 0;
    const at = line.indexOf(":", from);
    program = at < 0 ? line : line.slice(0, at);
    title = at < 0 ? "" : line.slice(at + 1);
  }
  const exe = fileName(program.trim());
  title = title.trim();
  return title ? { exe, title } : { exe };
}

/** One rule per line, as parseRule reads it. */
export function rulesToText(rules: AppRule[]): string {
  return rules.map((r) => (r.title ? `${r.exe}: ${r.title}` : r.exe)).join("\n");
}

/** The inverse of rulesToText. Empty lines are skipped; the engine checks the rest. */
export function rulesFromText(text: string): AppRule[] {
  return text
    .split("\n")
    .filter((line) => line.trim())
    .map(parseRule);
}

/** The text of a rule list as it will be stored, for showing it back to the person. */
export function normalizeRuleText(text: string): string {
  return rulesToText(rulesFromText(text));
}

/** `rules` with every entry of `builtIn` that is missing from it added at the end. */
export function withBuiltIn(rules: AppRule[], builtIn: AppRule[]): AppRule[] {
  const key = (r: AppRule) => `${r.exe.toLowerCase()}\n${(r.title ?? "").toLowerCase()}`;
  const have = new Set(rules.map(key));
  return [...rules, ...builtIn.filter((r) => !have.has(key(r)))];
}

/** Reasons that only take the keys out; every other reason takes out everything. */
const KEYS_ONLY: ReadonlySet<RedactionReason> = new Set<RedactionReason>(["password_field", "unknown_focus"]);

/**
 * The line under "Input logging": what is being saved right now. While a
 * redaction is open it must not claim that input is being saved.
 */
export function inputLoggingLine(inputLogging: boolean, recording: boolean, redaction: RedactionReason | null): string {
  if (!inputLogging) return "Paused. Video still records; keys, mouse, focus and titles are not saved.";
  if (!recording) return "On. Keys, mouse and the focused window are saved while recording.";
  if (!redaction) return "On. Keys, mouse and the focused window are being saved.";
  if (KEYS_ONLY.has(redaction)) return "On. Keys are only counted right now, not saved. Mouse and the focused window are being saved.";
  return "On, but nothing is being saved right now. Keys and mouse are only counted.";
}
