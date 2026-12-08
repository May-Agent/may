import { describe, expect, test } from 'bun:test';
import type { TurnToolState } from '../../lib/stream/reducer';
import type { CommandReading, ToolSummary } from '../../lib/types';
import { pickPrimaryLabel } from '../../lib/toolLabel';

function fakeTool(summary: ToolSummary): TurnToolState {
  return {
    id: 'c1',
    name: 'terminal',
    variant: 'terminal',
    argumentsRaw: '',
    summary,
    status: 'streaming',
    seq: 0,
  };
}

describe('pickPrimaryLabel — terminal variant', () => {
  test('whole-command reading summary wins over model description', () => {
    const reading: CommandReading = {
      steps: [
        {
          link: 'start',
          line: 'Search for "foo" in src',
          intent: { kind: 'search', tool: 'rg', pattern: 'foo', paths: ['src'] },
        },
        { link: 'pipe', line: 'head -20', intent: { kind: 'unknown', source: 'head -20' } },
      ],
      summary: {
        line: 'Search for "foo" in src',
        intent: { kind: 'search', tool: 'rg', pattern: 'foo', paths: ['src'] },
      },
    };
    const t = fakeTool({
      description: 'Search codebase',
      script: 'rg foo src | head -20',
      reading,
    });
    expect(pickPrimaryLabel(t, 'Running')).toBe('Search for "foo" in src');
  });

  test('compound script without whole-command summary keeps model description', () => {
    const reading: CommandReading = {
      steps: [
        {
          link: 'start',
          line: 'Run git log',
          intent: { kind: 'git', subcommand: 'log' },
        },
        { link: 'then', line: 'echo done', intent: { kind: 'unknown', source: 'echo done' } },
      ],
      summary: null,
    };
    const t = fakeTool({
      description: 'Inspect git history',
      script: 'git log -5; echo done',
      reading,
    });
    expect(pickPrimaryLabel(t, 'Running')).toBe('Inspect git history');
  });

  test('description wins once present', () => {
    const t = fakeTool({ description: 'Check time', script: 'date' });
    expect(pickPrimaryLabel(t, 'Running')).toBe('Check time');
  });

  test('description keeps winning across the streaming lifetime', () => {
    const frames: ToolSummary[] = [
      {},
      { description: 'Get' },
      { description: 'Get current time' },
      { description: 'Get current time', script: 'date' },
      { description: 'Get current time', script: 'date +%s' },
    ];
    const labels = frames.map((summary) =>
      pickPrimaryLabel(fakeTool(summary), 'Running a task'),
    );
    expect(labels[0]).toBe('Running a task');
    expect(labels[1]).toBe('Get');
    expect(labels[2]).toBe('Get current time');
    expect(labels[3]).toBe('Get current time');
    expect(labels[4]).toBe('Get current time');
    expect(labels).not.toContain('date');
    expect(labels).not.toContain('date +%s');
  });

  test('falls back to first line of script when description is absent', () => {
    const t = fakeTool({ script: 'set -e\ndate +%s' });
    expect(pickPrimaryLabel(t, 'Running')).toBe('set -e');
  });

  test('falls back to variant label when summary is empty', () => {
    const t = fakeTool({});
    expect(pickPrimaryLabel(t, 'Running a task')).toBe('Running a task');
  });

  test('unsandboxed call always displays model description over pattern summary', () => {
    const reading: CommandReading = {
      steps: [
        {
          link: 'start',
          line: 'Run cargo test',
          intent: { kind: 'build', tool: 'cargo', subcommand: 'test' },
        },
      ],
      summary: {
        line: 'Run cargo test',
        intent: { kind: 'build', tool: 'cargo', subcommand: 'test' },
      },
    };
    const t = fakeTool({
      description: 'Run integration tests against local Docker daemon',
      script: 'cargo test',
      reading,
      unsandboxed: true,
    });
    expect(pickPrimaryLabel(t, 'Running')).toBe(
      'Run integration tests against local Docker daemon',
    );
  });

  test('fast-model generatedTitle displays when pattern summary is absent', () => {
    const reading: CommandReading = {
      steps: [{ link: 'start', line: 'custom-script', intent: { kind: 'unknown', source: 'custom-script' } }],
      summary: null,
      generatedTitle: 'Sync release metadata',
    };
    const t = fakeTool({ script: 'custom-script', reading });
    expect(pickPrimaryLabel(t, 'Running')).toBe('Sync release metadata');
  });
});
