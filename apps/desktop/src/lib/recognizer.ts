import type { LanguageName } from "./types";

/** What Setup knows about the recognizer for one spoken language. */
export type RecognizerState =
  | { language: LanguageName; status: "checking" }
  | { language: LanguageName; status: "installed" }
  | { language: LanguageName; status: "missing"; bytes: number; failed: boolean }
  | { language: LanguageName; status: "downloading"; bytes: number; percent: number };

/** Decimal gigabytes, as the download button shows them. */
export function formatGigabytes(bytes: number): string {
  return `${(bytes / 1e9).toFixed(2)} GB`;
}
