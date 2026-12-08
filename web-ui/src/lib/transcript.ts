import type { ApiAttachment, ApiMessage, CommandCard, CommandReading, ToolSummary } from './types';

export interface TranscriptEntry {
  kind: string;
  id: string;
  timestamp?: string | null;
  text?: string;
  content?: string;
  attachments?: ApiAttachment[];
  thinking?: string | null;
  translation?: ApiMessage['translation'];
  stats?: ApiMessage['stats'];
  callId?: string;
  name?: string;
  arguments?: string;
  status?: string;
  result?: unknown;
  /** How the daemon read a terminal call's script. */
  reading?: CommandReading | null;
  /** The card of a call that ran one of May's commands. */
  card?: CommandCard | null;
  interaction?: string;
}

function inferVariant(name?: string): string {
  switch (name) {
    case 'websearch': return 'web_search';
    case 'webfetch': return 'web_fetch';
    case 'terminal': case 'terminal_input':
    case 'terminal_read': case 'browser': case 'web_search':
    case 'web_fetch': case 'ask': case 'session': case 'task':
      return name!;
    default: return 'generic';
  }
}

export interface TranscriptPage {
  entries: TranscriptEntry[];
  hasMore: boolean;
  cursor: string;
}

/** Fold transcript entries into the ApiMessage render model, mirroring the
 * daemon's old map_db_messages: tool calls fold onto the nearest assistant
 * within a user-bounded turn (trailing tools attach to the last assistant);
 * interactions, hiddenContext, recap and system rows are skipped. */
export function foldTranscript(entries: TranscriptEntry[]): ApiMessage[] {
  const out: ApiMessage[] = [];
  let pendingTools: Record<string, unknown>[] = [];
  let lastAssistant = -1;
  let seq = 0;

  const flush = () => {
    if (pendingTools.length === 0) return;
    if (lastAssistant >= 0) {
      const msg = out[lastAssistant];
      msg.toolEvent = [...(Array.isArray(msg.toolEvent) ? msg.toolEvent : []), ...pendingTools];
    }
    pendingTools = [];
    seq = 0;
  };

  for (const entry of entries) {
    switch (entry.kind) {
      case 'user':
        flush();
        lastAssistant = -1;
        out.push({
          id: `msg-${entry.id}`,
          role: 'user',
          content: entry.text ?? '',
          attachments: entry.attachments ?? [],
          timestamp: entry.timestamp ?? '',
        });
        break;
      case 'assistant': {
        const msg: ApiMessage = {
          id: `msg-${entry.id}`,
          role: 'assistant',
          content: entry.text ?? '',
          thinking: entry.thinking ?? undefined,
          translation: entry.translation ?? undefined,
          stats: entry.stats ?? undefined,
          timestamp: entry.timestamp ?? '',
          toolEvent: pendingTools.length > 0 ? pendingTools : undefined,
        };
        pendingTools = [];
        seq = 0;
        out.push(msg);
        lastAssistant = out.length - 1;
        break;
      }
      case 'toolCall': {
        const summary: ToolSummary = {};
        if (entry.reading) summary.reading = entry.reading;
        if (entry.card) summary.card = entry.card;
        if (typeof entry.arguments === 'string' && entry.arguments.trim().length > 0) {
          try {
            const parsed = JSON.parse(entry.arguments) as Record<string, unknown>;
            if (typeof parsed.description === 'string' && parsed.description) {
              summary.description = parsed.description;
            }
            if (typeof parsed.script === 'string' && parsed.script) {
              summary.script = parsed.script;
            }
            if (parsed.sandbox === 'unsandboxed') {
              summary.unsandboxed = true;
            }
            if (typeof parsed.interpreter === 'string' && parsed.interpreter) {
              summary.interpreter = parsed.interpreter;
            }
          } catch {
            // Keep unparseable persisted arguments untouched.
          }
        }
        pendingTools.push({
          stage: 'start',
          id: entry.callId,
          name: entry.name,
          variant: inferVariant(entry.name),
          arguments: entry.arguments,
          summary: Object.keys(summary).length > 0 ? summary : undefined,
          seq: seq++,
        });
        if (entry.status !== 'running') {
          pendingTools.push({
            stage: 'end',
            id: entry.callId,
            name: entry.name,
            variant: inferVariant(entry.name),
            result:
              entry.status === 'stopped'
                ? { kind: 'text', text: 'Stopped by the user before it finished.' }
                : entry.result,
            seq: seq++,
          });
        }
        break;
      }
      default:
        break; // interaction*, hiddenContext, recap, system — skipped as before
    }
  }
  flush();
  return out;
}

/**
 * `messages` with the card of the terminal call `callId` replaced: the
 * summary of the call's start event carries it. Messages without the call
 * are returned as they were.
 */
export function withToolCard(
  messages: ApiMessage[],
  callId: string,
  card: CommandCard | null,
): ApiMessage[] {
  return messages.map((message) => {
    if (!Array.isArray(message.toolEvent)) return message;
    const events = message.toolEvent as Record<string, unknown>[];
    if (!events.some((event) => event.stage === 'start' && event.id === callId)) return message;
    return {
      ...message,
      toolEvent: events.map((event) =>
        event.stage === 'start' && event.id === callId
          ? { ...event, summary: { ...(event.summary as object | undefined), card } }
          : event,
      ),
    };
  });
}

/**
 * `messages` with the reading of the terminal call `callId` replaced (for
 * example when the fast model asynchronously finishes generating a title).
 */
export function withToolReading(
  messages: ApiMessage[],
  callId: string,
  reading: CommandReading,
): ApiMessage[] {
  return messages.map((message) => {
    if (!Array.isArray(message.toolEvent)) return message;
    const events = message.toolEvent as Record<string, unknown>[];
    if (!events.some((event) => event.stage === 'start' && event.id === callId)) return message;
    return {
      ...message,
      toolEvent: events.map((event) =>
        event.stage === 'start' && event.id === callId
          ? { ...event, summary: { ...(event.summary as object | undefined), reading } }
          : event,
      ),
    };
  });
}
