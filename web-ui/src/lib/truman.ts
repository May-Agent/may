import type { TrumanModeState } from './types';

/**
 * Truman state to patch after choosing a simulator model, or null when
 * Truman is inactive and only the configured default changes.
 */
export function trumanModelPatchState(
  active: TrumanModeState | null | undefined,
  pendingPrompt: string | null,
  model: string,
): TrumanModeState | null {
  if (pendingPrompt) return { prompt: pendingPrompt, model };
  return active ? { ...active, model } : null;
}
