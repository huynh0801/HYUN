const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function extractPopupGuardJs() {
  const src = fs.readFileSync(path.join(__dirname, '..', 'src', 'engine.rs'), 'utf8');
  const m = src.match(/const POPUP_GUARD: &str = r#"([\s\S]*?)"#;/);
  assert.ok(m, 'POPUP_GUARD constant must exist in src/engine.rs');
  return m[1];
}

function makeEnv() {
  const opened = [];
  const capListeners = new Map();
  const add = (type, fn, cap) => {
    if (!cap) return;
    if (!capListeners.has(type)) capListeners.set(type, []);
    capListeners.get(type).push(fn);
  };
  const dispatch = (type, ev) => {
    ev.defaultPrevented = false;
    ev.stopped = false;
    ev.preventDefault = () => { ev.defaultPrevented = true; };
    ev.stopImmediatePropagation = () => { ev.stopped = true; };
    for (const fn of [...(capListeners.get(type) || [])]) {
      fn(ev);
      if (ev.stopped) break;
    }
    return ev;
  };

  let protoClicked = 0;
  let protoSubmitted = 0;
  class HTMLAnchorElement { click() { protoClicked++; } }
  class HTMLAreaElement { click() { protoClicked++; } }
  class HTMLFormElement { submit() { protoSubmitted++; } }

  let now = 1000;
  const styles = new WeakMap();
  const sandbox = {
    URL,
    window: null,
    innerWidth: 1280,
    innerHeight: 720,
    location: { origin: 'https://stream.example', href: 'https://stream.example/video/1' },
    document: { baseURI: 'https://stream.example/video/1' },
    navigator: { userActivation: { isActive: true } },
    performance: { now: () => now },
    addEventListener: add,
    getComputedStyle: (el) => styles.get(el) || { opacity: '1', visibility: 'visible', position: 'static', backgroundColor: 'rgba(0, 0, 0, 0)', backgroundImage: 'none', zIndex: 'auto' },
    open: (url, target, features) => { opened.push({ url, target, features }); return { closed: false }; },
    HTMLAnchorElement,
    HTMLAreaElement,
    HTMLFormElement,
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(extractPopupGuardJs(), sandbox);
  return { sandbox, opened, styles, dispatch, HTMLAnchorElement, HTMLFormElement, getProtoClicked: () => protoClicked, getProtoSubmitted: () => protoSubmitted };
}

function makeEl(selectorMatches = {}, extra = {}) {
  const el = {
    style: {},
    textContent: extra.text ?? '',
    isConnected: extra.connected ?? true,
    hasAttribute: (k) => !!extra.attrs?.[k],
    getAttribute: (k) => extra.attrs?.[k] ?? null,
    querySelector: () => (extra.hasMedia ? {} : null),
    getBoundingClientRect: () => extra.rect || { width: 120, height: 24 },
    closest: (sel) => {
      for (const [k, v] of Object.entries(selectorMatches)) {
        if (sel.includes(k)) return v === 'self' ? el : v;
      }
      return null;
    },
    ...extra,
  };
  return el;
}

test('blocks cross-origin window.open borrowed from clicking video or page background', () => {
  const { sandbox, opened, dispatch } = makeEnv();
  const video = makeEl({});
  dispatch('pointerdown', { isTrusted: true, target: video });
  dispatch('click', { isTrusted: true, target: video });
  assert.equal(sandbox.window.open('https://burner-ad-domain.xyz/offer', '_blank'), null);
  assert.equal(opened.length, 0);
});

test('blocks about:blank popunder staging tab without dialog features', () => {
  const { sandbox, opened, dispatch } = makeEnv();
  dispatch('click', { isTrusted: true, target: makeEl({ button: 'self' }) });
  assert.equal(sandbox.window.open('about:blank', '_blank'), null);
  assert.equal(opened.length, 0);
});

test('blocks detached anchor target=_blank programmatic click popunder', () => {
  const { HTMLAnchorElement, getProtoClicked } = makeEnv();
  const a = new HTMLAnchorElement();
  a.href = 'https://burner-ad-domain.xyz/click';
  a.target = '_blank';
  a.isConnected = false;
  a.click();
  assert.equal(getProtoClicked(), 0);
});

test('blocks untrusted synthetic click on connected cross-origin target=_blank link', () => {
  const { dispatch } = makeEnv();
  dispatch('pointerdown', { isTrusted: true, target: makeEl({}) });
  const adLink = makeEl({ 'a[href]': 'self' }, { href: 'https://burner-ad.xyz/', target: '_blank' });
  assert.equal(dispatch('click', { isTrusted: false, target: adLink }).defaultPrevented, true);
});

test('blocks hidden cross-origin form target=_blank programmatic submit popunder', () => {
  const { HTMLFormElement, getProtoSubmitted } = makeEnv();
  const f = new HTMLFormElement();
  f.target = '_blank';
  f.action = 'https://burner-ad-domain.xyz/pop';
  f.isConnected = false;
  f.submit();
  assert.equal(getProtoSubmitted(), 0);
});

test('blocks invisible clickjack overlay link and disables its pointer-events', () => {
  const { dispatch, styles } = makeEnv();
  const trap = makeEl({ 'a[href]': 'self' }, { href: 'https://burner-ad.xyz/overlay', target: '_blank', text: '', rect: { width: 1280, height: 720 } });
  styles.set(trap, { opacity: '0', visibility: 'visible', position: 'fixed', backgroundColor: 'rgba(0, 0, 0, 0)', backgroundImage: 'none', zIndex: '999999' });
  assert.equal(dispatch('click', { isTrusted: true, target: trap }).defaultPrevented, true);
  assert.equal(trap.style.pointerEvents, 'none');
});

test('allows legitimate visible cross-origin link, OAuth dialog, same-origin button, and download anchor', () => {
  const { sandbox, opened, dispatch, HTMLAnchorElement, getProtoClicked } = makeEnv();
  const realLink = makeEl({ 'a[href]': 'self' }, { href: 'https://github.com/madriztra/Madify', target: '_blank', text: 'GitHub' });
  assert.equal(dispatch('click', { isTrusted: true, target: realLink }).defaultPrevented, false);

  const btn = makeEl({ button: 'self' });
  dispatch('click', { isTrusted: true, target: btn });
  assert.ok(sandbox.window.open('https://accounts.google.com/o/oauth2/v2/auth', 'google_auth', 'width=500,height=600'));
  assert.ok(sandbox.window.open('/watch/42', '_blank'));
  assert.equal(sandbox.window.open('/out?to=ad', '_blank'), null);
  assert.equal(opened.length, 2);

  const dl = new HTMLAnchorElement();
  dl.href = 'blob:https://stream.example/abc';
  dl.target = '_blank';
  dl.isConnected = false;
  dl.hasAttribute = (k) => k === 'download';
  dl.click();
  assert.equal(getProtoClicked(), 1);
});
