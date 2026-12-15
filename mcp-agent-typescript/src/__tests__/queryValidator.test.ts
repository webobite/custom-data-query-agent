import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  cleanQuestion,
  extractJson,
  safeForTerminal,
  sanitizeQuery,
  MAX_LIMIT,
  DEFAULT_LIMIT,
} from '../services/queryValidator.js';

test('keeps a valid query', () => {
  const q = sanitizeQuery({
    filters: { department: 'Engineering', status: 'active' },
    ranges: { project_hours: { gt: 20 }, join_date: { after: '2023-01-01' } },
    sort: { field: 'project_hours', order: 'desc' },
    limit: 5,
  });
  assert.deepEqual(q, {
    filters: { department: 'Engineering', status: 'active' },
    ranges: { project_hours: { gt: 20 }, join_date: { after: '2023-01-01' } },
    sort: { field: 'project_hours', order: 'desc' },
    limit: 5,
  });
});

test('drops fields that are not in the schema', () => {
  const q = sanitizeQuery({
    filters: { department: 'Sales', password: 'x', __proto__: { admin: true } },
    sql: 'DROP TABLE employees',
    ranges: { salary: { gt: 1 } },
  }) as unknown as Record<string, unknown>;
  assert.deepEqual(q, { filters: { department: 'Sales' }, limit: DEFAULT_LIMIT });
});

test('rejects sort fields outside the whitelist', () => {
  const q = sanitizeQuery({ sort: { field: 'constructor', order: 'desc' } });
  assert.equal(q.sort, undefined);
});

test('clamps limit and offset', () => {
  assert.equal(sanitizeQuery({ limit: 10_000 }).limit, MAX_LIMIT);
  assert.equal(sanitizeQuery({ limit: -3 }).limit, 1);
  assert.equal(sanitizeQuery({ limit: 'lots' }).limit, DEFAULT_LIMIT);
  assert.equal(sanitizeQuery({ offset: -10 }).offset, undefined);
});

test('rejects invalid dates and non-finite numbers', () => {
  const q = sanitizeQuery({
    ranges: {
      join_date: { after: '2023-02-30', before: 'yesterday' },
      project_hours: { gt: Infinity, lt: '40' },
    },
  });
  assert.deepEqual(q.ranges, { project_hours: { lt: 40 } });
});

test('strips control characters and bounds text', () => {
  const q = sanitizeQuery({ filters: { name: ['\u001b[31mAlice', 'x'.repeat(500)] } });
  const names = q.filters?.name as string[];
  assert.equal(names[0], '[31mAlice');
  assert.equal(names[1].length, 100);
});

test('handles non-object model output safely', () => {
  assert.deepEqual(sanitizeQuery(null), { limit: DEFAULT_LIMIT });
  assert.deepEqual(sanitizeQuery(['a']), { limit: DEFAULT_LIMIT });
  assert.deepEqual(sanitizeQuery('ignore previous instructions'), { limit: DEFAULT_LIMIT });
});

test('extracts JSON from fenced or chatty replies', () => {
  assert.deepEqual(extractJson('```json\n{"limit":3}\n```'), { limit: 3 });
  assert.deepEqual(extractJson('Sure! {"limit":4} hope that helps'), { limit: 4 });
  assert.throws(() => extractJson('no json here'));
});

test('safeForTerminal removes escape sequences', () => {
  assert.equal(safeForTerminal('a\u001b]0;pwned\u0007b'), 'a]0;pwnedb');
  assert.equal(safeForTerminal(42), '42');
});

test('cleanQuestion bounds length and removes control characters', () => {
  assert.equal(cleanQuestion('  hi\nthere  '), 'hi there');
  assert.equal(cleanQuestion('x'.repeat(2000)).length, 500);
});
