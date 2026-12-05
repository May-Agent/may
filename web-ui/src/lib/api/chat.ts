import type { ChatRequestPayload, SessionRuntimeSummary } from '../types';
import { ApiError } from './client';
import { markAuthRequired } from '../stores/authGate';

/** Start a turn; it streams through the session's event stream. */
export async function sendMessage(payload: ChatRequestPayload): Promise<void> {
  const res = await fetch(`/api/sessions/${encodeURIComponent(payload.sessionId)}/turns`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    if (res.status === 401) markAuthRequired();
    const message = await res.text().catch(() => '');
    throw new ApiError(
      res.status === 409 ? 'bad_request' : 'internal_error',
      message || `send failed: ${res.status}`,
      res.status,
    );
  }
}

export async function enqueueMessage(
  payload: ChatRequestPayload,
): Promise<SessionRuntimeSummary | null> {
  const res = await fetch(`/api/sessions/${encodeURIComponent(payload.sessionId)}/turns`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    if (res.status === 401) markAuthRequired();
    throw new ApiError('internal_error', 'enqueue failed', res.status);
  }
  return (await res.json().catch(() => null)) as SessionRuntimeSummary | null;
}

/**
 * Remove a pending queue/steer entry before the model consumes it.
 * Returns `null` when the entry was already claimed (`404`).
 */
export async function removeQueueEntry(
  sessionId: string,
  entryId: number,
): Promise<SessionRuntimeSummary | null> {
  const res = await fetch(
    `/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(String(entryId))}`,
    { method: 'DELETE' },
  );
  if (res.status === 404) return null;
  if (!res.ok) {
    if (res.status === 401) markAuthRequired();
    throw new ApiError('internal_error', 'withdraw failed', res.status);
  }
  return (await res.json()) as SessionRuntimeSummary;
}

export async function stopSession(sessionId: string): Promise<void> {
  const res = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/turns/current`, {
    method: 'DELETE',
  });
  if (!res.ok) throw new ApiError('internal_error', 'stop failed', res.status);
}
