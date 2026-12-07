import type { CommandReading, CommandSummary, FileEdit } from './types';

/** Whole-command summary when the entire script reduces to one coherent command. */
export function wholeSummary(reading: CommandReading | null | undefined): CommandSummary | null {
  return reading?.summary ?? null;
}

/** Edited files when the whole script reduces to a file-edit intent. */
export function editFilesOf(reading: CommandReading | null | undefined): FileEdit[] | null {
  const intent = reading?.summary?.intent;
  if (intent?.kind === 'edit' && intent.files.length > 0) {
    return intent.files;
  }
  return null;
}
