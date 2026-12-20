import type { FlameColor } from "./orb";

/** The flame colour a fresh install and Reset to defaults both use. */
export const DEFAULT_FLAME_COLOR: FlameColor = "indigo";

const FLAME_COLOR_KEY = "voice-agent.flame-color";
const FLAME_COLORS_ALLOWED: readonly FlameColor[] = [
  "indigo",
  "violet",
  "jade",
  "ember",
];

/** Restores the saved flame colour; unknown or missing values fall back to indigo. */
export function loadFlameColor(): FlameColor {
  try {
    const raw = window.localStorage.getItem(FLAME_COLOR_KEY);
    const match = FLAME_COLORS_ALLOWED.find((color) => color === raw);
    if (match !== undefined) {
      return match;
    }
  } catch {
    // Storage may be unavailable; the default applies.
  }
  return DEFAULT_FLAME_COLOR;
}

export function saveFlameColor(color: FlameColor): void {
  try {
    window.localStorage.setItem(FLAME_COLOR_KEY, color);
  } catch {
    // Persisting the flame colour is best effort.
  }
}
