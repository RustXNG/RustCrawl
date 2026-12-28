#!/usr/bin/env node
// Optional SPA renderer hook for RustCrawl (`RUSTCRAWL_RENDERER_CMD="node tools/renderer.mjs"`).
// Usage: node tools/renderer.mjs <url>
// Prints rendered HTML to stdout and aborts private/local sub-requests and WebSockets.

import { lookup } from 'node:dns/promises';
import net from 'node:net';
import { pathToFileURL } from 'node:url';

const MAX_HTML_BYTES = 8 * 1024 * 1024;
const TIMEOUT_MS = 12_000;

function isPrivateV4(ip) {
  const parts = ip.split('.').map(Number);
  if (parts.length !== 4 || parts.some((n) => Number.isNaN(n) || n < 0 || n > 255)) return true;
  const [a, b, c] = parts;
  return (
    a === 0 ||
    a === 10 ||
    a === 127 ||
    a >= 224 ||
    (a === 100 && b >= 64 && b < 128) ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b < 32) ||
    (a === 192 && b === 168) ||
    (a === 192 && b === 0 && (c === 0 || c === 2)) ||
    (a === 192 && b === 88 && c === 99) ||
    (a === 198 && (b === 18 || b === 19)) ||
    (a === 198 && b === 51 && c === 100) ||
    (a === 203 && b === 0 && c === 113)
  );
}

function expandIpv6(ip) {
  let s = ip.toLowerCase();
  const v4Idx = s.lastIndexOf(':');
  if (s.includes('.')) {
    const v4 = s.slice(v4Idx + 1).split('.').map(Number);
    if (v4.length !== 4 || v4.some((n) => Number.isNaN(n) || n < 0 || n > 255)) return null;
    const h1 = ((v4[0] << 8) | v4[1]).toString(16);
    const h2 = ((v4[2] << 8) | v4[3]).toString(16);
    s = `${s.slice(0, v4Idx + 1)}${h1}:${h2}`;
  }
  const halves = s.split('::');
  if (halves.length > 2) return null;
  const left = halves[0] ? halves[0].split(':') : [];
  const right = halves.length === 2 && halves[1] ? halves[1].split(':') : [];
  const fill = halves.length === 2 ? 8 - left.length - right.length : 0;
  if (fill < 0 || (halves.length === 1 && left.length !== 8)) return null;
  const groups = [...left, ...Array(fill).fill('0'), ...right].map((g) => parseInt(g || '0', 16));
  return groups.length === 8 && groups.every((g) => !Number.isNaN(g) && g >= 0 && g <= 0xffff)
    ? groups
    : null;
}

function groupsToV4(hi, lo) {
  return `${(hi >> 8) & 0xff}.${hi & 0xff}.${(lo >> 8) & 0xff}.${lo & 0xff}`;
}

export function isPrivateIp(ip) {
  const kind = net.isIP(ip);
  if (kind === 4) return isPrivateV4(ip);
  if (kind === 6) {
    const g = expandIpv6(ip);
    if (!g) return true;
    const allZero6 = g.slice(0, 6).every((x) => x === 0);
    if (allZero6 && g[6] === 0 && g[7] <= 1) return true; // :: / ::1
    if (allZero6 && (g[6] | g[7]) !== 0) return isPrivateV4(groupsToV4(g[6], g[7])); // ::a.b.c.d
    if (g[0] === 0 && g[1] === 0 && g[2] === 0 && g[3] === 0 && g[4] === 0 && g[5] === 0xffff) {
      return isPrivateV4(groupsToV4(g[6], g[7])); // ::ffff:a.b.c.d
    }
    if (g[0] === 0 && g[1] === 0 && g[2] === 0 && g[3] === 0 && g[4] === 0xffff && g[5] === 0) {
      return true; // SIIT ::ffff:0:0/96
    }
    if (g[0] === 0x0064 && g[1] === 0xff9b && ((g[2] === 0 && g[3] === 0 && g[4] === 0 && g[5] === 0) || g[2] === 1)) {
      return isPrivateV4(groupsToV4(g[6], g[7])); // NAT64 64:ff9b::/96 & 64:ff9b:1::/48
    }
    if (g[0] === 0x2002) return isPrivateV4(groupsToV4(g[1], g[2])); // 6to4
    if ((g[0] & 0xfe00) === 0xfc00) return true; // ULA
    if ((g[0] & 0xffc0) === 0xfe80 || (g[0] & 0xffc0) === 0xfec0) return true; // link/site-local
    if ((g[0] & 0xff00) === 0xff00) return true; // multicast
    if (g[0] === 0x2001 && (g[1] === 0x0db8 || g[1] === 0 || (g[1] & 0xfff0) === 0x0020)) return true;
    if ((g[0] === 0x3fff && (g[1] & 0xf000) === 0) || g[0] === 0x5f00) return true;
    if (g[0] === 0x0100 && g[1] === 0 && g[2] === 0 && g[3] === 0) return true;
    return false;
  }
  return true;
}

async function isPublicUrl(raw) {
  let u;
  try {
    u = new URL(raw);
  } catch {
    return false;
  }
  if (u.protocol !== 'http:' && u.protocol !== 'https:') return false;
  if (u.username || u.password) return false;
  const host = u.hostname.replace(/^\[|\]$/g, '').toLowerCase();
  if (host === 'localhost' || host.endsWith('.localhost')) return false;
  if (net.isIP(host)) return !isPrivateIp(host);
  try {
    const addrs = await lookup(host, { all: true });
    return addrs.length > 0 && addrs.every((a) => !isPrivateIp(a.address));
  } catch {
    return false;
  }
}

async function main() {
  const url = process.argv[2];
  if (!url || !(await isPublicUrl(url))) {
    process.stderr.write('blocked non-public or invalid URL\n');
    process.exit(2);
  }
  let playwright;
  try {
    playwright = await import('playwright');
  } catch {
    process.stderr.write('playwright package not installed; run `npm install playwright`\n');
    process.exit(3);
  }
  const proxyServer =
    process.env.HTTPS_PROXY ||
    process.env.https_proxy ||
    process.env.HTTP_PROXY ||
    process.env.http_proxy ||
    process.env.ALL_PROXY ||
    process.env.all_proxy;
  // Pin all browser traffic inside the egress proxy: no QUIC bypass, no raw-UDP WebRTC leak.
  const launchArgs = proxyServer
    ? ['--disable-quic', '--force-webrtc-ip-handling-policy=disable_non_proxied_udp']
    : [];
  const browser = await playwright.chromium.launch({
    headless: true,
    args: launchArgs,
    ...(proxyServer ? { proxy: { server: proxyServer } } : {}),
  });
  try {
    const ctx = await browser.newContext({
      javaScriptEnabled: true,
      serviceWorkers: 'block',
    });
    await ctx.route('**/*', async (route) => {
      if (await isPublicUrl(route.request().url())) {
        await route.continue();
      } else {
        await route.abort();
      }
    });
    const page = await ctx.newPage();
    // routeWebSocket blocks handshakes before any connection; the event
    // listener is a fallback for Playwright versions without the API.
    if (typeof page.routeWebSocket === 'function') {
      await page.routeWebSocket('**/*', (route) => route.close());
    }
    page.on('websocket', (ws) => ws.close());
    await page.goto(url, { waitUntil: 'domcontentloaded', timeout: TIMEOUT_MS });
    await page.waitForLoadState('networkidle', { timeout: 3_000 }).catch(() => {});
    const html = await page.content();
    const buf = Buffer.from(html, 'utf8');
    if (buf.length > MAX_HTML_BYTES) {
      process.stderr.write('rendered HTML exceeds 8 MiB\n');
      // Return instead of exiting so `finally` still closes the browser.
      process.exitCode = 4;
      return;
    }
    process.stdout.write(buf);
  } finally {
    await browser.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((err) => {
    process.stderr.write(`${err?.message || err}\n`);
    process.exit(1);
  });
}
