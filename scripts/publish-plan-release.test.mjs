import { test } from 'node:test';
import assert from 'node:assert/strict';
import { planRelease } from './plan-release.mjs';
import { REQUIRED_CHECKS, checkTestedMerge } from './release-gate.mjs';

const commit = 'a'.repeat(40);
const head = 'b'.repeat(40);
const tree = 'e'.repeat(40);
const passing = REQUIRED_CHECKS.map((name, id) => ({ id, name, app: { id: 15368 }, head_sha: head, status: 'completed', conclusion: 'success' }));
const pull = { number: 7, merged_at: '2026-12-03T00:00:00Z', merge_commit_sha: commit, head: { sha: head },
  base: { ref: 'main', repo: { full_name: 'IsogiE/Brick' } } };
const tested = { commit, commitTree: tree, pulls: [pull], headTree: tree, checks: passing };
const base = { event: 'push', ref: 'refs/heads/main', commit, mainSha: commit,
  cargoToml: '[package]\nversion = "0.8.1"\n', published: false, tested };

test('an unpublished version merged from a tested pull request releases', () => {
  const plan = planRelease(base);
  assert.equal(plan.release, true);
  assert.equal(plan.version, '0.8.1');
  assert.equal(planRelease({ ...base, event: 'workflow_dispatch' }).release, true);
});

test('nothing releases twice, early, from other branches or from untested trees', () => {
  const cases = {
    published: { published: true },
    stale: { mainSha: 'c'.repeat(40) },
    prerelease: { cargoToml: 'version = "0.8.1-rc1"\n' },
    otherEvent: { event: 'pull_request' },
    otherBranch: { ref: 'refs/heads/feature' },
    untested: { tested: undefined },
    directPush: { tested: { ...tested, pulls: [] } },
    unmerged: { tested: { ...tested, pulls: [{ ...pull, merged_at: null }] } },
    otherMerge: { tested: { ...tested, pulls: [{ ...pull, merge_commit_sha: 'd'.repeat(40) }] } },
    otherBase: { tested: { ...tested, pulls: [{ ...pull, base: { ref: 'dev', repo: { full_name: 'IsogiE/Brick' } } }] } },
    otherRepo: { tested: { ...tested, pulls: [{ ...pull, base: { ref: 'main', repo: { full_name: 'fork/Brick' } } }] } },
    twoPulls: { tested: { ...tested, pulls: [pull, { ...pull, number: 8 }] } },
    treeChanged: { tested: { ...tested, headTree: 'f'.repeat(40) } },
    pending: { tested: { ...tested, checks: passing.map(check => check.name === 'Windows' ? { ...check, status: 'in_progress', conclusion: null } : check) } },
    failed: { tested: { ...tested, checks: passing.map(check => check.name === 'Linux' ? { ...check, conclusion: 'failure' } : check) } },
    missing: { tested: { ...tested, checks: passing.slice(1) } },
    otherCommit: { tested: { ...tested, checks: passing.map(check => ({ ...check, head_sha: 'c'.repeat(40) })) } },
    otherApp: { tested: { ...tested, checks: passing.map(check => ({ ...check, app: { id: 1 } })) } },
  };
  for (const [name, change] of Object.entries(cases)) {
    assert.equal(planRelease({ ...base, ...change }).release, false, name);
  }
});

test('a later failed re-run of a required check blocks the release', () => {
  const rerun = { ...passing[0], id: 99, conclusion: 'failure' };
  assert.equal(checkTestedMerge({ ...tested, checks: [...passing, rerun] }).ok, false);
});
