import type { LanguageName } from "./types";

/** The languages one recognizer answer is about; `second` is null for a single language. */
export interface SpokenLanguages {
  language: LanguageName;
  second: LanguageName | null;
}

/** What Setup knows about the recognizer for the spoken languages. */
export type DownloadState =
    | { status: "checking" }
    | { status: "installed" }
    | { status: "missing"; bytes: number; failed: boolean }
    | { status: "downloading"; bytes: number; percent: number }
  ;

export type RecognizerState = SpokenLanguages & DownloadState;
export type AlignerState = DownloadState;

/** The spoken languages as the download texts name them. */
export function spokenName({ language, second }: SpokenLanguages): string {
  return second === null ? language : `${language} and ${second}`;
}

/** Decimal gigabytes, as the download button shows them. */
export function formatGigabytes(bytes: number): string {
  return `${(bytes / 1e9).toFixed(2)} GB`;
}
