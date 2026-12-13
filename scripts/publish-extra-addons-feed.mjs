// Publishes the signed manifest for optional third-party addons. The addons
// are not rehosted: each entry pins the author's own download (a GitHub
// release zip, or the files of the newest tag in the author's CurseForge
// repository) by URL, size and SHA-256, and Brick downloads from there. Only
// the manifest and its signature are uploaded to the feed release.
import { createHash, createPrivateKey, sign } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { inflateRawSync } from 'node:zlib';

import { ensureFeedRelease } from './publish-addon-feed.mjs';

const feedRepo = process.env.BRICK_FEED_REPO || 'IsogiE/Brick-Releases';
const feedTag = process.env.BRICK_FEED_TAG || 'addon-feed-v3';
const manifestName = 'extra-addons-manifest.json';
const signatureName = `${manifestName}.sig`;
const packageMaxBytes = 16 * 1024 * 1024;
const sourceMaxFiles = 2000;
const curseforgeRepos = 'https://repos.curseforge.com/wow/';
const userAgent = 'Brick extra addon feed publisher';
export const manifestKind = 'brick-extra-addons';

// Keep in sync with CATALOG in src/addon/extras.rs. The bigwigs entry only
// serves Brick 0.8.4 and older; newer clients install AdvanceWigs from the
// Brick API instead.
export const catalog = [
  { id: 'buggrabber', source: 'curseforge-tag', project: 'bug-grabber', folder: '!BugGrabber' },
  { id: 'bugsack', source: 'github-release', repo: 'funkydude/BugSack', folder: 'BugSack' },
  { id: 'addon-profiler', source: 'github-release', repo: 'NumyAddon/AddonProfiler', folder: '!!AddonProfiler' },
  {
    id: 'bigwigs', source: 'github-release', repo: 'BigWigsMods/BigWigs', folder: 'BigWigs',
    folderPrefix: 'BigWigs_', prereleases: true
  },
  // Its TOC has no `## Version` line; Brick tracks the release itself.
  {
    id: 'weakauras-sharedmedia', source: 'github-release', repo: 'WeakAuras/WeakAuras_SharedMedia',
    folder: 'WeakAuras_SharedMedia', tocVersion: false
  },
  { id: 'art-media', source: 'github-release', repo: 'IsogiE/AdvanceRaidTools_Media', folder: 'AdvanceRaidTools_Media' }
];

// BigWigs packager flavors from release.json mapped to Brick client flavors.
const retailFlavors = ['retail', 'ptr', 'xptr', 'beta'];
const classicFlavors = ['classic', 'classic-era', 'classic-ptr', 'classic-beta'];

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  });
}

async function main() {
  const dryRun = process.argv.includes('--check');
  const ghToken = requiredEnvAny(['GH_TOKEN', 'GITHUB_TOKEN']);
  const existing = await fetchExistingManifest();
  const previous = new Map((existing?.kind === manifestKind ? existing.addons : []).map((entry) => [entry.id, entry]));
  const addons = [];
  const failures = [];

  for (const addon of catalog) {
    try {
      addons.push(await resolveEntry(addon, previous.get(addon.id), ghToken));
    } catch (error) {
      // One broken upstream must not hold back updates to the others; keep
      // its last published entry and fail the run so the problem is visible.
      failures.push(`${addon.id}: ${error instanceof Error ? error.message : error}`);
      if (previous.has(addon.id)) addons.push(previous.get(addon.id));
    }
  }

  const manifest = { schema: 1, kind: manifestKind, addons };
  if (sameAddons(existing, manifest)) {
    console.log('Extra addon feed is already current.');
  } else if (dryRun) {
    console.log(JSON.stringify(manifest, null, 2));
  } else {
    await publish(manifest, ghToken);
  }
  if (failures.length > 0) {
    throw new Error(`Some extra addons could not be refreshed:\n${failures.join('\n')}`);
  }
}

async function resolveEntry(addon, current, ghToken) {
  if (addon.source === 'github-release') {
    const release = selectRelease(addon, ghReleases(addon, ghToken));
    const asset = selectPackageAsset(release);
    if (isCurrentGitHubEntry(current, addon, release.tag_name, asset.browser_download_url)) return current;
    const entry = await buildGitHubEntry(addon, release, asset);
    console.log(`${addon.id}: ${current?.version ?? 'none'} -> ${entry.version}`);
    return entry;
  }
  if (addon.source === 'curseforge-tag') {
    const base = `${curseforgeRepos}${addon.project}/tags/`;
    const tag = newestVersionTag(listingEntries(await fetchText(base)));
    if (!tag) throw new Error(`No version tags found at ${base}.`);
    if (isCurrentSourceEntry(current, addon, tag)) return current;
    const entry = await buildSourceEntry(addon, tag);
    console.log(`${addon.id}: ${current?.version ?? 'none'} -> ${entry.version}`);
    return entry;
  }
  throw new Error(`Unknown source ${addon.source}.`);
}

function ghReleases(addon, ghToken) {
  const path = addon.prereleases ? `repos/${addon.repo}/releases?per_page=20` : `repos/${addon.repo}/releases/latest`;
  const result = JSON.parse(gh(['api', path], ghToken));
  return Array.isArray(result) ? result : [result];
}

export function selectRelease(addon, releases) {
  const candidates = releases
    .filter((release) => release && !release.draft && (addon.prereleases || !release.prerelease))
    .sort((a, b) => Date.parse(b.published_at || b.created_at) - Date.parse(a.published_at || a.created_at));
  if (candidates.length === 0) throw new Error(`${addon.repo} has no usable release.`);
  return candidates[0];
}

export function selectPackageAsset(release) {
  const zips = (release.assets || []).filter((asset) =>
    /\.zip$/i.test(asset.name) && !/-nolib\.zip$/i.test(asset.name));
  if (zips.length !== 1) {
    throw new Error(`Expected exactly one packaged zip in ${release.tag_name}, found ${zips.length}.`);
  }
  const [asset] = zips;
  if (!(asset.size > 0 && asset.size <= packageMaxBytes)) {
    throw new Error(`${asset.name} has an unsupported size ${asset.size}.`);
  }
  return asset;
}

export function isCurrentGitHubEntry(entry, addon, version, url) {
  return Boolean(
    entry
      && entry.id === addon.id
      && entry.version === version
      && entry.source?.provider === 'github-release'
      && entry.source?.repo === addon.repo
      && entry.artifact?.url === url
      && /^[a-f0-9]{64}$/.test(entry.artifact.sha256)
      && entry.artifact.size > 0
      // Entries published before additionalFlavors existed are rebuilt once.
      && Array.isArray(entry.artifact.additionalFlavors)
  );
}

export function isCurrentSourceEntry(entry, addon, version) {
  return Boolean(
    entry
      && entry.id === addon.id
      && entry.version === version
      && entry.source?.provider === 'curseforge-tag'
      && entry.source?.project === addon.project
      && Array.isArray(entry.artifact?.files)
      && entry.artifact.files.length > 0
  );
}

export function sameAddons(existing, manifest) {
  return Boolean(existing)
    && existing.schema === manifest.schema
    && existing.kind === manifest.kind
    && JSON.stringify(existing.addons) === JSON.stringify(manifest.addons);
}

export function mapFlavors(releaseJson) {
  const flavors = new Set(
    (releaseJson?.releases || []).flatMap((entry) => (entry.metadata || []).map((meta) => meta.flavor))
  );
  if (flavors.size === 0) return [];
  const mapped = [];
  if (flavors.has('mainline')) mapped.push(...retailFlavors);
  if ([...flavors].some((flavor) => flavor !== 'mainline' && !additionalPackagerFlavors.has(flavor))) {
    mapped.push(...classicFlavors);
  }
  // An empty list means every flavor, so an addon made only for newer flavors
  // cannot be described to older clients.
  if (mapped.length === 0) throw new Error('Release only supports flavors that older Brick clients cannot filter.');
  return mapped;
}

// Brick 0.8.16 and older reject unknown names in `flavors`, so flavors added
// later go in `additionalFlavors`, which those releases ignore.
const additionalPackagerFlavors = new Map([['forever', 'forever']]);

export function mapAdditionalFlavors(releaseJson) {
  const flavors = new Set(
    (releaseJson?.releases || []).flatMap((entry) => (entry.metadata || []).map((meta) => meta.flavor))
  );
  return [...additionalPackagerFlavors].filter(([packager]) => flavors.has(packager)).map(([, brick]) => brick);
}

export function folderAllowed(addon, folder) {
  return folder === addon.folder
    || Boolean(addon.folderPrefix && folder.length > addon.folderPrefix.length
      && folder.startsWith(addon.folderPrefix) && /^[A-Za-z0-9_-]+$/.test(folder));
}

// Returns the package's top-level folders; every entry must sit inside one
// the addon owns.
export function packageFolders(names, addon) {
  if (names.length === 0) throw new Error('Package zip is empty.');
  const folders = new Set();
  for (const name of names) {
    const parts = name.split('/');
    if (parts.length < 2 || !folderAllowed(addon, parts[0]) || parts.includes('..') || name.includes('\\')) {
      throw new Error(`Package entry ${name} is outside ${addon.folder}.`);
    }
    folders.add(parts[0]);
  }
  if (!folders.has(addon.folder)) throw new Error(`Package does not contain ${addon.folder}/.`);
  return [addon.folder, ...[...folders].filter((folder) => folder !== addon.folder).sort()];
}

export function tocVersion(toc) {
  for (const line of toc.replace(/^﻿/, '').split(/\r?\n/)) {
    const match = /^##\s*Version\s*:\s*(.*)$/i.exec(line.trim());
    if (match) return match[1].trim();
  }
  return '';
}

// Every folder's TOC must name the release, except for an addon that ships
// no `## Version` line at all (tocVersion: false), which only needs its TOC.
export function checkTocVersion(addon, folder, toc, tag) {
  if (toc === null) throw new Error(`${folder} has no TOC.`);
  const version = tocVersion(toc);
  if (version === tag || (addon.tocVersion === false && version === '')) return;
  throw new Error(`${folder} TOC version ${version || '(none)'} does not match ${tag}.`);
}

export async function buildGitHubEntry(addon, release, asset) {
  const zip = await download(asset.browser_download_url, packageMaxBytes);
  if (zip.length !== asset.size) {
    throw new Error(`${asset.name} size mismatch: release says ${asset.size}, downloaded ${zip.length}.`);
  }
  // Inspected in memory: nothing downloaded is ever written to disk.
  const entries = zipEntries(zip);
  const folders = packageFolders(entries.map((entry) => entry.name), addon);
  for (const folder of folders) {
    const tocEntry = entries.find((entry) => entry.name === `${folder}/${folder}.toc`);
    checkTocVersion(addon, folder, tocEntry ? readZipEntry(zip, tocEntry).toString('utf8') : null, release.tag_name);
  }

  const releaseJsonAsset = (release.assets || []).find((candidate) => candidate.name === 'release.json');
  const releaseJson = releaseJsonAsset
    ? JSON.parse((await download(releaseJsonAsset.browser_download_url, 64 * 1024)).toString('utf8'))
    : null;

  return {
    id: addon.id,
    version: release.tag_name,
    source: { provider: 'github-release', repo: addon.repo, tag: release.tag_name, prerelease: Boolean(release.prerelease) },
    artifact: {
      url: asset.browser_download_url,
      sha256: createHash('sha256').update(zip).digest('hex'),
      size: zip.length,
      folders,
      flavors: mapFlavors(releaseJson),
      additionalFlavors: mapAdditionalFlavors(releaseJson)
    }
  };
}

// Parses an Apache Subversion directory listing into entry names. Directories
// keep their trailing slash.
export function listingEntries(html) {
  return [...html.matchAll(/<li><a href="([^"]+)">/g)]
    .map((match) => decodeURIComponent(match[1].replaceAll('&amp;', '&')))
    .filter((name) => name !== '../');
}

export function newestVersionTag(entries) {
  const tags = entries
    .filter((name) => name.endsWith('/'))
    .map((name) => name.slice(0, -1))
    .filter((name) => /^v?\d+(\.\d+)*$/.test(name));
  const key = (tag) => tag.replace(/^v/, '').split('.').map(Number);
  tags.sort((a, b) => {
    const [x, y] = [key(a), key(b)];
    for (let i = 0; i < Math.max(x.length, y.length); i += 1) {
      if ((x[i] ?? 0) !== (y[i] ?? 0)) return (x[i] ?? 0) - (y[i] ?? 0);
    }
    return 0;
  });
  return tags.at(-1);
}

// The client copies tag files as they are, filling in only the version token,
// so any other packager directive means the files need a real package build.
const packagerMarker = /@(?:end-)?(?:debug|alpha|non-alpha|do-not-package|retail|non-retail|version-[a-z-]+|non-version-[a-z-]+|toc-[a-z-]+|project-(?!version@)[a-z-]+|file-[a-z-]+)@/;

export function checkSourceFile(path, bytes) {
  if (!/\.(toc|lua|xml)$/i.test(path)) return;
  const marker = packagerMarker.exec(bytes.toString('utf8'));
  if (marker) throw new Error(`${path} needs packaging (${marker[0]}).`);
}

// Reads .pkgmeta well enough to refuse projects that need a real package
// build and to honour its ignore list.
export function pkgmetaIgnores(pkgmeta) {
  if (!pkgmeta) return [];
  if (/^(externals|move-folders)\s*:/m.test(pkgmeta)) {
    throw new Error('.pkgmeta uses externals or move-folders, which need a package build.');
  }
  const block = /^ignore\s*:\s*\n((?:[ \t]+-.*\n?)+)/m.exec(pkgmeta);
  return block ? block[1].split('\n').map((line) => line.replace(/^\s*-\s*/, '').trim()).filter(Boolean) : [];
}

export async function buildSourceEntry(addon, tag) {
  const base = `${curseforgeRepos}${addon.project}/tags/${tag}/`;
  const root = listingEntries(await fetchText(base));
  const pkgmeta = root.includes('.pkgmeta') ? await fetchText(`${base}.pkgmeta`) : '';
  const ignores = pkgmetaIgnores(pkgmeta);
  const relativePaths = [];
  const walk = async (prefix, names) => {
    for (const name of names) {
      if (name.startsWith('.')) continue;
      const relative = `${prefix}${name}`;
      if (ignores.some((ignored) => relative === ignored || relative.startsWith(`${ignored.replace(/\/$/, '')}/`))) continue;
      if (name.endsWith('/')) {
        await walk(relative, listingEntries(await fetchText(`${base}${encodePath(relative)}`)));
      } else {
        relativePaths.push(relative);
      }
      if (relativePaths.length > sourceMaxFiles) throw new Error('Too many source files.');
    }
  };
  await walk('', root);
  if (!relativePaths.includes(`${addon.folder}.toc`)) throw new Error(`Tag ${tag} has no ${addon.folder}.toc.`);

  const files = [];
  let total = 0;
  for (const relative of relativePaths.sort()) {
    const url = `${base}${encodePath(relative)}`;
    const bytes = await download(url, packageMaxBytes);
    checkSourceFile(relative, bytes);
    total += bytes.length;
    if (total > packageMaxBytes) throw new Error('Source files exceed the package size limit.');
    files.push({
      path: `${addon.folder}/${relative}`,
      url,
      sha256: createHash('sha256').update(bytes).digest('hex'),
      size: bytes.length
    });
  }

  return {
    id: addon.id,
    version: tag,
    source: { provider: 'curseforge-tag', project: addon.project, tag },
    artifact: { files, folders: [addon.folder], flavors: [] }
  };
}

// Matches how the client resolves each path against the tag URL.
export function encodePath(relative) {
  return new URL(relative, 'https://example.invalid/').pathname.slice(1);
}

async function publish(manifest, ghToken, invoke = gh) {
  const privateKey = createPrivateKey({
    key: Buffer.from(requiredEnv('BRICK_ADDON_PRIVATE_KEY_B64'), 'base64'),
    format: 'der',
    type: 'pkcs8'
  });
  const manifestJson = `${JSON.stringify(manifest, null, 2)}\n`;
  const signature = `${sign(null, Buffer.from(manifestJson), privateKey).toString('base64')}\n`;
  ensureFeedRelease(ghToken, (args, token, stdio) => invoke(args, token, stdio));
  // Upload straight from memory. The manifest goes first so a client that
  // reads between the two uploads fails verification and retries next sync.
  await uploadReleaseAsset(manifestName, manifestJson, ghToken, invoke);
  await uploadReleaseAsset(signatureName, signature, ghToken, invoke);
  console.log(`Published extra addon manifest to ${feedRepo}@${feedTag}.`);
}

export async function uploadReleaseAsset(name, content, ghToken, invoke = gh, send = fetch) {
  const release = JSON.parse(invoke(['api', `repos/${feedRepo}/releases/tags/${feedTag}`], ghToken));
  for (const asset of release.assets || []) {
    if (asset.name === name) invoke(['api', '-X', 'DELETE', `repos/${feedRepo}/releases/assets/${asset.id}`], ghToken);
  }
  // fetch sends a Buffer body with an exact Content-Length; the uploads host
  // rejects the chunked body that `gh api --input -` produces.
  const body = Buffer.from(content);
  const response = await send(
    `https://uploads.github.com/repos/${feedRepo}/releases/${release.id}/assets?name=${encodeURIComponent(name)}`,
    {
      method: 'POST',
      headers: {
        accept: 'application/vnd.github+json',
        authorization: `Bearer ${ghToken}`,
        'content-type': 'application/octet-stream',
        'user-agent': userAgent
      },
      body
    }
  );
  if (!response.ok) {
    throw new Error(`Uploading ${name} failed: HTTP ${response.status} ${await response.text()}`);
  }
}

// Minimal reader for the central directory of a non-ZIP64 archive, enough to
// list entry names and read the TOC files of a packaged addon.
export function zipEntries(zip) {
  const minEnd = Math.max(0, zip.length - 22 - 0xffff);
  let end = -1;
  for (let offset = zip.length - 22; offset >= minEnd; offset -= 1) {
    if (zip.readUInt32LE(offset) === 0x06054b50) {
      end = offset;
      break;
    }
  }
  if (end < 0) throw new Error('Package is not a zip archive.');
  const count = zip.readUInt16LE(end + 10);
  let offset = zip.readUInt32LE(end + 16);
  if (count === 0xffff || offset === 0xffffffff) throw new Error('ZIP64 packages are not supported.');
  const entries = [];
  for (let index = 0; index < count; index += 1) {
    if (offset + 46 > zip.length || zip.readUInt32LE(offset) !== 0x02014b50) {
      throw new Error('Package zip has a damaged central directory.');
    }
    const nameLength = zip.readUInt16LE(offset + 28);
    const name = zip.toString('utf8', offset + 46, offset + 46 + nameLength);
    entries.push({
      name,
      method: zip.readUInt16LE(offset + 10),
      compressedSize: zip.readUInt32LE(offset + 20),
      size: zip.readUInt32LE(offset + 24),
      localOffset: zip.readUInt32LE(offset + 42)
    });
    offset += 46 + nameLength + zip.readUInt16LE(offset + 30) + zip.readUInt16LE(offset + 32);
  }
  return entries;
}

export function readZipEntry(zip, entry) {
  const local = entry.localOffset;
  if (zip.readUInt32LE(local) !== 0x04034b50) throw new Error(`Damaged zip entry ${entry.name}.`);
  const start = local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28);
  const data = zip.subarray(start, start + entry.compressedSize);
  const bytes = entry.method === 0 ? data : entry.method === 8 ? inflateRawSync(data) : null;
  if (!bytes || bytes.length !== entry.size) throw new Error(`Unsupported zip entry ${entry.name}.`);
  return bytes;
}

async function download(url, maxBytes) {
  const response = await fetch(url, { headers: { 'user-agent': userAgent } });
  if (!response.ok) throw new Error(`Download failed: HTTP ${response.status} for ${url}.`);
  const body = Buffer.from(await response.arrayBuffer());
  if (body.length > maxBytes) throw new Error(`${url} exceeds ${maxBytes} bytes.`);
  return body;
}

async function fetchText(url) {
  return (await download(url, 4 * 1024 * 1024)).toString('utf8');
}

async function fetchExistingManifest() {
  const url = `https://github.com/${feedRepo}/releases/download/${feedTag}/${manifestName}?brickFeedCheck=${Date.now()}`;
  const response = await fetch(url, { headers: { accept: 'application/json', 'user-agent': userAgent } });
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(`Existing manifest request failed: HTTP ${response.status}.`);
  return response.json();
}

function gh(args, ghToken, stdio = 'pipe') {
  return execFileSync('gh', args, { encoding: 'utf8', env: { ...process.env, GH_TOKEN: ghToken }, stdio });
}

function requiredEnv(name) {
  if (!process.env[name]) throw new Error(`${name} is required.`);
  return process.env[name];
}

function requiredEnvAny(names) {
  for (const name of names) if (process.env[name]) return process.env[name];
  throw new Error(`${names.join(' or ')} is required.`);
}
