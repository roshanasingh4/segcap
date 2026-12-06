/**
 * Redaction rules as text, and what the recorder says while it leaves
 * something out. No DOM in here, so it can be tested with plain Node.
 */
import type { AppRule, RedactionReason } from "./types";

/** What follows the last path separator; the text itself when it has none. */
function fileName(path: string): string {
  return path.slice(Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/")) + 1).trim();
}

const isQuote = (c: string | undefined) => c === '"' || c === "'";

/** What follows `file:` and its slashes when `text` is a file URL, otherwise null. */
function fileUrl(text: string): string | null {
  return /^file:\//i.test(text) ? text.slice(5).replace(/^\/+/, "") : null;
}

/** `%20` and the like put back, as in a URL. Left as it is when that does not give text. */
function percentDecoded(text: string): string {
  const bytes: number[] = [];
  const raw = new TextEncoder().encode(text);
  for (let i = 0; i < raw.length; i++) {
    const hex = raw[i] === 0x25 && i + 2 < raw.length ? String.fromCharCode(raw[i + 1], raw[i + 2]) : "";
    if (/^[0-9a-f]{2}$/i.test(hex)) {
      bytes.push(parseInt(hex, 16));
      i += 2;
    } else {
      bytes.push(raw[i]);
    }
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array(bytes));
  } catch {
    return text;
  }
}

/** The file name a rule is about, from a file name, a path or a file URL, possibly still in quotes. */
function programName(written: string): string {
  let program = written.trim();
  if (isQuote(program[0])) {
    const q = program[0];
    program = (program.endsWith(q) && program.length > 1 ? program.slice(1, -1) : program.slice(1)).trim();
  }
  const url = fileUrl(program);
  return url === null ? fileName(program) : percentDecoded(fileName(url)).trim();
}

/**
 * One rule from one line: `program.exe`, or `program.exe: text in the window title`.
 * A pasted path is reduced to its file name: in double quotes (Explorer's "Copy as
 * path"), in single quotes (a shell) or as a file URL (a browser). The colon after a
 * drive letter or after `file` is part of the path. Mirrors AppRule::parse in segcap-core.
 */
export function parseRule(text: string): AppRule {
  const line = text.trim();
  let program: string;
  let title: string;
  if (isQuote(line[0])) {
    const end = line.indexOf(line[0], 1);
    program = end < 0 ? line.slice(1) : line.slice(1, end);
    const rest = end < 0 ? "" : line.slice(end + 1).trimStart();
    title = rest.startsWith(":") ? rest.slice(1) : rest;
  } else {
    const url = fileUrl(line);
    let from = url === null ? 0 : line.length - url.length;
    if (/^[a-z]:[\\/]/i.test(line.slice(from))) from += 2;
    const at = line.indexOf(":", from);
    program = at < 0 ? line : line.slice(0, at);
    title = at < 0 ? "" : line.slice(at + 1);
  }
  const exe = programName(program);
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
