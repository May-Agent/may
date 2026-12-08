import type { CommandReading, CommandSummary, FileEdit } from './types';

/** Whole-command summary when the entire script reduces to one coherent command. */
export function wholeSummary(reading: CommandReading | null | undefined): CommandSummary | null {
  return reading?.summary ?? null;
}

/** Concise headline for a command reading: pattern summary first, then fast-model fallback title. */
export function readingHeadline(reading: CommandReading | null | undefined): string | null {
  const line = reading?.summary?.line?.trim() || reading?.generatedTitle?.trim() || '';
  return line.length > 0 ? line : null;
}

/** Edited files when the whole script reduces to a file-edit intent. */
export function editFilesOf(reading: CommandReading | null | undefined): FileEdit[] | null {
  const intent = reading?.summary?.intent;
  if (intent?.kind === 'edit' && intent.files.length > 0) {
    return intent.files;
  }
  return null;
}

/**
 * Edited files only when the script performs pure file edits with no auxiliary
 * commands alongside them (safe for approval modals that replace the raw script).
 */
export function pureEditFilesOf(reading: CommandReading | null | undefined): FileEdit[] | null {
  if (reading?.summary?.hasOtherCommands) return null;
  return editFilesOf(reading);
}
