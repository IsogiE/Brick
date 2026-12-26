// Moves the Linux runtime to a new WebKitGTK maintenance release without a
// person, in the three steps a person used to take:
//   source  a pull request that points build-runtime-artifact.sh at the release
//   build   the Linux runtime workflow, which builds and publishes the runtime
//   pin     a pull request that pins the published runtime
// runtime-update.yml runs `plan` with a read-only token and `apply` with one
// that may write. Each run reads the current state again, so it can start at
// any step, and repeating a finished step changes nothing. `apply` needs the
// repository's update token to open its pull requests (see `land` below);
// without that secret it does nothing and the update stays a person's job.
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { compare, maintenanceUpdate, text } from './check-security-runtimes.mjs';
import { GITHUB_ACTIONS_APP, REQUIRED_CHECKS, SOURCE_REPO } from './release-gate.mjs';

const RELEASES_REPO = 'IsogiE/Brick-Releases';
const SCRIPT = 'packaging/linux/build-runtime-artifact.sh';
const LOCK = 'packaging/linux/runtime.lock.json';
const CHECK = 'scripts/check-release-runtime.mjs';
const KEYS = fileURLToPath(new URL('../security/webkitgtk-release-keys.asc', import.meta.url));
const VERSION = /^2\.\d+\.\d+$/, SHA256 = /^[a-f0-9]{64}$/, FINGERPRINT = /^[A-F0-9]{40}$/;
// ci.yml limits each required job to 60 minutes; the rest is time in the queue.
const CHECKS_MINUTES = 90;
const runtimeTag = version => `runtime-webkitgtk-${version}-ubuntu24.04-amd64-r1`;
// curl and gpgv read downloaded bytes, so they run without the GitHub tokens.
const withoutToken = () => { const { GH_TOKEN, GITHUB_TOKEN, UPDATE_TOKEN, ...env } = process.env; return env; };

// The WebKitGTK release that build-runtime-artifact.sh builds.
export function sourcePin(script) {
  const versions = [...script.matchAll(/^version=(.*)$/mg)], digests = [...script.matchAll(/^sha256=(.*)$/mg)];
  assert(versions.length === 1 && digests.length === 1 && VERSION.test(versions[0][1]) && SHA256.test(digests[0][1]),
    'Unexpected WebKitGTK source pin in the runtime build script');
  return { version: versions[0][1], sha256: digests[0][1] };
}

// The step the repository needs next. `pinned` is the version in the lock,
// `building` the one in the build script, `releases` upstream's release index,
// and `published` whether the runtime for `building` is in Brick-Releases.
export function planUpdate({ pinned, building, releases, published }) {
  assert(VERSION.test(pinned || '') && VERSION.test(building || '') && compare(building, pinned) >= 0,
    'The runtime build script is older than the pinned runtime');
  const version = maintenanceUpdate(releases, building);
  if (version) return { stage: 'source', version };
  if (compare(building, pinned) === 0) return { stage: 'none', version: pinned };
  return { stage: published ? 'pin' : 'build', version: building };
}

export function editSource(script, { version, sha256 }) {
  const current = sourcePin(script).version;
  // Only a newer release of the same stable series is applied without a person.
  assert(VERSION.test(version || '') && SHA256.test(sha256 || '') && maintenanceUpdate(`webkitgtk-${version}.tar.xz`, current) === version,
    `WebKitGTK ${version} is not a maintenance update of ${current}`);
  return script.replace(/^version=.*$/m, `version=${version}`).replace(/^sha256=.*$/m, `sha256=${sha256}`);
}

// The lock and the release check, pinned to the runtime that the Linux runtime
// workflow published for the version in the build script.
export function editPin({ lock, check, script, release }) {
  const source = sourcePin(script), previous = JSON.parse(lock);
  assert(VERSION.test(previous.version || '') && compare(source.version, previous.version) > 0, 'The runtime in the build script is already pinned');
  const tag = runtimeTag(source.version), fileName = `brick-webkitgtk-${source.version}-ubuntu24.04-amd64.tar.xz`;
  const url = `https://github.com/${RELEASES_REPO}/releases/download/${tag}/${fileName}`;
  assert(release?.tag_name === tag && release.draft === false && release.immutable === true,
    'The runtime must be published as an immutable release');
  const assets = (Array.isArray(release.assets) ? release.assets : []).filter(asset => asset.name === fileName);
  assert(assets.length === 1 && assets[0].state === 'uploaded' && assets[0].browser_download_url === url
    && /^sha256:[a-f0-9]{64}$/.test(assets[0].digest || '') && Number.isSafeInteger(assets[0].size) && assets[0].size > 0,
    'The published runtime archive is missing or incomplete');
  assert(check.split(previous.tag).length === 3, 'Unexpected runtime release tag in the release check');
  const next = { ...previous, version: source.version, tag, fileName, url, sha256: assets[0].digest.slice('sha256:'.length), bytes: assets[0].size,
    source: { url: `https://webkitgtk.org/releases/webkitgtk-${source.version}.tar.xz`, sha256: source.sha256 } };
  return { lock: `${JSON.stringify(next, null, 2)}\n`, check: check.replaceAll(previous.tag, tag) };
}

// The newest run of each required check on `head`, as release-gate.mjs reads them.
export function requiredChecks(checks, head) {
  const latest = REQUIRED_CHECKS.map(name => (Array.isArray(checks) ? checks : [])
    .filter(check => check.name === name && check.app?.id === GITHUB_ACTIONS_APP && check.head_sha === head)
    .sort((a, b) => b.id - a.id)[0]);
  if (latest.some(check => check?.status === 'completed' && check.conclusion !== 'success')) return 'failure';
  return latest.every(check => check?.status === 'completed') ? 'success' : 'pending';
}

// Debian's uscan verifies an upstream tarball this way (devscripts,
// lib/Devscripts/Uscan/Keyring.pm): the armored keys kept in the repository are
// decoded into a keyring, and the signature is good when
// `gpgv --homedir /dev/null --keyring <keyring> <signature> <file>` exits 0.
export function verifySignedFile(file, signature, keys, directory) {
  const armor = readFileSync(keys, 'utf8').match(new RegExp('-----BEGIN PGP PUBLIC KEY BLOCK-----[\\r\\t ]*\\n(?:[^:\\n]+: [^\\n]*[\\r\\t ]*\\n)*'
    + '[\\r\\t ]*\\n([a-zA-Z0-9/+\\n]+={0,2})[\\r\\t ]*\\n(?:=[a-zA-Z0-9/+]{4}[\\r\\t ]*\\n)?-----END PGP PUBLIC KEY BLOCK-----'));
  assert(armor, 'Unreadable release signing keys');
  const keyring = join(directory, 'release-keys.pgp');
  writeFileSync(keyring, Buffer.from(armor[1], 'base64'));
  const result = spawnSync('gpgv', ['--homedir', '/dev/null', '--status-fd', '1', '--keyring', keyring, signature, file],
    { encoding: 'utf8', env: withoutToken() });
  if (result.error) throw result.error;
  assert(result.status === 0, `OpenPGP signature did not verify.\n${result.stderr}`);
  process.stderr.write(result.stderr);
  const signer = result.stdout.match(/^\[GNUPG:\] VALIDSIG ([A-F0-9]{40}) /m)?.[1];
  assert(signer, 'gpgv did not name the signing key');
  return { sha256: createHash('sha256').update(readFileSync(file)).digest('hex'), signer };
}

function verifySource(version) {
  const directory = mkdtempSync(join(tmpdir(), 'webkitgtk-source-'));
  const file = join(directory, `webkitgtk-${version}.tar.xz`);
  // The same download as build-runtime-artifact.sh, plus upstream's signature.
  for (const [url, path] of [[`https://webkitgtk.org/releases/webkitgtk-${version}.tar.xz`, file],
    [`https://webkitgtk.org/releases/webkitgtk-${version}.tar.xz.asc`, `${file}.asc`]]) {
    execFileSync('curl', ['--fail', '--location', '--retry', '3', '--silent', '--show-error', '-o', path, url],
      { stdio: 'inherit', env: withoutToken() });
  }
  return verifySignedFile(file, `${file}.asc`, KEYS, directory);
}

// `gh api`, as plan-release.mjs calls it, with the workflow's own token or with
// the one given. The tests pass their own.
const github = token => (endpoint, { method = 'GET', body } = {}) => {
  const output = execFileSync('gh', ['api', '--method', method, endpoint, ...(body ? ['--input', '-'] : [])],
    { encoding: 'utf8', input: body ? JSON.stringify(body) : '', stdio: ['pipe', 'pipe', 'pipe'], maxBuffer: 64 * 1024 * 1024,
      env: token ? { ...process.env, GH_TOKEN: token } : process.env });
  return output.trim() ? JSON.parse(output) : null;
};
function found(gh, endpoint) {
  try { return gh(endpoint); } catch (error) {
    if (/HTTP 404/.test(`${error.stderr || ''}`)) return null;
    throw error;
  }
}
const repo = `repos/${SOURCE_REPO}`;

async function plan() {
  const pinned = JSON.parse(readFileSync(new URL(`../${LOCK}`, import.meta.url), 'utf8')).version;
  const source = sourcePin(readFileSync(new URL(`../${SCRIPT}`, import.meta.url), 'utf8'));
  const step = planUpdate({ pinned, building: source.version, releases: await text('https://webkitgtk.org/releases/'),
    published: Boolean(found(github(), `repos/${RELEASES_REPO}/releases/tags/${runtimeTag(source.version)}`)) });
  if (step.stage !== 'none') {
    Object.assign(step, verifySource(step.version));
    assert(step.stage === 'source' || step.sha256 === source.sha256,
      `The source checksum in ${SCRIPT} is not the signed WebKitGTK ${step.version} release`);
  }
  console.log(JSON.stringify({ pinned, building: source.version, ...step }));
  if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, Object.entries(step).map(([name, value]) => `${name}=${value}\n`).join(''));
}

function startBuild(gh, version) {
  const running = gh(`${repo}/actions/workflows/runtime.yml/runs?per_page=30`).workflow_runs.find(run => run.status !== 'completed');
  if (running) return console.log(`A Linux runtime build is already ${running.status}: ${running.html_url}`);
  gh(`${repo}/actions/workflows/runtime.yml/dispatches`, { method: 'POST', body: { ref: 'main', inputs: { publish: 'true' } } });
  console.log(`Started the Linux runtime build for WebKitGTK ${version}.`);
}

// One commit on a branch cut from main, a pull request, the required checks and
// a squash merge. GitHub counts a workflow job as a required check only when
// its run came from an event such as `pull_request`, and it holds those runs
// for a person's approval when the Actions token opened the pull request or
// pushed to it; a pull request opened with a personal access token or a GitHub
// App token runs them at once (GitHub's "Troubleshooting required status
// checks" and "Triggering a workflow from a workflow"). So `open`, the only
// call made with the update token, opens the pull request after its branch is
// complete, and nothing pushes to an open pull request: when main moves first,
// or an earlier attempt left a pull request behind, that one is closed, the
// branch is cut again from main and a new pull request is opened.
async function land({ gh, open, wait }, { branch, title, body, edit }) {
  const mainSha = () => gh(`${repo}/git/ref/heads/main`).object.sha;
  for (let attempt = 1; ; attempt++) {
    const base = mainSha();
    const files = edit(path => Buffer.from(gh(`${repo}/contents/${path}?ref=${base}`).content, 'base64').toString('utf8'));
    const existing = found(gh, `${repo}/git/ref/heads/${branch}`);
    if (existing) {
      const ahead = gh(`${repo}/compare/main...${branch}`);
      assert(ahead.ahead_by === 0 || (ahead.ahead_by === 1 && ahead.commits[0].commit.message === title),
        `${branch} has changes this update did not make. Merge or delete that branch.`);
    }
    const replaced = gh(`${repo}/pulls?state=open&base=main&head=${SOURCE_REPO.split('/')[0]}:${branch}`).map(pull => pull.number);
    for (const number of replaced) gh(`${repo}/pulls/${number}`, { method: 'PATCH', body: { state: 'closed' } });
    const tree = gh(`${repo}/git/trees`, { method: 'POST', body: { base_tree: gh(`${repo}/git/commits/${base}`).tree.sha,
      tree: Object.entries(files).map(([path, content]) => ({ path, mode: '100644', type: 'blob', content })) } }).sha;
    const head = gh(`${repo}/git/commits`, { method: 'POST', body: { message: title, tree, parents: [base] } }).sha;
    if (existing) gh(`${repo}/git/refs/heads/${branch}`, { method: 'PATCH', body: { sha: head, force: true } });
    else gh(`${repo}/git/refs`, { method: 'POST', body: { ref: `refs/heads/${branch}`, sha: head } });
    const pull = open(`${repo}/pulls`, { method: 'POST', body: { title, head: branch, base: 'main',
      body: replaced.length ? `${body}\n\nReplaces ${replaced.map(number => `#${number}`).join(', ')}.` : body } });
    console.log(`Waiting for the checks on ${pull.html_url} at ${head}.`);
    const deadline = Date.now() + CHECKS_MINUTES * 60_000;
    let state;
    while ((state = requiredChecks(gh(`${repo}/commits/${head}/check-runs?per_page=100`).check_runs, head)) === 'pending' && mainSha() === base) {
      assert(Date.now() < deadline, `The checks did not finish on ${pull.html_url}`);
      await wait(30_000);
    }
    assert(state !== 'failure', `The checks failed on ${pull.html_url}`);
    if (state === 'success' && mainSha() === base) {
      gh(`${repo}/pulls/${pull.number}/merge`, { method: 'PUT',
        body: { merge_method: 'squash', sha: head, commit_title: `${title} (#${pull.number})`, commit_message: body } });
      return console.log(`Merged ${pull.html_url}.`);
    }
    assert(attempt < 3, `Main changed three times while the checks ran on ${pull.html_url}`);
    console.log('Main changed while the checks ran. Cutting the branch again.');
  }
}

// `step` is what `plan` found: the stage, the release and its verified source.
// `gh` calls GitHub with the workflow's own token and `open` with the update token.
export async function apply({ stage, version, sha256, signer, run }, { gh = github(), open, wait = sleep } = {}) {
  assert(['source', 'build', 'pin'].includes(stage) && VERSION.test(version || '') && SHA256.test(sha256 || '') && FINGERPRINT.test(signer || ''),
    'Invalid update plan');
  assert(typeof open === 'function', 'The update token is missing');
  const verified = `\`webkitgtk-${version}.tar.xz\` from webkitgtk.org has SHA-256 \`${sha256}\`, and its OpenPGP signature verified with gpgv `
    + `against \`security/webkitgtk-release-keys.asc\` (signing key ${signer}).`;
  const branch = `automatic-webkitgtk-${version}-${stage}`;
  if (stage === 'source') {
    await land({ gh, open, wait }, { branch, title: `Linux runtime: build WebKitGTK ${version}`,
      body: `Automatic update, made by ${run}.\n\nWebKitGTK ${version} is a newer release of the stable series the Linux runtime is built from. ${verified}\n\n`
        + 'Once this is merged, the Linux runtime workflow builds and publishes the runtime, and a second pull request pins it.',
      edit: read => ({ [SCRIPT]: editSource(read(SCRIPT), { version, sha256 }) }) });
  } else if (stage === 'pin') {
    const release = gh(`repos/${RELEASES_REPO}/releases/tags/${runtimeTag(version)}`);
    await land({ gh, open, wait }, { branch, title: `Pin WebKitGTK runtime ${version}`,
      body: `Automatic update, made by ${run}.\n\nPins the runtime that the Linux runtime workflow published as \`${runtimeTag(version)}\`, `
        + `with the size and SHA-256 GitHub reports for that immutable release. It was built from this source: ${verified}`,
      edit: read => {
        const script = read(SCRIPT), source = sourcePin(script);
        assert(source.version === version && source.sha256 === sha256, 'Main no longer builds the verified WebKitGTK release');
        const files = editPin({ lock: read(LOCK), check: read(CHECK), script, release });
        return { [LOCK]: files.lock, [CHECK]: files.check };
      } });
  }
  if (stage !== 'pin') startBuild(gh, version);
  // The repository may also be set to delete merged branches by itself.
  if (stage !== 'build' && found(gh, `${repo}/git/ref/heads/${branch}`)) gh(`${repo}/git/refs/heads/${branch}`, { method: 'DELETE' });
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const { STAGE: stage, VERSION: version, SHA256: sha256, SIGNER: signer, GITHUB_SERVER_URL: server, GITHUB_RUN_ID: id, UPDATE_TOKEN: token } = process.env;
  // Only the call that opens a pull request gets the update token.
  delete process.env.UPDATE_TOKEN;
  const command = { plan, apply: () => (token
    ? apply({ stage, version, sha256, signer, run: `${server}/${SOURCE_REPO}/actions/runs/${id}` }, { open: github(token) })
    : console.log(`::notice::Automatic WebKitGTK updates are off: this repository has no WEBKITGTK_UPDATE_TOKEN secret (see README.md). The next step, ${stage} for ${version}, is left to a person.`)) }[process.argv[2]];
  assert(command, 'Usage: update-runtime.mjs plan|apply');
  await command();
}
