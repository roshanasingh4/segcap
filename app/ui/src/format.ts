const HNS = 10_000_000;
const pad = (n: number) => String(n).padStart(2, "0");

/** HH:MM:SS:FF, non-drop. */
export function timecode(hns: number, fps: number): string {
  const f = Math.max(1, Math.round(fps));
  const frames = Math.max(0, Math.floor((hns * f) / HNS));
  const s = Math.floor(frames / f);
  return `${pad(Math.floor(s / 3600))}:${pad(Math.floor(s / 60) % 60)}:${pad(s % 60)}:${pad(frames % f)}`;
}

export function bytes(n: number): string {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = Math.max(0, n);
  while (v >= 1000 && i < u.length - 1) {
    v /= 1000;
    i++;
  }
  return `${v.toFixed(i === 0 ? 0 : v < 10 ? 1 : 0)} ${u[i]}`;
}

export const rate = (bps: number): string => `${bytes(bps)}/s`;

export function duration(hns: number): string {
  const t = Math.round(hns / HNS);
  const h = Math.floor(t / 3600);
  const m = Math.floor(t / 60) % 60;
  if (h) return `${h} h ${pad(m)} min`;
  if (m) return `${m} min ${pad(t % 60)} s`;
  return `${t % 60} s`;
}

const dateFmt = new Intl.DateTimeFormat(undefined, { weekday: "short", hour: "2-digit", minute: "2-digit" });
export const when = (iso: string): string => dateFmt.format(new Date(iso));

const stampFmt = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
/** A date and time from Unix seconds. */
export const stamp = (unix: number): string => stampFmt.format(new Date(unix * 1000));

export const plural = (n: number, one: string, many = `${one}s`): string => `${n} ${n === 1 ? one : many}`;
