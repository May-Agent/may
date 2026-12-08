import { describe, expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import type { CommandReading, PersistedPermissionRequest } from '../../lib/types';
import { PermissionBody } from '../interactions/PermissionBody';
import { editFilesOf, wholeSummary } from '../../lib/commandReading';
import { CommandReadingView } from './CommandReadingView';

// Readings as the daemon serializes them (`command_reading` in the Rust crate).
const editIntent = {
  kind: 'edit' as const,
  files: [
    {
      path: 'src/a.rs',
      change: {
        kind: 'update' as const,
        hunks: [
          {
            anchor: 'fn main',
            lines: [
              { op: 'context' as const, text: 'keep', old: 1, new: 1 },
              { op: 'removed' as const, text: 'old line', old: 2 },
              { op: 'added' as const, text: 'new line', new: 2 },
            ],
          },
        ],
      },
    },
    {
      path: 'b.txt',
      change: { kind: 'add' as const, lines: [{ op: 'added' as const, text: 'one', new: 1 }] },
    },
  ],
};

const edit: CommandReading = {
  steps: [{ link: 'start', line: 'Edit 2 files', intent: editIntent }],
  summary: { line: 'Edit 2 files', intent: editIntent },
};

const searchIntent = {
  kind: 'search' as const,
  tool: 'rg',
  pattern: 'fn main',
  paths: ['src'],
};

const search: CommandReading = {
  steps: [
    { link: 'start', line: 'Search for "fn main" in src', intent: searchIntent },
    { link: 'pipe', line: 'head -20', intent: { kind: 'unknown', source: 'head -20' } },
  ],
  summary: { line: 'Search for "fn main" in src', intent: searchIntent },
};

const compound: CommandReading = {
  steps: [
    { link: 'start', line: 'Search for "fn main" in src', intent: searchIntent },
    { link: 'pipe', line: 'wc -l', intent: { kind: 'unknown', source: 'wc -l' } },
    {
      link: 'and',
      line: 'Run cargo test',
      intent: { kind: 'build', tool: 'cargo', subcommand: 'test' },
    },
  ],
  summary: null,
};

const unrecognised: CommandReading = {
  steps: [{ link: 'start', line: 'echo hi', intent: { kind: 'unknown', source: 'echo hi' } }],
  summary: null,
};

const html = (reading: CommandReading) => renderToStaticMarkup(<CommandReadingView reading={reading} />);

describe('CommandReadingView', () => {
  test('an edit shows each file with a line-numbered diff and no link markers', () => {
    const markup = html(edit);
    const plain = markup.replace(/<[^>]+>/g, '');
    expect(plain).toContain('Edited src/a.rs');
    expect(plain).toContain('Created b.txt');
    expect(markup).toContain('@@ fn main');
    expect(markup).toContain('old line');
    expect(markup).toContain('data-op="removed"');
    expect(markup).toContain('data-op="added"');
    expect(markup).toContain('>2</span><span');
    expect(markup).toContain('>new line<');
    expect(plain).not.toContain('&&');
    expect(plain).not.toContain('| $');
  });

  test('a deleted file shows Deleted <path>', () => {
    const deletedIntent = {
      kind: 'edit' as const,
      files: [{ path: 'stale.txt', change: { kind: 'delete' as const } }],
    };
    const deleted: CommandReading = {
      steps: [{ link: 'start', line: 'Delete stale.txt', intent: deletedIntent }],
      summary: { line: 'Delete stale.txt', intent: deletedIntent },
    };
    const plain = html(deleted).replace(/<[^>]+>/g, '');
    expect(plain).toContain('Deleted stale.txt');
    expect(plain).not.toContain('Delete stale.txt');
  });

  test('non-edit and compound readings do not render step-by-step lists', () => {
    expect(html(search)).toBe('');
    expect(html(compound)).toBe('');
    expect(html(unrecognised)).toBe('');
  });

  test('helpers recognise only whole-command summaries and edits', () => {
    expect(wholeSummary(search)?.line).toBe('Search for "fn main" in src');
    expect(editFilesOf(search)).toBeNull();
    expect(editFilesOf(edit)).toHaveLength(2);
    expect(wholeSummary(compound)).toBeNull();
    expect(wholeSummary(unrecognised)).toBeNull();
    expect(wholeSummary(undefined)).toBeNull();
  });
});

describe('PermissionBody', () => {
  const request: PersistedPermissionRequest = {
    id: 'p1',
    mode: 'unsafe',
    script: "apply_patch <<'P'\n*** Begin Patch\n...\nP",
    reading: edit,
  };

  test('an approval for an edit shows the file and diff', () => {
    const markup = renderToStaticMarkup(<PermissionBody request={request} showScript={false} />);
    const plain = markup.replace(/<[^>]+>/g, '');
    expect(plain).toContain('Edited src/a.rs');
    expect(markup).toContain('old line');
    expect(markup).not.toContain('*** Begin Patch');
  });

  test('the raw script is one step away', () => {
    const markup = renderToStaticMarkup(<PermissionBody request={request} showScript />);
    expect(markup).toContain('*** Begin Patch');
    expect(markup.replace(/<[^>]+>/g, '')).not.toContain('Edited src/a.rs');
  });

  test('a whole-command search shows its single-line summary above the raw script', () => {
    const markup = renderToStaticMarkup(
      <PermissionBody
        request={{ ...request, script: 'rg -n "fn main" src | head -20', reading: search }}
        showScript={false}
      />,
    );
    const plain = markup.replace(/<[^>]+>/g, '');
    expect(plain).toContain('Search for &quot;fn main&quot; in src');
    expect(plain).toContain('rg -n &quot;fn main&quot; src | head -20');
    expect(plain).not.toContain('| $ head');
  });

  test('a compound or unrecognised script shows the raw script without step markers', () => {
    const markup = renderToStaticMarkup(
      <PermissionBody
        request={{ ...request, script: 'rg -n "fn main" src | wc -l && cargo test', reading: compound }}
        showScript={false}
      />,
    );
    const plain = markup.replace(/<[^>]+>/g, '');
    expect(plain).toContain('rg -n &quot;fn main&quot; src | wc -l &amp;&amp; cargo test');
    expect(plain).not.toContain('$ wc -l');
  });

  test('unsafe approval displays the model-provided description and shows raw script when auxiliary commands ran', () => {
    const editWithAux: CommandReading = {
      ...edit,
      summary: {
        ...edit.summary!,
        hasOtherCommands: true,
      },
    };
    const markup = renderToStaticMarkup(
      <PermissionBody
        request={{
          ...request,
          description: 'Write rescue README and inspect patch headers',
          script: 'cat bases.txt\ncat > README.md <<EOF\nhi\nEOF',
          reading: editWithAux,
        }}
        showScript={false}
      />,
    );
    const plain = markup.replace(/<[^>]+>/g, '');
    expect(plain).toContain('Write rescue README and inspect patch headers');
    expect(plain).toContain('cat bases.txt');
  });
});
