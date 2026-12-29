const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function extractProtectJs() {
  const src = fs.readFileSync(path.join(__dirname, '..', 'src', 'engine.rs'), 'utf8');
  const m = src.match(/const PROTECT_JS: &str = r#"([\s\S]*?)"#;/);
  assert.ok(m, 'PROTECT_JS constant must exist in src/engine.rs');
  return m[1];
}

function makeEnv() {
  const sentMasks = [];
  const capListeners = new Map();
  const bubListeners = new Map();
  const add = (type, fn, cap) => {
    const map = cap ? capListeners : bubListeners;
    if (!map.has(type)) map.set(type, []);
    map.get(type).push(fn);
  };
  const rem = (type, fn, cap) => {
    const map = cap ? capListeners : bubListeners;
    const arr = map.get(type);
    if (!arr) return;
    const idx = arr.indexOf(fn);
    if (idx >= 0) arr.splice(idx, 1);
  };
  const dispatch = (type, ev) => {
    ev.defaultPrevented = false;
    ev.preventDefault = () => { ev.defaultPrevented = true; };
    for (const fn of [...(capListeners.get(type) || [])]) fn(ev);
    for (const fn of [...(bubListeners.get(type) || [])]) fn(ev);
    return ev;
  };
  class HTMLVideoElement {}
  class FormData {}
  class Blob {}
  class FakeEventTarget {}
  FakeEventTarget.prototype.addEventListener = function(type, fn, cap) {
    add(type, fn, !!cap);
  };
  const sandbox = {
    window: null,
    document: {},
    chrome: { webview: { postMessage: (msg) => sentMasks.push(msg.__hyunProtect) } },
    addEventListener: (t, fn, cap) => add(t, fn, !!cap),
    removeEventListener: (t, fn, cap) => rem(t, fn, !!cap),
    setTimeout: (fn) => { sandbox._timers.push(fn); return sandbox._timers.length; },
    _timers: [],
    EventTarget: FakeEventTarget,
    HTMLVideoElement,
    FormData,
    Blob,
    fetch: () => Promise.resolve({ ok: true }),
    navigator: { mediaDevices: { getUserMedia: null, getDisplayMedia: null } },
  };
  sandbox.window = sandbox;
  sandbox.document.addEventListener = FakeEventTarget.prototype.addEventListener.bind(sandbox.document);
  vm.createContext(sandbox);
  vm.runInContext(extractProtectJs(), sandbox);
  return { sandbox, sentMasks, add, dispatch, HTMLVideoElement, FormData, Blob };
}

test('prevented form submit preserves dirty protection mask', () => {
  const { sentMasks, add, dispatch } = makeEnv();
  const formA = { contains: (el) => el === ta };
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  // Trusted input sets dirty = 1
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  // Page validates form and cancels submission in bubble phase
  add('submit', (e) => e.preventDefault(), false);
  const ev = dispatch('submit', { isTrusted: true, target: formA });
  assert.equal(ev.defaultPrevented, true);
  assert.deepEqual(sentMasks, [1], 'prevented submit MUST NOT clear dirty mask to 0');
});

test('non-prevented form submit clears dirty protection mask for that form', () => {
  const { sentMasks, dispatch } = makeEnv();
  const formA = { contains: (el) => el === ta };
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  const ev = dispatch('submit', { isTrusted: true, target: formA });
  assert.equal(ev.defaultPrevented, false);
  assert.deepEqual(sentMasks, [1, 0]);
});

test('submitting form B preserves unsaved dirty draft in form A on the same page', () => {
  const { sentMasks, dispatch } = makeEnv();
  const formA = { contains: (el) => el === inputA };
  const formB = { contains: (el) => el === inputB };
  const inputA = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  const inputB = { nodeType: 1, tagName: 'INPUT', type: 'text', isContentEditable: false, form: formB, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: true, target: inputA });
  assert.deepEqual(sentMasks, [1]);
  // Submitting unrelated form B (e.g. search/newsletter form) must NOT clear dirty state of form A
  const ev = dispatch('submit', { isTrusted: true, target: formB });
  assert.equal(ev.defaultPrevented, false);
  assert.deepEqual(sentMasks, [1]);
});

test('Back/Forward Cache pagehide(persisted) + pageshow(persisted) restores dirty draft guard', () => {
  const { sentMasks, dispatch } = makeEnv();
  const formA = { contains: (el) => el === ta };
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  // Page enters BFCache
  dispatch('pagehide', { persisted: true });
  assert.deepEqual(sentMasks, [1, 0]);
  // User presses Back and returns to the cached page with draft still in textarea
  dispatch('pageshow', { persisted: true });
  assert.deepEqual(sentMasks, [1, 0, 1]);
});

test('untrusted synthetic input events are ignored', () => {
  const { sentMasks, dispatch } = makeEnv();
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: false, target: ta });
  assert.deepEqual(sentMasks, []);
});

test('non-persisted pagehide clears frame protection flags cleanly', () => {
  const { sentMasks, dispatch } = makeEnv();
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  dispatch('pagehide', { persisted: false });
  assert.deepEqual(sentMasks, [1, 0]);
});

test('submitting form with target="_blank" preserves dirty protection mask', () => {
  const { sentMasks, dispatch } = makeEnv();
  const formA = { contains: (el) => el === ta, getAttribute: (k) => (k === 'target' ? '_blank' : null) };
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  const ev = dispatch('submit', { isTrusted: true, target: formA });
  assert.equal(ev.defaultPrevented, false);
  assert.deepEqual(sentMasks, [1], 'target="_blank" submit keeps original page intact and MUST preserve dirty mask');
});

test('submitting form via submitter formtarget="_blank" preserves dirty protection mask', () => {
  const { sentMasks, dispatch } = makeEnv();
  const formA = { contains: (el) => el === ta, getAttribute: () => null };
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  const btn = { getAttribute: (k) => (k === 'formtarget' ? '_blank' : null) };
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  dispatch('submit', { isTrusted: true, target: formA, submitter: btn });
  assert.deepEqual(sentMasks, [1]);
});

test('submitting form with target="_self" clears dirty protection mask', () => {
  const { sentMasks, dispatch } = makeEnv();
  const formA = { contains: (el) => el === ta, getAttribute: (k) => (k === 'target' ? '_self' : null) };
  const ta = { nodeType: 1, tagName: 'TEXTAREA', isContentEditable: false, form: formA, isConnected: true, getAttribute: () => null };
  dispatch('input', { isTrusted: true, target: ta });
  assert.deepEqual(sentMasks, [1]);
  dispatch('submit', { isTrusted: true, target: formA });
  assert.deepEqual(sentMasks, [1, 0]);
});

test('fetch FormData upload toggles uploading bit and clears on completion', async () => {
  const { sandbox, sentMasks, FormData } = makeEnv();
  const p = sandbox.window.fetch('/upload', { body: new FormData() });
  assert.deepEqual(sentMasks, [2]);
  await p;
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(sentMasks, [2, 0]);
});
