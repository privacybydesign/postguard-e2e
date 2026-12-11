// The nightly report decides whether anyone hears about a red nightly, so the
// cases here are the ways it could stay quiet or get noisy: a run still in
// progress, a nightly that stopped running, a body that changes every night,
// an API read that fails. The last block holds the workflow to the script.
//
// These run on every pull request through version-sweep.yml's `unit` job.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { NIGHTLIES, STALE_AFTER_HOURS, findingFor, latestCompleted } from './nightly-report.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const SCRIPT = join(here, 'nightly-report.mjs');
const REPO_URL = 'https://github.com/privacybydesign/postguard-e2e';

const NOW = new Date('2026-12-10T06:30:00Z');
const hoursAgo = (hours) => new Date(NOW.getTime() - hours * 3_600_000).toISOString();
const run = (id, conclusion, hours, status = 'completed') => ({
  id,
  status,
  conclusion: status === 'completed' ? conclusion : null,
  created_at: hoursAgo(hours + 0.2),
  updated_at: hoursAgo(hours),
});
const job = (name, conclusion) => ({ name, status: 'completed', conclusion });
const find = (args) => findingFor({ file: 'e2e.yml', now: NOW, repoUrl: REPO_URL, ...args });

// --- what counts as a finding ------------------------------------------------

test('a nightly whose latest scheduled run succeeded is no finding', () => {
  assert.equal(find({ runs: [run(2, 'success', 3), run(1, 'failure', 27)] }), null);
});

test('a nightly whose latest scheduled run failed is a finding that names the jobs', () => {
  const finding = find({
    runs: [run(2, 'failure', 3), run(1, 'success', 27)],
    jobs: [job('fmt', 'success'), job('compat', 'failure'), job('golden-flow', 'skipped')],
  });
  assert.equal(finding.key, 'nightly/e2e');
  assert.equal(finding.title, 'nightly e2e is red');
  assert.match(finding.body, /its latest run ended as `failure`/);
  assert.match(finding.body, /^Not green: `compat` \(failure\)$/m);
  assert.doesNotMatch(finding.body, /fmt|golden-flow/, 'a green job and a skipped job are not listed');
  assert.match(finding.body, /actions\/workflows\/e2e\.yml\?query=event%3Aschedule\+branch%3Amain$/);
});

test('a run still in progress is not judged: the latest completed run counts', () => {
  const stillRunning = run(3, null, 0, 'in_progress');
  assert.equal(latestCompleted([stillRunning, run(2, 'success', 24)]).id, 2);
  assert.equal(find({ runs: [stillRunning, run(2, 'success', 24)] }), null);
  assert.equal(
    find({ runs: [stillRunning, run(2, 'failure', 24)], jobs: [job('compat', 'failure')] }).title,
    'nightly e2e is red',
  );
});

test('a cancelled or timed-out job is not green', () => {
  const finding = find({
    runs: [run(2, 'cancelled', 3)],
    jobs: [job('golden-flow', 'cancelled'), job('compat', 'timed_out')],
  });
  assert.match(finding.body, /^Not green: `compat` \(timed_out\), `golden-flow` \(cancelled\)$/m);
});

test('a run that ended with no job at all still is a finding', () => {
  const finding = find({ runs: [run(2, 'startup_failure', 3)], jobs: [] });
  assert.match(finding.body, /ended as `startup_failure`/);
  assert.match(finding.body, /^No job reported a result\.$/m);
});

// --- the nightly that reports nothing ---------------------------------------

test('a nightly with no scheduled run at all is a finding', () => {
  const finding = find({ runs: [] });
  assert.equal(finding.title, 'nightly e2e has not run');
  assert.equal(find({ runs: [run(1, null, 0, 'queued')] }).title, 'nightly e2e has not run');
});

test('a nightly whose last run is older than the limit has stopped running, green or not', () => {
  const finding = find({ runs: [run(1, 'success', STALE_AFTER_HOURS + 1)] });
  assert.equal(finding.title, 'nightly e2e has stopped running');
  assert.match(finding.body, /completed on 2026-12-08 \(UTC\), more than 36 hours ago/);
  assert.equal(find({ runs: [run(1, 'success', STALE_AFTER_HOURS - 1)] }), null);
});

test('a run with no usable date is not taken for a fresh one', () => {
  const undated = { id: 1, status: 'completed', conclusion: 'success', created_at: 'nonsense' };
  assert.throws(() => find({ runs: [undated] }), RangeError);
});

// --- the body must not change from one red night to the next ----------------

test('the same failing jobs give the same body on another night, in another order', () => {
  const first = find({
    runs: [run(11, 'failure', 3)],
    jobs: [job('compat', 'failure'), job('corpus / crypto-fixtures', 'failure')],
  });
  const second = findingFor({
    file: 'e2e.yml',
    now: new Date(NOW.getTime() + 24 * 3_600_000),
    repoUrl: REPO_URL,
    runs: [{ ...run(12, 'failure', 3), updated_at: hoursAgo(-21) }, run(11, 'failure', 27)],
    jobs: [job('corpus / crypto-fixtures', 'failure'), job('compat', 'failure')],
  });
  assert.equal(second.body, first.body, 'a body that differs per night makes the filer comment every night');
  assert.doesNotMatch(first.body, /runs\/\d+/, 'a run link changes every night');
});

test('a different set of failing jobs gives a different body', () => {
  const one = find({ runs: [run(1, 'failure', 3)], jobs: [job('compat', 'failure')] });
  const two = find({ runs: [run(1, 'failure', 3)], jobs: [job('compat', 'failure'), job('fmt', 'failure')] });
  assert.notEqual(one.body, two.body);
});

test('every key is one the filer accepts', () => {
  for (const file of NIGHTLIES) {
    const { key } = findingFor({ file, runs: [], now: NOW, repoUrl: REPO_URL });
    assert.match(key, /^[A-Za-z0-9._:/-]+$/);
  }
});

// --- the script, against a stub API -----------------------------------------

/** Serves `routes` (path prefix -> [status, body]) and runs the script against it. */
async function runScript(routes) {
  const server = createServer((req, res) => {
    const hit = Object.entries(routes).find(([prefix]) => req.url.startsWith(prefix));
    const [status, body] = hit ? hit[1] : [404, { message: 'Not Found' }];
    res.writeHead(status, { 'content-type': 'application/json' });
    res.end(JSON.stringify(body));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const child = spawn(process.execPath, [SCRIPT], {
      env: {
        PATH: process.env.PATH,
        NIGHTLY_REPORT_API: `http://127.0.0.1:${server.address().port}`,
        GITHUB_REPOSITORY: 'o/r',
        GITHUB_SERVER_URL: 'https://github.com',
      },
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => (stdout += chunk));
    child.stderr.on('data', (chunk) => (stderr += chunk));
    const status = await new Promise((resolve) => child.on('close', resolve));
    return { status, stdout, stderr };
  } finally {
    server.close();
  }
}

// Fresh relative to the real clock, which is what the script reads.
const fresh = (id, conclusion) => ({
  id,
  status: 'completed',
  conclusion,
  created_at: new Date(Date.now() - 3_700_000).toISOString(),
  updated_at: new Date(Date.now() - 3_600_000).toISOString(),
});
const runsOf = (file) => `/repos/o/r/actions/workflows/${file}/runs`;
const allGreen = Object.fromEntries(NIGHTLIES.map((file, i) => [runsOf(file), [200, { workflow_runs: [fresh(i + 1, 'success')] }]]));

test('script: every nightly green prints [] and exits 0', async () => {
  const r = await runScript(allGreen);
  assert.deepEqual(JSON.parse(r.stdout), []);
  assert.equal(r.status, 0, r.stderr);
});

test('script: a red nightly is printed as a finding and exits 1', async () => {
  const r = await runScript({
    ...allGreen,
    [runsOf('e2e.yml')]: [200, { workflow_runs: [fresh(7, 'failure')] }],
    '/repos/o/r/actions/runs/7/jobs': [200, { jobs: [job('compat', 'failure')] }],
  });
  const findings = JSON.parse(r.stdout);
  assert.deepEqual(
    findings.map((f) => f.key),
    ['nightly/e2e'],
  );
  assert.match(findings[0].body, /Not green: `compat` \(failure\)/);
  assert.match(findings[0].body, /https:\/\/github\.com\/o\/r\/actions\/workflows\/e2e\.yml/);
  assert.equal(r.status, 1, r.stderr);
});

test('script: a nightly whose runs cannot be read exits 2 and still prints the others', async () => {
  const r = await runScript({
    ...allGreen,
    [runsOf('e2e.yml')]: [200, { workflow_runs: [fresh(7, 'failure')] }],
    '/repos/o/r/actions/runs/7/jobs': [200, { jobs: [job('compat', 'failure')] }],
    [runsOf('version-sweep.yml')]: [500, { message: 'boom' }],
  });
  assert.deepEqual(
    JSON.parse(r.stdout).map((f) => f.key),
    ['nightly/e2e'],
  );
  assert.match(r.stderr, /^::error::could not read the scheduled runs of version-sweep\.yml: .*500/m);
  assert.equal(r.status, 2);
});

test('script: an answer without a runs list is a failed read, not an empty nightly', async () => {
  const r = await runScript({ ...allGreen, [runsOf('compat-bump.yml')]: [200, { message: 'unexpected' }] });
  assert.deepEqual(JSON.parse(r.stdout), []);
  assert.match(r.stderr, /::error::could not read the scheduled runs of compat-bump\.yml/);
  assert.equal(r.status, 2);
});

test('script: unreadable jobs of a red run are a failed read too', async () => {
  const r = await runScript({ ...allGreen, [runsOf('e2e.yml')]: [200, { workflow_runs: [fresh(7, 'failure')] }] });
  assert.deepEqual(JSON.parse(r.stdout), []);
  assert.equal(r.status, 2);
});

// --- the workflow -------------------------------------------------------------

const workflows = join(here, '..', '.github', 'workflows');
// Comment lines are dropped first: a match on the prose proves nothing about the YAML.
const read = (name) =>
  readFileSync(join(workflows, name), 'utf8')
    .split('\n')
    .filter((line) => !line.trim().startsWith('#'))
    .join('\n');
const scheduled = (name) => /^ {2}schedule:$/m.test(read(name));

test('every scheduled workflow is watched, and nothing else is', () => {
  const nightlies = readdirSync(workflows)
    .filter((name) => name.endsWith('.yml') && name !== 'nightly-report.yml')
    .filter(scheduled)
    .sort();
  assert.deepEqual(
    [...NIGHTLIES].sort(),
    nightlies,
    'NIGHTLIES in src/nightly-report.mjs has to list every workflow with a `schedule:` trigger; ' +
      'a nightly missing from it can be red for weeks without an issue',
  );
});

test('nightly-report.yml runs the script on a schedule and hands its findings to the filer', () => {
  const yaml = read('nightly-report.yml');
  assert.ok(scheduled('nightly-report.yml'), 'the report has to run without anyone pushing');
  assert.match(yaml, /node src\/nightly-report\.mjs > findings\.json/);
  assert.match(yaml, /uses: privacybydesign\/github-workflows\/actions\/file-issues@v1$/m);
  assert.match(yaml, /^ {10}findings: findings\.json$/m);
  assert.match(yaml, /^ {10}checker-exit: \$\{\{ steps\.check\.outputs\.exit \}\}$/m);
  for (const permission of ['actions: read', 'issues: write']) {
    assert.match(yaml, new RegExp(`^ {6}${permission}$`, 'm'), `the report job needs ${permission}`);
  }
});

test('one label for all nightlies, because one checker knows every finding', () => {
  // The filer closes an issue under its label whose key is not in the findings.
  // That is only right while a single run lists every nightly: split the
  // report over several jobs with one label and each would close the others'.
  const yaml = read('nightly-report.yml');
  assert.equal(yaml.match(/actions\/file-issues@/g).length, 1);
  assert.match(yaml, /^ {10}label: nightly$/m);
});
