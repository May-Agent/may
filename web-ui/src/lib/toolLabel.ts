import type { TurnToolState } from './stream/reducer';
import { readingHeadline } from './commandReading';
import { searchFetchLabel } from './hostedLabel';

function firstLine(text: string): string {
  const nl = text.indexOf('\n');
  return nl === -1 ? text : text.slice(0, nl);
}

export function pickPrimaryLabel(tool: TurnToolState, fallback: string): string {
  // The backend projects authoritative summary fields from the cumulative
  // tool arguments (`partial-json-fixer` server-side). The frontend never
  // re-parses argumentsRaw to pick a label — that path is bug-prone and
  // got the description/script ordering wrong twice. Trust tool.summary.
  const s = tool.summary ?? {};
  switch (tool.variant) {
    case 'terminal':
    case 'terminal_input':
    case 'terminal_read': {
      // Unsandboxed (`unsafe`) calls always show the model-authored description.
      if (s.unsandboxed && s.description) return s.description;
      const headline = readingHeadline(s.reading);
      if (headline) return headline;
      if (s.description) return s.description;
      if (s.script) return firstLine(s.script);
      return fallback;
    }
    case 'web_search':
    case 'web_fetch':
      return searchFetchLabel(tool.variant, s, fallback) ?? fallback;
    case 'browser': {
      if (s.action && s.target) return `${s.action} ${s.target}`;
      return s.action || s.target || fallback;
    }
    case 'task':
      return s.description || (s.prompt ? firstLine(s.prompt) : fallback);
    default:
      return s.description ?? fallback;
  }
}
