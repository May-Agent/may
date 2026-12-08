import { afterEach, describe, expect, mock, test } from 'bun:test';
import {
  DEFAULT_CACHE_LIFETIME,
  addAllowedLogin,
  withAllowedLogins,
  setFullConfig,
  withCacheLifetime,
  withCompactionModel,
  type UiFullConfig,
  type UiProviderConfig,
} from './config';

const originalFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = originalFetch;
});

function makeProvider(): UiProviderConfig {
  return {
    id: 'chatgpt',
    providerType: 'chatgpt',
    hasApiKey: false,
    baseUrl: null,
    displayName: null,
    enabled: true,
    nativeTools: { webSearch: true, webFetch: false },
    cacheLifetime: DEFAULT_CACHE_LIFETIME,
  };
}

function makeConfig(): UiFullConfig {
  return {
    providers: [makeProvider()],
    models: {
      advanced: [],
      balanced: [],
      fast: [],
      imageGeneration: [],
    },
    preferences: {
      warnOnModelChange: true,
      showTokenUsage: true,
      showDecodeSpeed: true,
      toolDescriptionMode: 'pattern_with_fast_fallback',
      networkPolicyMode: 'disabled',
      networkPolicyHosts: [],
    },
    appearance: { font: 'Inter', theme: 'system' },
    lastModel: null,
    maxIterations: 0,
    browser: {
      enabled: false,
      backend: 'managed',
      port: 39222,
      remoteCdpEndpoint: null,
      screencastJpegQuality: 80,
      encoderInitialBitrateKbps: 4000,
      screencastMaxWidth: 1920,
      screencastMaxHeight: 1200,
      everyNthFrame: 2,
      stealthEnabled: true,
      systemProfile: null,
    },
    remoteAccess: {
      enabled: false,
      tailscaleBinary: 'tailscale',
      httpsPort: 443,
      allowLocalEnvironment: false,
      funnel: false,
      funnelPort: 443,
      webhookMaxBodyBytes: 10485760,
      allowedLogins: [],
    },
    sandbox: { commandPriority: 'low', jobPoolSize: 6 },
    stream: { codec: 'auto' },
  };
}

describe('setFullConfig', () => {
  test('posts provider nativeTools and chatgpt type unchanged', async () => {
    let capturedBody: unknown;
    let capturedUrl: unknown;
    globalThis.fetch = mock(async (input: RequestInfo | URL, init?: RequestInit) => {
      capturedUrl = input;
      capturedBody = JSON.parse(init?.body as string);
      return new Response('{}', { status: 200 });
    }) as unknown as typeof fetch;

    await setFullConfig(makeConfig());

    expect(capturedUrl).toBe('/api/config/full');
    const body = capturedBody as { providers: Array<Record<string, unknown>> };
    expect(body.providers).toHaveLength(1);
    expect(body.providers[0].providerType).toBe('chatgpt');
    expect(body.providers[0].nativeTools).toEqual({
      webSearch: true,
      webFetch: false,
    });
  });
});

describe('cache lifetime and compaction model saves', () => {
  async function savedBody(full: UiFullConfig) {
    let captured: unknown;
    globalThis.fetch = mock(async (_input: RequestInfo | URL, init?: RequestInit) => {
      captured = JSON.parse(init?.body as string);
      return new Response('{}', { status: 200 });
    }) as unknown as typeof fetch;
    await setFullConfig(full);
    return captured as {
      providers: Array<{ cacheLifetime: string }>;
      models: { compactionModel?: string | null };
    };
  }

  test('posts the default, a duration and permanent unchanged', async () => {
    const base = makeConfig();
    expect((await savedBody(base)).providers[0].cacheLifetime).toBe('1h');
    expect(
      (await savedBody(withCacheLifetime(base, 'chatgpt', '90m'))).providers[0].cacheLifetime,
    ).toBe('90m');
    expect(
      (await savedBody(withCacheLifetime(base, 'chatgpt', 'permanent'))).providers[0].cacheLifetime,
    ).toBe('permanent');
  });

  test('posts the compaction model and clears it with null', async () => {
    const base = makeConfig();
    const set = await savedBody(withCompactionModel(base, 'chatgpt::gpt-5-mini'));
    expect(set.models.compactionModel).toBe('chatgpt::gpt-5-mini');
    const cleared = await savedBody(withCompactionModel(base, null));
    expect(cleared.models.compactionModel).toBeNull();
  });
});

describe('remote-access allow-list', () => {
  test('addAllowedLogin trims, ignores blanks and exact duplicates', () => {
    const base = ['a@x.com'];
    expect(addAllowedLogin(base, '  b@x.com ')).toEqual(['a@x.com', 'b@x.com']);
    expect(addAllowedLogin(base, 'a@x.com')).toBe(base);
    expect(addAllowedLogin(base, '   ')).toBe(base);
  });

  test('posts allowedLogins, including an empty list', async () => {
    let captured: unknown;
    globalThis.fetch = mock(async (_input: RequestInfo | URL, init?: RequestInit) => {
      captured = JSON.parse(init?.body as string);
      return new Response('{}', { status: 200 });
    }) as unknown as typeof fetch;
    type Body = { remoteAccess: { allowedLogins: string[]; httpsPort: number } };

    await setFullConfig(withAllowedLogins(makeConfig(), ['a@x.com', 'b@x.com']));
    expect((captured as Body).remoteAccess.allowedLogins).toEqual(['a@x.com', 'b@x.com']);
    expect((captured as Body).remoteAccess.httpsPort).toBe(443);

    await setFullConfig(withAllowedLogins(makeConfig(), []));
    expect((captured as Body).remoteAccess.allowedLogins).toEqual([]);
  });
});
