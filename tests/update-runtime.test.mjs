import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { monitorRuntimeMetadata } from '../scripts/check-security-runtimes.mjs';
import { apply, editPin, editSource, planUpdate, requiredChecks, sourcePin, verifySignedFile } from '../scripts/update-runtime.mjs';

const file = path => new URL(`../${path}`, import.meta.url);
const read = path => readFileSync(file(path), 'utf8');
const index = (...versions) => versions.map(version => `webkitgtk-${version}.tar.xz`).join(' ');
const scratch = () => mkdtempSync(join(tmpdir(), 'brick-update-runtime-'));
const script = (version, sha256 = 'b'.repeat(64)) => read('packaging/linux/build-runtime-artifact.sh')
  .replace(/^version=.*$/m, `version=${version}`).replace(/^sha256=.*$/m, `sha256=${sha256}`);

test('the runtime build script names one release and one checksum', () => {
  const pin = sourcePin(read('packaging/linux/build-runtime-artifact.sh'));
  assert.match(pin.version, /^2\.\d+\.\d+$/); assert.match(pin.sha256, /^[a-f0-9]{64}$/);
  assert.throws(() => sourcePin('version=2.54.6\nversion=2.54.7\nsha256=' + 'a'.repeat(64)));
  assert.throws(() => sourcePin('version=$(curl example.com)\nsha256=' + 'a'.repeat(64)));
});

for (const [name, state, expected] of [
  ['nothing newer', { pinned: '2.54.6', building: '2.54.6', releases: index('2.54.5', '2.54.6') }, { stage: 'none', version: '2.54.6' }],
  ['a maintenance release', { pinned: '2.54.6', building: '2.54.6', releases: index('2.54.6', '2.54.7', '2.54.8') }, { stage: 'source', version: '2.54.8' }],
  ['a new feature series is left to a person', { pinned: '2.54.6', building: '2.54.6', releases: index('2.54.6', '2.56.0', '2.56.1') }, { stage: 'none', version: '2.54.6' }],
  ['an unstable release', { pinned: '2.54.6', building: '2.54.6', releases: index('2.54.6', '2.55.1') }, { stage: 'none', version: '2.54.6' }],
  ['source merged, runtime not built', { pinned: '2.54.5', building: '2.54.6', releases: index('2.54.6'), published: false }, { stage: 'build', version: '2.54.6' }],
  ['runtime published', { pinned: '2.54.5', building: '2.54.6', releases: index('2.54.6'), published: true }, { stage: 'pin', version: '2.54.6' }],
  ['a newer release during a build', { pinned: '2.54.5', building: '2.54.6', releases: index('2.54.6', '2.54.7'), published: true }, { stage: 'source', version: '2.54.7' }],
  ['a person moved the build to a new series', { pinned: '2.54.6', building: '2.56.0', releases: index('2.54.7', '2.56.0'), published: true }, { stage: 'pin', version: '2.56.0' }],
]) test(`next step: ${name}`, () => assert.deepEqual(planUpdate(state), expected));
test('a build script older than the pinned runtime stops the update', () => {
  assert.throws(() => planUpdate({ pinned: '2.54.6', building: '2.54.5', releases: index('2.54.6') }), /older than the pinned runtime/);
});

test('the source change touches only the release and its checksum', () => {
  const before = script('2.54.6'), after = editSource(before, { version: '2.54.7', sha256: 'c'.repeat(64) });
  assert.deepEqual(sourcePin(after), { version: '2.54.7', sha256: 'c'.repeat(64) });
  const changed = before.split('\n').filter((line, number) => line !== after.split('\n')[number]);
  assert.deepEqual(changed, ['version=2.54.6', `sha256=${'b'.repeat(64)}`]);
});
for (const [name, update] of [
  ['another feature series', { version: '2.56.0', sha256: 'c'.repeat(64) }], ['an older release', { version: '2.54.5', sha256: 'c'.repeat(64) }],
  ['the same release', { version: '2.54.6', sha256: 'c'.repeat(64) }], ['an unstable release', { version: '2.55.1', sha256: 'c'.repeat(64) }],
  ['a malformed version', { version: '2.54.7; rm -rf /', sha256: 'c'.repeat(64) }], ['a malformed checksum', { version: '2.54.7', sha256: 'c'.repeat(63) }],
]) test(`the source change refuses ${name}`, () => assert.throws(() => editSource(script('2.54.6'), update)));

// A pin from whatever main pins now to the next release of that series.
function pinFixture() {
  const lock = read('packaging/linux/runtime.lock.json'), previous = JSON.parse(lock);
  const [major, minor, patch] = previous.version.split('.').map(Number), version = `${major}.${minor}.${patch + 1}`;
  const tag = `runtime-webkitgtk-${version}-ubuntu24.04-amd64-r1`, name = `brick-webkitgtk-${version}-ubuntu24.04-amd64.tar.xz`;
  const release = { tag_name: tag, draft: false, immutable: true, assets: [{ name, state: 'uploaded', digest: `sha256:${'d'.repeat(64)}`, size: 45_000_000,
    browser_download_url: `https://github.com/IsogiE/Brick-Releases/releases/download/${tag}/${name}` }] };
  return { previous, version, release, input: { lock, check: read('scripts/check-release-runtime.mjs'), script: script(version), release } };
}
test('the pin passes the release check for the published runtime', async () => {
  const { previous, version, release, input } = pinFixture(), pinned = editPin(input), lock = JSON.parse(pinned.lock);
  assert.deepEqual({ ...lock, dependencies: null }, { ...previous, version, tag: release.tag_name, fileName: release.assets[0].name,
    url: release.assets[0].browser_download_url, sha256: 'd'.repeat(64), bytes: 45_000_000,
    source: { url: `https://webkitgtk.org/releases/webkitgtk-${version}.tar.xz`, sha256: 'b'.repeat(64) }, dependencies: null });
  assert.deepEqual(lock.dependencies, previous.dependencies);
  assert.deepEqual(Object.keys(lock), Object.keys(previous));
  // The release gate's own check, as the pin leaves it, accepts the new lock.
  const directory = scratch();
  writeFileSync(join(directory, 'check-release-runtime.mjs'), pinned.check);
  copyFileSync(file('scripts/check-security-runtimes.mjs'), join(directory, 'check-security-runtimes.mjs'));
  const check = await import(pathToFileURL(join(directory, 'check-release-runtime.mjs')).href);
  assert.equal(check.runtimeReleaseTag, release.tag_name);
  assert.deepEqual(check.verifyRuntimeRelease(lock, release), { version, sha256: 'd'.repeat(64), bytes: 45_000_000, available: true });
});
for (const [name, mutate] of [
  ['a draft', f => { f.release.draft = true; }], ['a mutable release', f => { f.release.immutable = false; }],
  ['another tag', f => { f.release.tag_name = 'runtime-webkitgtk-2.0.0-ubuntu24.04-amd64-r1'; }],
  ['a missing archive', f => { f.release.assets = []; }], ['an archive still uploading', f => { f.release.assets[0].state = 'starter'; }],
  ['an archive without a digest', f => { delete f.release.assets[0].digest; }],
  ['an archive from another host', f => { f.release.assets[0].browser_download_url = 'https://example.com/runtime.tar.xz'; }],
  ['a runtime that is already pinned', f => { f.script = script(JSON.parse(f.lock).version); }],
  ['a release check it does not recognise', f => { f.check = f.check.replace(JSON.parse(f.lock).tag, 'runtime'); }],
]) test(`the pin refuses ${name}`, () => { const { input } = pinFixture(); mutate(input); assert.throws(() => editPin(input)); });

test('the checks pass only when the newest Linux and Windows runs on that commit passed', () => {
  const head = 'a'.repeat(40), run = (id, name, conclusion, extra = {}) => ({ id, name, head_sha: head, app: { id: 15368 },
    status: conclusion ? 'completed' : 'in_progress', conclusion, ...extra });
  assert.equal(requiredChecks([], head), 'pending');
  assert.equal(requiredChecks([run(1, 'Linux', 'success')], head), 'pending');
  assert.equal(requiredChecks([run(1, 'Linux', 'success'), run(2, 'Windows', null)], head), 'pending');
  assert.equal(requiredChecks([run(1, 'Linux', 'success'), run(2, 'Windows', 'success')], head), 'success');
  assert.equal(requiredChecks([run(1, 'Linux', 'failure'), run(2, 'Windows', null)], head), 'failure');
  assert.equal(requiredChecks([run(1, 'Linux', 'success'), run(2, 'Windows', 'cancelled')], head), 'failure');
  assert.equal(requiredChecks([run(1, 'Linux', 'failure'), run(3, 'Linux', 'success'), run(2, 'Windows', 'success')], head), 'success');
  assert.equal(requiredChecks([run(1, 'Linux', 'success'), run(2, 'Windows', 'success', { app: { id: 1 } })], head), 'pending');
  assert.equal(requiredChecks([run(1, 'Linux', 'success'), run(2, 'Windows', 'success', { head_sha: 'b'.repeat(40) })], head), 'pending');
});

// tests/fixtures/signed-file holds a file signed by a key made for this test
// (keys.asc) and by a second key that is not in keys.asc.
const signed = name => file(`tests/fixtures/signed-file/${name}`).pathname;
test('a file signed by a pinned key verifies', () => {
  assert.deepEqual(verifySignedFile(signed('file.txt'), signed('file.txt.asc'), signed('keys.asc'), scratch()),
    { sha256: 'f6eb849e36b9d8685d3027f1426abe219661f3f6f7fe20ea2598e00f6b55b126', signer: '081E4BDB375C99607AF4480F261ACED695232C67' });
});
test('a changed file does not verify', () => {
  const directory = scratch(), changed = join(directory, 'file.txt');
  writeFileSync(changed, read('tests/fixtures/signed-file/file.txt') + 'x');
  assert.throws(() => verifySignedFile(changed, signed('file.txt.asc'), signed('keys.asc'), directory), /did not verify/);
});
test('a signature from a key that is not pinned does not verify', () => {
  assert.throws(() => verifySignedFile(signed('file.txt'), signed('file.txt.stranger.asc'), signed('keys.asc'), scratch()), /did not verify/);
});
test('the pinned WebKitGTK keys are the two release keys upstream publishes', () => {
  // https://webkitgtk.org/verifying.html
  const listing = execFileSync('gpg', ['--homedir', scratch(), '--show-keys', '--with-colons', file('security/webkitgtk-release-keys.asc').pathname],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
  const primary = [...listing.matchAll(/^pub:.*\nfpr:{9}([A-F0-9]{40}):/mg)].map(match => match[1]).sort();
  assert.deepEqual(primary, ['013A0127AC9C65B34FFA62526C1009B693975393', '5AA3BC334FD7E3369E7C77B291C559DBE4C9123B']);
});

test('the monitor leaves a maintenance release to the automatic update', () => {
  const input = { minimum: '2.54.5', releases: index('2.54.5', '2.54.6'), review: null };
  assert.deepEqual(monitorRuntimeMetadata(input), { minimum: '2.54.5', upstream: '2.54.6', deferred: false, update: '2.54.6' });
  assert.deepEqual(monitorRuntimeMetadata({ ...input, minimum: '2.54.6' }), { minimum: '2.54.6', upstream: '2.54.6', deferred: false, update: null });
});
test('the monitor still fails for what the automatic update does not handle', () => {
  const feature = monitorRuntimeMetadata({ minimum: '2.54.6', releases: index('2.54.6', '2.56.0'), review: null });
  assert.equal(feature.update, null); assert.match(feature.failure, /Review new WebKitGTK 2\.56\.0/);
  const both = monitorRuntimeMetadata({ minimum: '2.54.5', releases: index('2.54.6', '2.56.0'), review: null });
  assert.equal(both.update, '2.54.6'); assert.match(both.failure, /Review new WebKitGTK 2\.56\.0; Brick AppImage minimum is 2\.54\.6/);
  const unreadable = monitorRuntimeMetadata({ minimum: '2.54.6', releases: 'malformed', review: null });
  assert.equal(unreadable.update, null); assert.match(unreadable.failure, /changed format/);
});

// The GitHub endpoints update-runtime.mjs calls, over a repository kept in
// memory that follows the real one's rules, as GitHub documents them and as
// the first live runs showed (pull request 187): a merge into main needs an
// up-to-date branch and passing Linux and Windows checks from a pull request
// run on the head; that run starts by itself only for a pull request opened
// with the update token, which may do nothing else; and the Actions token may
// not open pull requests at all.
function repository({ building, runs = [] }) {
  const { release, version: next } = pinFixture();
  const paths = ['packaging/linux/build-runtime-artifact.sh', 'packaging/linux/runtime.lock.json', 'scripts/check-release-runtime.mjs'];
  const github = { trees: {}, commits: {}, refs: {}, pulls: [], checks: {}, tested: [], started: [], writes: [], opened: [], next, release };
  let objects = 0;
  const object = () => (++objects).toString(16).padStart(40, '0');
  const commit = (tree, message, parents) => { const sha = object(); github.commits[sha] = { tree, message, parents }; return sha; };
  const tree = files => { const sha = object(); github.trees[sha] = files; return sha; };
  const files = Object.fromEntries(paths.map(path => [path, read(path)]));
  files[paths[0]] = script(building ?? JSON.parse(files[paths[1]]).version);
  github.refs.main = commit(tree(files), 'main', []);
  github.file = (path, ref = 'main') => github.trees[github.commits[github.refs[ref]].tree][path];
  github.push = message => { github.refs.main = commit(github.commits[github.refs.main].tree, message, [github.refs.main]); };
  // The pull request run on `sha` ends; there is none unless a pull request was opened on it with the update token.
  github.finish = (sha, conclusion) => {
    assert(github.tested.includes(sha), 'no pull request run tests this commit');
    github.checks[sha] = ['Linux', 'Windows'].map((name, id) => ({ id, name, head_sha: sha, app: { id: 15368 }, status: 'completed', conclusion }));
  };
  const refuse = (status, message) => { throw Object.assign(new Error(message), { stderr: `gh: ${message} (HTTP ${status})` }); };
  const open = branch => github.pulls.filter(pull => pull.state === 'open' && pull.head === branch);
  // A push to an open pull request with the Actions token would leave its new
  // head with checks that wait for approval, so the update must never do that.
  const move = (branch, sha) => { assert.deepEqual(open(branch), [], 'pushed to an open pull request'); github.refs[branch] = sha; };
  const routes = [
    ['GET', /^git\/ref\/heads\/(.+)$/, branch => (github.refs[branch] ? { object: { sha: github.refs[branch] } } : refuse(404, 'Not Found'))],
    ['GET', /^contents\/(.+)\?ref=([a-f0-9]{40})$/, (path, sha) => ({ content: Buffer.from(github.trees[github.commits[sha].tree][path]).toString('base64') })],
    ['GET', /^compare\/main\.\.\.(.+)$/, branch => {
      const merged = new Set(), commits = [];
      for (let sha = github.refs.main; sha; sha = github.commits[sha].parents[0]) merged.add(sha);
      for (let sha = github.refs[branch]; sha && !merged.has(sha); sha = github.commits[sha].parents[0]) commits.unshift({ commit: { message: github.commits[sha].message } });
      return { ahead_by: commits.length, commits };
    }],
    ['GET', /^git\/commits\/([a-f0-9]{40})$/, sha => ({ tree: { sha: github.commits[sha].tree } })],
    ['POST', /^git\/trees$/, body => ({ sha: tree({ ...github.trees[body.base_tree], ...Object.fromEntries(body.tree.map(entry => [entry.path, entry.content])) }) })],
    ['POST', /^git\/commits$/, body => ({ sha: commit(body.tree, body.message, body.parents) })],
    ['POST', /^git\/refs$/, body => { const branch = body.ref.replace('refs/heads/', ''); if (github.refs[branch]) refuse(422, 'Reference already exists'); move(branch, body.sha); }],
    ['PATCH', /^git\/refs\/heads\/(.+)$/, (branch, body) => { assert.equal(body.force, true); move(branch, body.sha); }],
    ['DELETE', /^git\/refs\/heads\/(.+)$/, branch => { delete github.refs[branch]; }],
    ['GET', /^pulls\?state=open&base=main&head=IsogiE:(.+)$/, branch => open(branch)],
    ['POST', /^pulls$/, (body, token) => {
      if (token !== 'update') refuse(403, 'GitHub Actions is not permitted to create or approve pull requests.');
      if (open(body.head).length) refuse(422, `A pull request already exists for IsogiE:${body.head}.`);
      const pull = { ...body, number: 200 + github.pulls.length, state: 'open', html_url: `https://github.test/pull/${200 + github.pulls.length}` };
      github.pulls.push(pull); github.tested.push(github.refs[body.head]);
      return pull;
    }],
    ['PATCH', /^pulls\/(\d+)$/, (number, body) => { assert.deepEqual(body, { state: 'closed' }); github.pulls.find(pull => pull.number === Number(number)).state = 'closed'; }],
    ['POST', /^actions\/workflows\/runtime\.yml\/dispatches$/, body => { github.started.push(body); }],
    ['GET', /^commits\/([a-f0-9]{40})\/check-runs\?per_page=100$/, sha => ({ check_runs: github.checks[sha] || [] })],
    ['PUT', /^pulls\/(\d+)\/merge$/, (number, body) => {
      const pull = github.pulls.find(candidate => candidate.number === Number(number)), head = github.refs[pull.head];
      if (pull.state !== 'open' || body.sha !== head || github.commits[head].parents[0] !== github.refs.main) refuse(405, 'Pull Request is not mergeable');
      if (requiredChecks(github.checks[head], head) !== 'success') refuse(405, '2 of 2 required status checks are expected.');
      github.refs.main = commit(github.commits[head].tree, body.commit_title, [github.refs.main]);
      Object.assign(pull, { state: 'closed', merged: body });
    }],
    ['GET', /^actions\/workflows\/runtime\.yml\/runs\?per_page=30$/, () => ({ workflow_runs: runs })],
  ];
  const client = token => (endpoint, { method = 'GET', body } = {}) => {
    if (method !== 'GET') (token === 'update' ? github.opened : github.writes).push(`${method} ${endpoint}`);
    // The update token has the "Pull requests" permission only.
    if (token === 'update' && !/^repos\/IsogiE\/Brick\/pulls(\/|\?|$)/.test(endpoint)) refuse(403, 'Resource not accessible by personal access token');
    if (token === 'update' && /\/merge$/.test(endpoint)) refuse(403, 'Resource not accessible by personal access token');
    if (endpoint === `repos/IsogiE/Brick-Releases/releases/tags/${release.tag_name}` && method === 'GET') return release;
    for (const [verb, pattern, handle] of routes) {
      const match = method === verb && endpoint.startsWith('repos/IsogiE/Brick/') && endpoint.slice('repos/IsogiE/Brick/'.length).match(pattern);
      if (match) return handle(...match.slice(1), ...(body === undefined ? [] : [body]), token) ?? null;
    }
    return refuse(404, 'Not Found');
  };
  github.api = client('actions'); github.open = client('update');
  return github;
}
const step = (stage, version) => ({ stage, version, sha256: 'b'.repeat(64), signer: 'A'.repeat(40), run: 'https://github.test/run/1' });
// Each wait is one turn of the clock: the test decides what GitHub does in it.
const run = (github, plan, turns = [], open = github.open) => apply(plan, { gh: github.api, open,
  wait: async () => { const turn = turns.shift(); assert(turn, 'waited too often'); turn(); } });
const pulls = github => github.pulls.map(pull => [pull.number, pull.merged ? 'merged' : pull.state]);

test('a source update is tested, merged and followed by the runtime build', async () => {
  const github = repository({}), { next } = github, branch = `automatic-webkitgtk-${next}-source`, main = github.refs.main;
  await run(github, step('source', next), [() => github.finish(github.refs[branch], 'success')]);
  assert.deepEqual(sourcePin(github.file('packaging/linux/build-runtime-artifact.sh')), { version: next, sha256: 'b'.repeat(64) });
  assert.equal(github.file('packaging/linux/runtime.lock.json'), read('packaging/linux/runtime.lock.json'));
  const [pull] = github.pulls;
  assert.deepEqual([pull.title, pull.base, pull.head, pull.state], [`Linux runtime: build WebKitGTK ${next}`, 'main', branch, 'closed']);
  assert.deepEqual([pull.merged.merge_method, pull.merged.commit_title], ['squash', `Linux runtime: build WebKitGTK ${next} (#200)`]);
  assert.deepEqual(github.commits[github.refs.main].parents, [main]);
  assert.deepEqual(github.tested, [pull.merged.sha]);
  assert.deepEqual(github.started, [{ ref: 'main', inputs: { publish: 'true' } }]);
  assert.equal(github.refs[branch], undefined);
});

test('the update token opens the pull request and does nothing else', async () => {
  const github = repository({}), { next } = github, branch = `automatic-webkitgtk-${next}-source`;
  await run(github, step('source', next), [() => github.finish(github.refs[branch], 'success')]);
  assert.deepEqual(github.opened, ['POST repos/IsogiE/Brick/pulls']);
  assert.deepEqual(github.writes.filter(write => /pulls/.test(write)), ['PUT repos/IsogiE/Brick/pulls/200/merge']);
});
test('the Actions token cannot stand in for the update token', async () => {
  const github = repository({}), main = github.refs.main;
  await assert.rejects(run(github, step('source', github.next), [], github.api), /not permitted to create or approve pull requests/);
  await assert.rejects(run(github, step('source', github.next), [], null), /The update token is missing/);
  assert.equal(github.refs.main, main); assert.deepEqual(github.pulls, []);
});

test('a pin is tested and merged, and starts no build', async () => {
  const github = repository({ building: pinFixture().version }), { next, release } = github, branch = `automatic-webkitgtk-${next}-pin`;
  await run(github, step('pin', next), [() => github.finish(github.refs[branch], 'success')]);
  const lock = JSON.parse(github.file('packaging/linux/runtime.lock.json'));
  assert.deepEqual([lock.version, lock.tag, lock.sha256, lock.bytes], [next, release.tag_name, 'd'.repeat(64), 45_000_000]);
  assert.equal(github.file('scripts/check-release-runtime.mjs').split(release.tag_name).length, 3);
  assert.equal(github.pulls[0].merged.commit_title, `Pin WebKitGTK runtime ${next} (#200)`);
  assert.deepEqual(github.started, []);
  assert.equal(github.refs[branch], undefined);
});

test('failed checks stop the update with the pull request left open', async () => {
  const github = repository({}), { next } = github, branch = `automatic-webkitgtk-${next}-source`, main = github.refs.main;
  await assert.rejects(run(github, step('source', next), [() => github.finish(github.refs[branch], 'failure')]), /The checks failed on https:\/\/github\.test\/pull\/200/);
  assert.equal(github.refs.main, main); assert.deepEqual(pulls(github), [[200, 'open']]); assert.deepEqual(github.started, []);
  // The next run cuts the branch again and gives it a new pull request, which can merge.
  await run(github, step('source', next), [() => github.finish(github.refs[branch], 'success')]);
  assert.deepEqual(pulls(github), [[200, 'closed'], [201, 'merged']]); assert.equal(github.started.length, 1);
  assert.match(github.pulls[1].body, /\n\nReplaces #200\.$/); assert.doesNotMatch(github.pulls[0].body, /Replaces/);
});

test('when main moves during the checks the branch is cut again from the new main', async () => {
  const github = repository({}), { next } = github, branch = `automatic-webkitgtk-${next}-source`;
  await run(github, step('source', next), [() => github.push('another pull request'), () => github.finish(github.refs[branch], 'success')]);
  assert.equal(github.tested.length, 2); assert.notEqual(github.tested[0], github.tested[1]);
  assert.equal(github.commits[github.commits[github.refs.main].parents[0]].message, 'another pull request');
  assert.deepEqual(pulls(github), [[200, 'closed'], [201, 'merged']]); assert.equal(github.pulls[1].merged.sha, github.tested[1]);
});
test('when main moves just as the checks pass the branch is cut again as well', async () => {
  const github = repository({}), { next } = github, branch = `automatic-webkitgtk-${next}-source`;
  await run(github, step('source', next), [() => { github.finish(github.refs[branch], 'success'); github.push('another pull request'); },
    () => github.finish(github.refs[branch], 'success')]);
  assert.deepEqual(pulls(github), [[200, 'closed'], [201, 'merged']]); assert.equal(github.pulls[1].merged.sha, github.tested[1]);
});
test('a main that keeps moving stops the update after three rounds', async () => {
  const github = repository({}), move = () => github.push('another pull request');
  await assert.rejects(run(github, step('source', github.next), [move, move, move]), /Main changed three times/);
  assert.deepEqual(pulls(github), [[200, 'closed'], [201, 'closed'], [202, 'open']]); assert.deepEqual(github.started, []);
});

test('a branch with someone else\'s commits is left alone', async () => {
  const github = repository({}), { next } = github, branch = `automatic-webkitgtk-${next}-source`;
  await assert.rejects(run(github, step('source', next), [() => github.finish(github.refs[branch], 'failure')]));
  // A person pushes a commit to the open pull request.
  github.refs[branch] = github.api('repos/IsogiE/Brick/git/commits', { method: 'POST', body: { message: 'a fix by hand', tree: github.commits[github.refs[branch]].tree, parents: [github.refs[branch]] } }).sha;
  const head = github.refs[branch]; github.writes.length = 0; github.opened.length = 0;
  await assert.rejects(run(github, step('source', next)), /has changes this update did not make/);
  assert.equal(github.refs[branch], head); assert.deepEqual(github.writes, []); assert.deepEqual(github.opened, []);
  assert.deepEqual(pulls(github), [[200, 'open']]);
});

test('the build step starts one build and never a second beside it', async () => {
  const idle = repository({ building: pinFixture().version });
  await run(idle, step('build', idle.next));
  assert.deepEqual(idle.writes, ['POST repos/IsogiE/Brick/actions/workflows/runtime.yml/dispatches']);
  const busy = repository({ building: pinFixture().version, runs: [{ status: 'in_progress', html_url: 'https://github.test/run/9' }, { status: 'completed' }] });
  await run(busy, step('build', busy.next));
  assert.deepEqual(busy.writes, []);
});

for (const [name, plan] of [
  ['an unknown step', github => step('release', github.next)], ['a release of another series', () => step('source', '2.99.0')],
  ['a release main does not build', () => step('pin', '2.0.1')], ['an unverified source', github => ({ ...step('source', github.next), sha256: '' })],
  ['a pin for another checksum', github => ({ ...step('pin', github.next), sha256: 'c'.repeat(64) })],
]) test(`${name} is refused before anything is written`, async () => {
  const github = repository({ building: name.includes('pin') ? pinFixture().version : undefined });
  await assert.rejects(run(github, plan(github)));
  assert.deepEqual(github.writes, []);
});
