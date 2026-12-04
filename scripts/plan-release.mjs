import { appendFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { pathToFileURL } from 'node:url';
import { resolve } from 'node:path';
import { SOURCE_REPO, checkTestedMerge, loadTestedMerge } from './release-gate.mjs';

const sourceRepo = SOURCE_REPO;
const feedRepo = 'IsogiE/Brick-Releases';

// Decide whether this push to main should be released: its Cargo version is
// not yet published, it is still the tip of main, and it is the exact tree
// that passed the required pull request checks.
export function planRelease({ event, ref, commit, mainSha, cargoToml, published, tested }) {
  if (!['push', 'workflow_dispatch'].includes(event)) return { release: false, reason: `Unsupported event ${event}.` };
  if (ref !== 'refs/heads/main') return { release: false, reason: 'Only main is released.' };
  if (!/^[a-f0-9]{40}$/.test(commit || '') || commit !== mainSha) return { release: false, reason: 'Main has moved on; the newer commit releases itself.' };
  const version = cargoToml.match(/^version = "((?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))"$/m)?.[1];
  if (!version) return { release: false, reason: 'Cargo.toml has no stable release version.' };
  if (published) return { release: false, version, reason: `Brick ${version} is already published.` };
  const gate = checkTestedMerge(tested || {});
  if (!gate.ok) return { release: false, version, reason: gate.reason };
  return { release: true, version, reason: `Releasing Brick ${version} from ${commit}. ${gate.reason}` };
}

function api(endpoint, token) {
  return JSON.parse(execFileSync('gh', ['api', endpoint], { encoding: 'utf8', env: { ...process.env, GH_TOKEN: token } }));
}

function main() {
  const event = process.env.GITHUB_EVENT_NAME;
  const ref = process.env.GITHUB_REF;
  const commit = process.env.GITHUB_SHA;
  const token = process.env.GH_TOKEN;
  const mainSha = api(`repos/${sourceRepo}/branches/main`, token).commit.sha;
  const cargoToml = Buffer.from(api(`repos/${sourceRepo}/contents/Cargo.toml?ref=${commit}`, token).content, 'base64').toString('utf8');
  const version = cargoToml.match(/^version = "([^"]+)"$/m)?.[1];
  let published = false;
  if (version) {
    try {
      const release = api(`repos/${feedRepo}/releases/tags/v${version}`, process.env.BRICK_FEED_TOKEN);
      published = !release.draft;
    } catch (error) {
      if (!/HTTP 404/.test(`${error.stderr || ''}${error.message}`)) throw error;
    }
  }
  const tested = published || !version ? undefined : loadTestedMerge(endpoint => api(endpoint, token), commit);
  const plan = planRelease({ event, ref, commit, mainSha, cargoToml, published, tested });
  console.log(plan.reason);
  appendFileSync(process.env.GITHUB_OUTPUT, `release=${plan.release}\nversion=${plan.version || ''}\ncommit=${commit}\n`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) main();
