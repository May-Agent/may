import { PrismLight as SyntaxHighlighter } from 'react-syntax-highlighter';
import bash from 'react-syntax-highlighter/dist/esm/languages/prism/bash';
import python from 'react-syntax-highlighter/dist/esm/languages/prism/python';
import oneLight from 'react-syntax-highlighter/dist/esm/styles/prism/one-light';
import type { PersistedPermissionRequest } from '../../lib/types';
import { pureEditFilesOf, readingHeadline } from '../../lib/commandReading';
import { CommandReadingView } from '../chat/CommandReadingView';
import { scriptLanguage } from '../chat/ToolCard';

SyntaxHighlighter.registerLanguage('bash', bash);
SyntaxHighlighter.registerLanguage('python', python);

interface PermissionBodyProps {
  request: PersistedPermissionRequest;
  /** Show the raw script instead of the file diff. */
  showScript: boolean;
}

/**
 * What an approval prompt shows of the request: the model-provided description
 * when present (always for `unsafe`), followed by the file diff for a pure
 * whole-command edit (with raw script one toggle away) or the raw script.
 */
export function PermissionBody({ request, showScript }: PermissionBodyProps) {
  const reading = request.reading;
  const description = request.description?.trim() || null;
  if (reading && pureEditFilesOf(reading) !== null && !showScript) {
    return (
      <div className="space-y-1.5">
        {description && (
          <div className="text-xs font-medium text-foreground">{description}</div>
        )}
        <div className="rounded-md border border-border bg-muted/40 px-3 py-2">
          <CommandReadingView reading={reading} />
        </div>
      </div>
    );
  }
  const headline = description ?? (!showScript ? readingHeadline(reading) : null);
  return (
    <div className="space-y-1.5">
      {headline && (
        <div className="text-xs font-medium text-foreground/90">{headline}</div>
      )}
      <div className="rounded-md border border-border bg-muted/40 px-3 py-2 text-xs font-mono max-h-64 overflow-auto scrollbar-thin">
        <SyntaxHighlighter
          language={scriptLanguage(request.interpreter)}
          style={oneLight}
          customStyle={{ background: 'transparent', padding: 0, margin: 0 }}
          codeTagProps={{ style: { background: 'transparent', fontFamily: 'inherit' } }}
          PreTag="div"
        >
          {request.script}
        </SyntaxHighlighter>
      </div>
    </div>
  );
}
