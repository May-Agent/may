import { describe, expect, test } from 'bun:test';
import { trumanModelPatchState } from './truman';

describe('truman model selection', () => {
  test('a pending prompt activates Truman without a session effort override', () => {
    expect(trumanModelPatchState(null, 'A simulated world', 'openai::gpt-5')).toEqual({
      prompt: 'A simulated world',
      model: 'openai::gpt-5',
    });
  });

  test('an active session keeps its premise and effort while switching model', () => {
    expect(
      trumanModelPatchState(
        { prompt: 'A simulated world', model: 'anthropic::claude-test', effort: 'high' },
        null,
        'openai::gpt-5',
      ),
    ).toEqual({
      prompt: 'A simulated world',
      model: 'openai::gpt-5',
      effort: 'high',
    });
  });

  test('an inactive session changes only the configured default', () => {
    expect(trumanModelPatchState(null, null, 'openai::gpt-5')).toBeNull();
  });
});
