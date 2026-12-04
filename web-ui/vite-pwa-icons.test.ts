import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { buildThemedFaviconSvg, generatePwaAssets } from './vite-pwa-icons';

const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

function readPngDimensions(bytes: Uint8Array): { width: number; height: number } {
  for (let i = 0; i < PNG_SIGNATURE.length; i += 1) {
    expect(bytes[i]).toBe(PNG_SIGNATURE[i]);
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  return {
    width: view.getUint32(16, false),
    height: view.getUint32(20, false),
  };
}

describe('PWA icon generator', () => {
  const logoSvg = readFileSync(new URL('../assets/logo.svg', import.meta.url), 'utf8');

  test('buildThemedFaviconSvg injects dark-mode rules while keeping source artwork', () => {
    const favicon = buildThemedFaviconSvg(logoSvg);
    expect(favicon).toContain('@media (prefers-color-scheme: dark)');
    expect(favicon).toContain('#silhouette, #whiskers { fill: #F0F6FC; }');
    expect(favicon).toContain('fill="#FAD626"');
  });

  test('generatePwaAssets emits favicon.svg and exact-size PNG icons', () => {
    const assets = new Map(generatePwaAssets(logoSvg).map((asset) => [asset.fileName, asset]));

    expect([...assets.keys()].sort()).toEqual([
      'apple-touch-icon.png',
      'favicon.svg',
      'icon-192.png',
      'icon-512.png',
      'icon-maskable-512.png',
    ]);

    expect(typeof assets.get('favicon.svg')?.source).toBe('string');

    for (const [fileName, expectedSize] of [
      ['icon-192.png', 192],
      ['icon-512.png', 512],
      ['icon-maskable-512.png', 512],
      ['apple-touch-icon.png', 180],
    ] as const) {
      const source = assets.get(fileName)?.source;
      expect(source).toBeInstanceOf(Uint8Array);
      expect(readPngDimensions(source as Uint8Array)).toEqual({
        width: expectedSize,
        height: expectedSize,
      });
    }
  });
});
