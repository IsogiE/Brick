// Main runs no CI of its own. A main commit may be released only if it came
// from a merged pull request whose head passed the required checks and whose
// tree is byte-for-byte the tree of that tested head. Branch protection
// requires an up-to-date branch, so a merge does not change the tree.
export const SOURCE_REPO = 'IsogiE/Brick';
export const REQUIRED_CHECKS = ['Linux', 'Windows'];
export const GITHUB_ACTIONS_APP = 15368;
const sha = /^[a-f0-9]{40}$/;

export function checkTestedMerge({ commit, commitTree, pulls, headTree, checks }) {
  if (!sha.test(commit || '') || !sha.test(commitTree || '')) return { ok: false, reason: 'Invalid release commit.' };
  const merged = (Array.isArray(pulls) ? pulls : []).filter(pull => pull?.merged_at && pull.merge_commit_sha === commit
    && pull.base?.ref === 'main' && pull.base?.repo?.full_name === SOURCE_REPO);
  if (merged.length !== 1) return { ok: false, reason: 'The release commit is not the merge of exactly one pull request into main.' };
  const head = merged[0].head?.sha;
  if (!sha.test(head || '')) return { ok: false, reason: 'The merged pull request has no head commit.' };
  if (headTree !== commitTree) return { ok: false, reason: `Main's tree differs from the tested head of #${merged[0].number}.` };
  for (const name of REQUIRED_CHECKS) {
    const latest = (Array.isArray(checks) ? checks : [])
      .filter(check => check.name === name && check.app?.id === GITHUB_ACTIONS_APP && check.head_sha === head)
      .sort((a, b) => b.id - a.id)[0];
    if (latest?.status !== 'completed' || latest.conclusion !== 'success') {
      return { ok: false, reason: `Required check ${name} did not pass on #${merged[0].number}.` };
    }
  }
  return { ok: true, pull: merged[0].number, head, reason: `Tested in #${merged[0].number} at ${head}.` };
}

// Reads the facts above through the GitHub API with the workflow's read token.
export function loadTestedMerge(api, commit) {
  const commitTree = api(`repos/${SOURCE_REPO}/commits/${commit}`).commit.tree.sha;
  const pulls = api(`repos/${SOURCE_REPO}/commits/${commit}/pulls?per_page=100`);
  const merged = pulls.filter(pull => pull?.merged_at && pull.merge_commit_sha === commit);
  if (merged.length !== 1 || !sha.test(merged[0].head?.sha || '')) return { commit, commitTree, pulls };
  const head = merged[0].head.sha;
  const headTree = api(`repos/${SOURCE_REPO}/commits/${head}`).commit.tree.sha;
  const checks = api(`repos/${SOURCE_REPO}/commits/${head}/check-runs?per_page=100`).check_runs;
  return { commit, commitTree, pulls, headTree, checks };
}
