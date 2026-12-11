// Which nightlies are red? The checker behind nightly-report.yml (issue #56).
//
// A scheduled run that fails blocks nobody, so nobody reads it: the `e2e`
// nightly was red ten nights in a row in December 2026 and `version-sweep`
// for its first three months. This reads the latest scheduled run of every
// nightly on `main` and prints what is not green as findings, which
// nightly-report.yml hands to the fleet's issue filer. The filer opens one
// issue per finding, comments when its text changes and closes it when the
// finding is gone.
//
// Two things count as a finding:
//   - the latest completed scheduled run did not succeed;
//   - no scheduled run has completed for STALE_AFTER_HOURS. A nightly that
//     stopped running reports nothing at all, which reads as green anywhere
//     else.
//
// A finding's body holds nothing that changes from one red night to the next
// (no run id, no run link), only which jobs are not green. The filer comments
// when a body changes, so a body with tonight's run in it would mean a comment
// every night.
//
// Output: the findings as JSON on stdout, for the filer; diagnostics on stderr.
// Exit code: 0 no finding, 1 findings, 2 a nightly's runs could not be read.
// On 2 the findings that could be read are still printed, and the filer then
// closes nothing: an unread nightly says nothing about whether it cleared.
//
// Usage: node src/nightly-report.mjs > findings.json
// Auth: GH_TOKEN or GITHUB_TOKEN, with `actions: read`.

import { isMain } from './is-main.mjs';

/**
 * The scheduled workflows this watches, by file name. nightly-report.test.mjs
 * holds this list to every workflow in .github/workflows with a `schedule:`
 * trigger, so a new nightly cannot go unwatched.
 */
export const NIGHTLIES = ['e2e.yml', 'version-sweep.yml', 'compat-bump.yml'];

/** A nightly whose last scheduled run completed longer ago than this has stopped running. */
export const STALE_AFTER_HOURS = 36;

const nameOf = (file) => file.replace(/\.ya?ml$/, '');

/** The newest run that has finished. The API lists runs newest first. */
export function latestCompleted(runs) {
  return runs.find((run) => run.status === 'completed') ?? null;
}

/**
 * The finding for one nightly, or null when it is green.
 *
 * @param {object} args
 * @param {string} args.file workflow file name, e.g. `e2e.yml`
 * @param {object[]} args.runs its scheduled runs on main, newest first
 * @param {object[]} args.jobs the jobs of its latest completed run (only read when that run is not green)
 * @param {Date} args.now
 * @param {string} args.repoUrl e.g. `https://github.com/privacybydesign/postguard-e2e`
 */
export function findingFor({ file, runs, jobs = [], now, repoUrl }) {
  const name = nameOf(file);
  const key = `nightly/${name}`;
  const runsUrl = `${repoUrl}/actions/workflows/${file}?query=event%3Aschedule+branch%3Amain`;
  const footer = `Scheduled runs: ${runsUrl}`;

  const latest = latestCompleted(runs);
  if (!latest) {
    return {
      key,
      title: `nightly ${name} has not run`,
      body: `No scheduled run of \`${name}\` on \`main\` has completed.\n\n${footer}`,
    };
  }

  const finished = new Date(latest.updated_at ?? latest.created_at);
  const hours = (now.getTime() - finished.getTime()) / 3_600_000;
  if (!(hours <= STALE_AFTER_HOURS)) {
    return {
      key,
      title: `nightly ${name} has stopped running`,
      body:
        `The last scheduled run of \`${name}\` on \`main\` completed on ` +
        `${finished.toISOString().slice(0, 10)} (UTC), more than ${STALE_AFTER_HOURS} hours ago.\n\n${footer}`,
    };
  }

  if (latest.conclusion === 'success') return null;

  // Sorted, so the same failing jobs give the same body whatever order the API
  // lists them in. A skipped job is not a failed one.
  const notGreen = jobs
    .filter((job) => job.conclusion !== 'success' && job.conclusion !== 'skipped')
    .map((job) => `\`${job.name}\` (${job.conclusion ?? job.status})`)
    .sort();
  const which = notGreen.length ? `Not green: ${notGreen.join(', ')}` : 'No job reported a result.';
  return {
    key,
    title: `nightly ${name} is red`,
    body:
      `The scheduled \`${name}\` workflow on \`main\` is not green: its latest run ended as ` +
      `\`${latest.conclusion}\`.\n\n${which}\n\n${footer}`,
  };
}

async function main() {
  const repo = process.env.GITHUB_REPOSITORY || 'privacybydesign/postguard-e2e';
  const server = process.env.GITHUB_SERVER_URL || 'https://github.com';
  // The override exists for the tests, which answer from a local stub.
  const api = process.env.NIGHTLY_REPORT_API || 'https://api.github.com';
  const token = process.env.GH_TOKEN || process.env.GITHUB_TOKEN || '';

  const get = async (path) => {
    const res = await fetch(`${api}/repos/${repo}${path}`, {
      headers: {
        Accept: 'application/vnd.github+json',
        'X-GitHub-Api-Version': '2022-11-28',
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
    });
    if (!res.ok) throw new Error(`GET ${path}: ${res.status}`);
    return res.json();
  };

  const findings = [];
  let undetermined = false;
  for (const file of NIGHTLIES) {
    try {
      const listed = await get(`/actions/workflows/${file}/runs?event=schedule&branch=main&per_page=20`);
      if (!Array.isArray(listed.workflow_runs)) throw new Error('the answer holds no workflow_runs list');
      const runs = listed.workflow_runs;
      const latest = latestCompleted(runs);
      let jobs = [];
      if (latest && latest.conclusion !== 'success') {
        const answer = await get(`/actions/runs/${latest.id}/jobs?per_page=100`);
        if (!Array.isArray(answer.jobs)) throw new Error('the answer holds no jobs list');
        jobs = answer.jobs;
      }
      const finding = findingFor({ file, runs, jobs, now: new Date(), repoUrl: `${server}/${repo}` });
      console.error(`${nameOf(file)}: ${finding ? finding.title : 'green'}`);
      if (finding) findings.push(finding);
    } catch (error) {
      undetermined = true;
      console.error(`::error::could not read the scheduled runs of ${file}: ${error.message}`);
    }
  }

  process.stdout.write(`${JSON.stringify(findings, null, 2)}\n`);
  process.exitCode = undetermined ? 2 : findings.length ? 1 : 0;
}

if (isMain(import.meta.url)) await main();
