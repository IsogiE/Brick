import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import vm from 'node:vm';

const origin = 'https://brick.example';
const worker = await readFile(new URL('../src/stream_player/twitch_vod_worker.js', import.meta.url), 'utf8');
const script = (await readFile(new URL('../src/stream_player/twitch_vod.js', import.meta.url), 'utf8'))
  .replaceAll('__BRICK_WRAPPER_ORIGIN__', JSON.stringify(origin))
  .replaceAll('__BRICK_TWITCH_VOD_WORKER__', JSON.stringify(worker));

// Runs the frame script and returns the source of the worker Twitch would start.
async function frame({ frameOrigin = 'https://player.twitch.tv', search = '?video=v123&parent=brick.example',
  ancestors = [origin], nested = false } = {}) {
  const blobs = new Map();
  let started = null;
  class BaseWorker { constructor(url) { started = url; } }
  const top = {};
  const context = vm.createContext({
    location: { origin: frameOrigin, search, ancestorOrigins: ancestors }, URLSearchParams, Blob,
    URL: { createObjectURL: blob => { const id = `blob:${blobs.size}`; blobs.set(id, blob); return id; } },
    XMLHttpRequest: class { open(_, url) { this.url = url; } overrideMimeType() {} send() { this.responseText = `/* twitch worker ${this.url} */`; } },
    Worker: BaseWorker,
  });
  context.window = context;
  context.top = top;
  context.parent = nested ? {} : top;
  vm.runInContext(script, context);
  if (context.Worker === BaseWorker) return null;
  new context.Worker('https://player.twitch.tv/worker.js');
  return blobs.get(started).text();
}

// Runs the worker source with a fake network and returns its fetch.
function workerFetch(source, routes) {
  const requests = [];
  const context = vm.createContext({ Response, Headers, URL, Request, console: { log() {} } });
  context.self = context;
  context.fetch = async (input, opt) => {
    const url = String(input);
    requests.push(url);
    for (const [prefix, answer] of routes) if (url.startsWith(prefix)) return answer(url, opt);
    return new Response('', { status: 404 });
  };
  vm.runInContext(source, context);
  return { fetch: context.self.fetch, requests };
}

const gql = () => new Response(JSON.stringify({ data: { video: {
  broadcastType: 'ARCHIVE', createdAt: '2026-12-10T18:00:00Z',
  seekPreviewsURL: 'https://d1m7jfoe9zdc1j.cloudfront.net/abc_brick_123_1/storyboards/123-info.json',
  owner: { login: 'brick' } } } }));

const network = () => [
  ['https://usher.ttvnw.net/vod/', () => new Response('restricted', { status: 403 })],
  ['https://gql.twitch.tv/gql', gql],
  ['https://d1m7jfoe9zdc1j.cloudfront.net/abc_brick_123_1/chunked/index-dvr.m3u8', () => new Response('#EXTM3U\n0.ts\n')],
  ['https://d1m7jfoe9zdc1j.cloudfront.net/abc_brick_123_1/720p60/index-dvr.m3u8', () => new Response('#EXTM3U\n0.ts\n')],
];

test('builds the TwitchNoSub playlist for the VOD the Brick page opened', async () => {
  const net = workerFetch(await frame(), network());
  const answer = await net.fetch('https://usher.ttvnw.net/vod/v2/123.m3u8?allow_source=true');
  assert.equal(answer.status, 200);
  const playlist = await answer.text();
  assert.match(playlist, /^#EXTM3U/);
  assert.match(playlist, /STABLE-VARIANT-ID="chunked".*IVS-VARIANT-SOURCE="source"\nhttps:\/\/d1m7jfoe9zdc1j.cloudfront.net\/abc_brick_123_1\/chunked\/index-dvr.m3u8/);
  assert.match(playlist, /STABLE-VARIANT-ID="720p60"/);
  assert.doesNotMatch(playlist, /1080p60/);
});

test('leaves usher refusals for any other VOD untouched', async () => {
  const net = workerFetch(await frame(), network());
  const answer = await net.fetch('https://usher.ttvnw.net/vod/v2/999.m3u8');
  assert.equal(answer.status, 403);
  assert.ok(!net.requests.some(url => new URL(url).origin === 'https://gql.twitch.tv'));
});

test('leaves allowed playlists that usher serves untouched', async () => {
  const routes = network();
  routes[0] = ['https://usher.ttvnw.net/vod/', () => new Response('#EXTM3U\nreal', { status: 200 })];
  const net = workerFetch(await frame(), routes);
  assert.equal(await (await net.fetch('https://usher.ttvnw.net/vod/123.m3u8')).text(), '#EXTM3U\nreal');
});

test('only runs in the Twitch embed of the Brick player page', async () => {
  assert.equal(await frame({ frameOrigin: 'https://www.twitch.tv' }), null);
  assert.equal(await frame({ ancestors: ['https://elsewhere.example'] }), null);
  assert.equal(await frame({ nested: true }), null);
  assert.equal(await frame({ search: '?channel=brick&parent=brick.example' }), null);
  assert.equal(await frame({ search: '?video=v12a' }), null);
});

test('the worker patch matches TwitchNoSub except for the Brick VOD check', () => {
  const body = worker.split('\n').filter(line => !line.startsWith('//')).join('\n');
  assert.equal((body.match(/brickAllowsVod/g) || []).length, 1);
  assert.match(body, /if \(response\.status != 200 && brickAllowsVod\(url\)\) \{/);
  assert.match(body, /"query": "query \{ video\(id: \\"" \+ vodID \+ "\\"\) \{ broadcastType, createdAt, seekPreviewsURL, owner \{ login \} \}\}"/);
});
