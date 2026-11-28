import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { accountTarget } from './account.ts';

test('opening the panel targets the saved Guest server without discovery', () => {
  const guest = { name: 'LAN', origin: 'http://depot.local', authenticated: false };
  assert.equal(accountTarget([guest], undefined, false), guest);
  const other = { name: 'Other', origin: 'https://depot.example' };
  assert.equal(accountTarget([guest], other, false), other);
  assert.equal(accountTarget([guest], undefined, true), undefined);
  assert.equal(accountTarget([], undefined, false), undefined);
});
