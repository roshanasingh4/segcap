/**
 * The segcap mark: a strip of tape cells with one honest gap, and the tally
 * lamp. Same drawing as app/src-tauri/icons/mark.svg.
 */
export const MARK_SVG = `<svg class="mark" viewBox="0 0 64 64" aria-hidden="true" focusable="false">
  <rect class="mark-ground" width="64" height="64" rx="14" fill="#1b2129"/>
  <rect x="9" y="26" width="10" height="20" fill="#7fa2f7"/>
  <rect x="21" y="26" width="10" height="20" fill="#7fa2f7"/>
  <path d="M33 26h10v20H33z" fill="none" stroke="#7fa2f7" stroke-width="2" stroke-dasharray="3 3" opacity=".7"/>
  <rect x="45" y="26" width="10" height="20" fill="#7fa2f7"/>
  <circle cx="50" cy="15" r="5" fill="#ff5a4e"/>
</svg>`;
