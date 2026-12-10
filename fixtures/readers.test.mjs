//! `claimedPolicy` reads the pre-decrypt sender out of `inspect()` across the
//! `@e4a/pg-js` 3.0.0 rename. The pin in `package.json` installs one side of
//! that boundary at a time, so `npm run verify` only ever exercises one shape;
//! this holds both.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { claimedPolicy } from './readers.mjs';

const POLICY = { ts: 1704067200, con: [{ t: 'pbdf.sidn-pbdf.email.email', v: 'sender@sample.test' }] };

test('pg-js up to 2.x: `sender.raw` is the policy itself', () => {
  const inspected = { recipients: ['alice'], sender: { email: null, attributes: [], raw: POLICY } };
  assert.deepEqual(claimedPolicy(inspected), POLICY);
});

test('pg-js from 3.0.0: `claimedSender.raw.public` is the policy', () => {
  const inspected = {
    recipients: ['alice'],
    claimedSender: { email: 'sender@sample.test', attributes: [], raw: { public: POLICY } },
  };
  assert.deepEqual(claimedPolicy(inspected), POLICY);
});

test('a header that claims no sender gives null in both shapes', () => {
  assert.equal(claimedPolicy({ recipients: [], sender: null }), null);
  assert.equal(claimedPolicy({ recipients: [], claimedSender: null }), null);
});

test('a 3.x result is never read under the old name', () => {
  // The verifier treats a missing identity as a reader that cannot tell who a
  // container claims to be from. Falling back to `sender` here would hide that
  // behind a value 3.x does not have.
  assert.equal(claimedPolicy({ recipients: [], claimedSender: null, sender: { raw: POLICY } }), null);
});
