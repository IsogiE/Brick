// Version monitoring reads metadata only; it never executes downloaded content.
import { appendFileSync, readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';

export async function text(url) {
  const response = await fetch(url, { redirect: 'error', signal: AbortSignal.timeout(20_000) });
  if (!response.ok) throw new Error(`Runtime release metadata unavailable: ${response.status}`);
  return readBoundedMetadata(response.body);
}
export async function readBoundedMetadata(body) {
  const parts = [];
  let size = 0;
  for await (const part of body) {
    size += part.byteLength;
    if (size > 2 * 1024 * 1024) throw new Error('Runtime metadata exceeded its size limit.');
    parts.push(Buffer.from(part));
  }
  // Decode once: arbitrary network chunks can split an advisory's UTF-8 text.
  return Buffer.concat(parts).toString('utf8');
}
export function compare(a, b) {
  const x = a.split('.').map(Number), y = b.split('.').map(Number);
  for (let i = 0; i < 3; i++) if (x[i] !== y[i]) return x[i] - y[i];
  return 0;
}
const series = version => version.split('.').slice(0, 2).join('.');

// Stable releases (even minor number) named in the upstream index, newest first.
export function stableReleases(releases) {
  return [...new Set([...releases.matchAll(/webkitgtk-(2\.\d+\.\d+)\.tar\.xz/g)].map(m => m[1]))]
    .filter(v => Number(v.split('.')[1]) % 2 === 0).sort((a, b) => compare(b, a));
}

// The newest release of the stable series `version` belongs to, when it is
// newer. update-runtime.mjs applies these maintenance releases by itself.
export function maintenanceUpdate(releases, version) {
  const newest = stableReleases(releases).find(v => series(v) === series(version));
  return newest && compare(newest, version) > 0 ? newest : null;
}

// `minimum` is the WebKitGTK version the AppImage bundles: the version pinned
// in packaging/linux/runtime.lock.json.
export function checkRuntimeMetadata({ minimum, releases, review, advisories, advisory, now = Date.now() }) {
  assert(/^2\.\d+\.\d+$/.test(minimum || ''), 'Missing reviewed WebKit minimum version');
  const versions = stableReleases(releases);
  const upstream = versions[0];
  assert(upstream, 'WebKit release metadata changed format; review it manually');
  if (compare(upstream, minimum) <= 0) return { minimum, upstream, deferred: false };

  // A new feature series can precede its Ubuntu security package. A review is
  // specific to that first release, the tested floor, the advisory bytes, and
  // at most seven days. It cannot accept an unseen release or maintenance fix.
  assert(review?.schema === 1 && review.minimumVersion === minimum && review.upstreamVersion === upstream,
    `Review new WebKitGTK ${upstream}; Brick AppImage minimum is ${minimum}`);
  assert(/^2\.\d+\.0$/.test(upstream) && Number(upstream.split('.')[1]) > Number(minimum.split('.')[1]),
    'Only an explicitly reviewed first feature release may be deferred');
  const maintenance = versions.find(v => series(v) === series(minimum));
  assert(maintenance && compare(maintenance, minimum) <= 0, `Review WebKit maintenance update ${maintenance}`);
  const reviewedAt = Date.parse(review.reviewedAt), expiresAt = Date.parse(review.expiresAt);
  assert(Number.isFinite(now) && Number.isFinite(reviewedAt) && Number.isFinite(expiresAt)
    && expiresAt > reviewedAt && expiresAt - reviewedAt <= 7 * 86_400_000
    && now >= reviewedAt && now < expiresAt, 'WebKit feature-release review expired or has invalid dates');
  assert(typeof review.reason === 'string' && review.reason.length >= 40, 'Missing runtime review rationale');
  const latestAdvisory = [...new Set((advisories || '').match(/WSA-\d{4}-\d{4}/g) || [])].sort().at(-1);
  assert(latestAdvisory && latestAdvisory === review.latestAdvisory, 'Review new or unreadable WebKit security advisory');
  assert(typeof advisory === 'string' && /^[a-f0-9]{64}$/.test(review.advisorySha256 || '')
    && createHash('sha256').update(advisory).digest('hex') === review.advisorySha256,
    'Reviewed WebKit security advisory changed');
  return { minimum, upstream, deferred: true, expiresAt: review.expiresAt, latestAdvisory };
}

// The daily monitor's view. A newer release of the pinned series is applied by
// runtime-update.yml, so it is named in `update` and the rest of the result is
// what the check says once that release is pinned. Anything else the check
// finds is reported in `failure`. Release runs the strict check above.
export function monitorRuntimeMetadata(input) {
  const attempt = minimum => {
    try { return checkRuntimeMetadata({ ...input, minimum }); } catch (error) { return { failure: error.message }; }
  };
  const strict = attempt(input.minimum);
  const update = strict.failure && /^2\.\d+\.\d+$/.test(input.minimum || '') && typeof input.releases === 'string'
    ? maintenanceUpdate(input.releases, input.minimum) : null;
  return update ? { ...attempt(update), minimum: input.minimum, update } : { ...strict, update: null };
}

async function main() {
  const { version: minimum } = JSON.parse(readFileSync(new URL('../packaging/linux/runtime.lock.json', import.meta.url), 'utf8'));
  const review = JSON.parse(readFileSync(new URL('../security/webkit-feature-review.json', import.meta.url), 'utf8'));
  assert(/^WSA-\d{4}-\d{4}$/.test(review.latestAdvisory), 'Invalid reviewed advisory ID');
  const [releases, advisories, advisory] = await Promise.all([
    text('https://webkitgtk.org/releases/'), text('https://webkitgtk.org/security.html'),
    text(`https://webkitgtk.org/security/${review.latestAdvisory}.html`),
  ]);
  const input = { minimum, releases, review, advisories, advisory };
  if (!process.argv.includes('--automatic-updates')) return console.log(JSON.stringify(checkRuntimeMetadata(input)));
  const result = monitorRuntimeMetadata(input);
  console.log(JSON.stringify(result));
  if (result.update && process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `update=${result.update}\n`);
  if (result.failure) process.exitCode = 1;
}
if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
