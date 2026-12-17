import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';

const compile = (source, tsx = false) => ts.transpileModule(source, { compilerOptions: {
  target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext,
  ...(tsx ? { jsx: ts.JsxEmit.ReactJSX } : {}),
} }).outputText;
const moduleUrl = source => `data:text/javascript;base64,${Buffer.from(source).toString('base64')}`;
const citations = compile(await readFile(new URL('./Citations.tsx', import.meta.url), 'utf8'), true)
  .replaceAll('"react/jsx-runtime"', JSON.stringify(import.meta.resolve('react/jsx-runtime')))
  .replaceAll("'react'", JSON.stringify(import.meta.resolve('react')));
const exporter = compile(await readFile(new URL('./export.ts', import.meta.url), 'utf8'))
  .replaceAll("'./Citations'", JSON.stringify(moduleUrl(citations)));
const { assistantChatMarkdown, messagePlainText } = await import(moduleUrl(exporter));

const meeting = { id: 'meeting-a', title: '회의 / ミーティング', createdAt: '2026-12-08T11:00:00Z' };
const sources = new Map([
  ['source-a', { id: 'source-a', offsetSeconds: 65.5, text: 'Not exported wholesale' }],
  ['source-b', { id: 'source-b', offsetSeconds: 3661, text: 'Not exported wholesale' }],
]);
const messages = [
  { role: 'user', text: '요약해 주세요.\n<script>test</script> ![image](https://example.invalid)', sourceIds: [] },
  { role: 'assistant', text: '결정 [[cite:v1:2,1]]', sourceIds: ['source-b', 'source-a'],
    contextThroughSeconds: 3661, contextSegmentCount: 12 },
  { role: 'user', text: '다음은?', sourceIds: [] },
];

test('copy includes only the selected answer with plain timestamps and original line breaks', () => {
  const answer = { ...messages[1], text: `*회의*\n${messages[1].text}` };
  assert.equal(messagePlainText(answer, sources, false), '*회의*\n결정 [01:05, 1:01:01]');
  assert.doesNotMatch(messagePlainText(answer, sources, true), /01:05|cite:v1/);
});

test('Markdown exports every saved turn, Unicode and readable field-local citations without changing data', () => {
  const before = JSON.stringify(messages);
  const md = assistantChatMarkdown(meeting, messages, sources, false);
  assert.match(md, /^# 회의 \/ ミーティング/);
  assert.match(md, /## 1\. You[\s\S]*## 2\. Assistant[\s\S]*## 3\. You/);
  assert.match(md, /결정 \\\[01:05, 1:01:01\\\]/);
  assert.match(md, /Transcript through 1:01:01 \(12 segments\)/);
  assert.match(md, /Sources for this saved answer: 01:05, 1:01:01/);
  assert.ok(md.includes('\\<script\\>'));
  assert.ok(md.includes('!\\[image\\](https://example.invalid)'));
  assert.ok(md.includes('Meeting created: 2026-12-08T11:00:00Z'), 'ordinary punctuation stays readable');
  assert.doesNotMatch(md, /cite:v1|source-a|source-b|Not exported wholesale/);
  assert.equal(JSON.stringify(messages), before);
});

test('line-start block syntax and HTML entities are neutralized; mid-line punctuation is not', () => {
  const md = assistantChatMarkdown(meeting, [{ role: 'user',
    text: '# Title\n> quote\n- item\n1. step\n===\nA-B. C+D (ok) &amp; R&D', sourceIds: [] }], sources, false);
  for (const expected of ['\\# Title', '\\> quote', '\\- item', '1\\. step', '\\===', 'A-B. C+D (ok) \\&amp; R&D']) {
    assert.ok(md.includes(expected), expected);
  }
});

test('stale, missing, ambiguous and legacy citations are never guessed in exports', () => {
  const stale = assistantChatMarkdown(meeting, messages, sources, true);
  assert.match(stale, /transcript has changed/);
  assert.doesNotMatch(stale, /\\\[01:05/);
  assert.match(stale, /Reference unavailable/);
  const invalidSources = new Map([['source-a', null]]);
  const md = assistantChatMarkdown(meeting, [
    { role: 'assistant', text: 'Legacy [e1] and [[cite:v1:1,2]]', sourceIds: ['source-a', 'missing'] },
  ], invalidSources, false);
  assert.doesNotMatch(md, /cite:|e1/);
  assert.equal((md.match(/Reference unavailable/g) ?? []).length, 4);
});

const panelSource = await readFile(new URL('./MeetingAssistant.tsx', import.meta.url), 'utf8');
const tree = ts.createSourceFile('MeetingAssistant.tsx', panelSource, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
let handler;
function visit(node) {
  if (ts.isFunctionDeclaration(node) && node.name?.text === 'exportChat') handler = node.getText(tree);
  ts.forEachChild(node, visit);
}
visit(tree);
assert.ok(handler);
function harness(overrides = {}) {
  const calls = [], notices = [], errors = [];
  let finished = 0;
  const context = {
    ready: true, data: { messages }, meeting, sources, stale: false,
    begin: operation => { assert.equal(operation, 'export'); return true; },
    assistantChatMarkdown, alive: { current: true },
    invoke: async (...args) => { calls.push(args); return 'C:\\chat.md'; },
    setNotice: value => notices.push(value), setError: value => errors.push(value),
    errorText: reason => String(reason), finish: () => { finished++; },
    ...overrides,
  };
  const run = vm.runInNewContext(`${compile(handler)}; exportChat`, context);
  return { run, calls, notices, errors, get finished() { return finished; } };
}

test('Export chat saves locally without inference and reports success only after saving', async () => {
  const h = harness();
  await h.run();
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0][0], 'export_assistant_chat');
  assert.equal(h.calls[0][1].meetingId, 'meeting-a');
  assert.equal(h.calls[0][1].markdown, assistantChatMarkdown(meeting, messages, sources, false));
  assert.deepEqual(h.notices, ['Chat exported to C:\\chat.md']);
  assert.equal(h.finished, 1);
});

test('export cancellation is not success; errors surface and empty or busy chats cannot export', async () => {
  const cancelled = harness({ invoke: async () => null });
  await cancelled.run();
  assert.deepEqual(cancelled.notices, []);
  assert.deepEqual(cancelled.errors, []);
  assert.equal(cancelled.finished, 1);
  const failed = harness({ invoke: async () => { throw new Error('Disk full'); } });
  await failed.run();
  assert.match(failed.errors[0], /Disk full/);
  assert.equal(failed.finished, 1);
  for (const patch of [{ ready: false }, { data: { messages: [] } }, { begin: () => false }]) {
    const h = harness(patch);
    await h.run();
    assert.equal(h.calls.length, 0);
    assert.equal(h.finished, 0);
  }
});
