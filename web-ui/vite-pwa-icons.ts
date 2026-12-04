import { readFileSync } from 'node:fs';
import { Resvg } from '@resvg/resvg-js';
import type { Plugin } from 'vite';

export interface PwaAsset {
  fileName: string;
  contentType: string;
  source: Uint8Array | string;
}

const DARK_FAVICON_STYLE =
  '<style>@media (prefers-color-scheme: dark) { #silhouette, #whiskers { fill: #F0F6FC; } #pupils, #nose { fill: #0D1117; } }</style>';

/**
 * Injects a `prefers-color-scheme: dark` stylesheet into the May cat SVG so
 * browser tabs stay legible on both light and dark chrome.
 */
export function buildThemedFaviconSvg(logoSvg: string): string {
  const openTagEnd = logoSvg.indexOf('>');
  if (!logoSvg.trimStart().startsWith('<svg') || openTagEnd === -1) {
    throw new Error('assets/logo.svg does not start with a valid <svg> root element');
  }
  return `${logoSvg.slice(0, openTagEnd + 1)}\n  ${DARK_FAVICON_STYLE}${logoSvg.slice(openTagEnd + 1)}`;
}

/**
 * Wraps the SVG artwork onto a solid square canvas with centered scaling for
 * raster app icons (standard, Apple touch, and maskable safe-zone icons).
 */
export function buildFramedIconSvg(logoSvg: string, scale: number, background: string): string {
  const openTagEnd = logoSvg.indexOf('>');
  const closeTagStart = logoSvg.lastIndexOf('</svg>');
  if (!logoSvg.trimStart().startsWith('<svg') || openTagEnd === -1 || closeTagStart === -1) {
    throw new Error('assets/logo.svg does not contain a valid <svg>...</svg> element');
  }
  const inner = logoSvg.slice(openTagEnd + 1, closeTagStart);
  const offset = ((1 - scale) * 256) / 2;
  return [
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" width="256" height="256">',
    `  <rect width="256" height="256" fill="${background}"/>`,
    `  <g transform="translate(${offset.toFixed(2)} ${offset.toFixed(2)}) scale(${scale})">`,
    inner,
    '  </g>',
    '</svg>',
  ].join('\n');
}

function renderPng(svg: string, size: number): Uint8Array {
  const resvg = new Resvg(svg, {
    fitTo: { mode: 'width', value: size },
  });
  return resvg.render().asPng();
}

/**
 * Produces the favicon SVG and raster PWA/Apple icons from the single source
 * `assets/logo.svg` without checking generated binaries into git.
 */
export function generatePwaAssets(logoSvg: string): PwaAsset[] {
  const standardIconSvg = buildFramedIconSvg(logoSvg, 0.88, '#FFFFFF');
  // W3C maskable icons guarantee a central 80% diameter safe circle; 0.78 keeps
  // the cat's ears, paws, and tail tip comfortably inside every platform mask.
  const maskableIconSvg = buildFramedIconSvg(logoSvg, 0.78, '#FFFFFF');

  return [
    {
      fileName: 'favicon.svg',
      contentType: 'image/svg+xml; charset=utf-8',
      source: buildThemedFaviconSvg(logoSvg),
    },
    {
      fileName: 'icon-192.png',
      contentType: 'image/png',
      source: renderPng(standardIconSvg, 192),
    },
    {
      fileName: 'icon-512.png',
      contentType: 'image/png',
      source: renderPng(standardIconSvg, 512),
    },
    {
      fileName: 'icon-maskable-512.png',
      contentType: 'image/png',
      source: renderPng(maskableIconSvg, 512),
    },
    {
      fileName: 'apple-touch-icon.png',
      contentType: 'image/png',
      source: renderPng(standardIconSvg, 180),
    },
  ];
}

export function pwaIconsPlugin(logoPath: string): Plugin {
  let cachedSource: string | null = null;
  let cachedAssets: Map<string, PwaAsset> = new Map();

  function loadAssets(): Map<string, PwaAsset> {
    const raw = readFileSync(logoPath, 'utf8');
    if (raw !== cachedSource) {
      cachedSource = raw;
      cachedAssets = new Map(
        generatePwaAssets(raw).map((asset) => [`/${asset.fileName}`, asset]),
      );
    }
    return cachedAssets;
  }

  return {
    name: 'may-pwa-icons',
    configureServer(server) {
      server.watcher.add(logoPath);
      server.middlewares.use((req, res, next) => {
        const pathname = req.url?.split('?')[0];
        if (!pathname) {
          next();
          return;
        }
        const asset = loadAssets().get(pathname);
        if (!asset) {
          next();
          return;
        }
        res.statusCode = 200;
        res.setHeader('Content-Type', asset.contentType);
        res.setHeader('Cache-Control', 'no-cache');
        res.end(asset.source);
      });
    },
    generateBundle() {
      for (const asset of loadAssets().values()) {
        this.emitFile({
          type: 'asset',
          fileName: asset.fileName,
          source: asset.source,
        });
      }
    },
  };
}
