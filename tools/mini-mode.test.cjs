const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function extractConst(name) {
  const src = fs.readFileSync(path.join(__dirname, '..', 'src', 'engine.rs'), 'utf8');
  const re = new RegExp(`const ${name}: &str = r#"([\\s\\S]*?)"#;`);
  const m = src.match(re);
  assert.ok(m, `${name} must exist in src/engine.rs`);
  return m[1];
}

function makeDom(hostname, pathname) {
  const byId = new Map();
  const listeners = new Map();
  const head = {
    appendChild(el) { byId.set(el.id, el); },
  };
  const makeStyle = () => ({
    id: '',
    textContent: '',
    remove() { byId.delete(this.id); },
  });
  const media = [];
  const sandbox = {
    window: null,
    location: { hostname, pathname },
    document: {
      head,
      documentElement: head,
      getElementById: (id) => byId.get(id) || null,
      createElement: () => makeStyle(),
      querySelectorAll: (sel) => (sel === 'video,audio' ? media : []),
    },
    addEventListener: (t, fn) => {
      if (!listeners.has(t)) listeners.set(t, []);
      listeners.get(t).push(fn);
    },
    removeEventListener: (t, fn) => {
      const arr = listeners.get(t);
      if (!arr) return;
      const idx = arr.indexOf(fn);
      if (idx >= 0) arr.splice(idx, 1);
    },
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  return { sandbox, byId, listeners, media };
}

test('MINI_CSS_JS injects full-viewport player CSS on YouTube /watch and cleans up on MINI_CSS_OFF_JS', () => {
  const { sandbox, byId, listeners } = makeDom('www.youtube.com', '/watch');
  vm.runInContext(extractConst('MINI_CSS_JS'), sandbox);
  const style = byId.get('hyun-mini-style');
  assert.ok(style, 'style tag should be injected on YouTube /watch');
  assert.ok(style.textContent.includes('#movie_player'));
  assert.ok(style.textContent.includes(':has(#movie_player)'));
  assert.ok(style.textContent.includes('height:100vh!important'));
  assert.ok(style.textContent.includes('object-fit:cover'));
  assert.ok(style.textContent.includes('.ytp-right-controls'));
  assert.ok(style.textContent.includes('#related{margin:0!important'));
  assert.ok(!style.textContent.includes(',.html5-video-player'), 'must not blanket-match ytd-miniplayer .html5-video-player');
  assert.ok(style.textContent.includes('ytd-miniplayer'));
  assert.ok(style.textContent.includes('#masthead-container'));

  vm.runInContext(extractConst('MINI_CSS_OFF_JS'), sandbox);
  assert.equal(byId.get('hyun-mini-style'), undefined);
  assert.equal((listeners.get('yt-navigate-finish') || []).length, 0);
});

test('MINI_CSS_JS adapts cleanly on YouTube Home/Shorts and TikTok, and stays inactive on unrelated sites', () => {
  const shorts = makeDom('www.youtube.com', '/shorts/abc');
  vm.runInContext(extractConst('MINI_CSS_JS'), shorts.sandbox);
  assert.ok(shorts.byId.get('hyun-mini-style').textContent.includes('ytd-shorts'));

  const ytHome = makeDom('www.youtube.com', '/');
  vm.runInContext(extractConst('MINI_CSS_JS'), ytHome.sandbox);
  const ytHomeCss = ytHome.byId.get('hyun-mini-style').textContent;
  assert.ok(ytHomeCss.includes('#chips-wrapper'));
  assert.ok(ytHomeCss.includes('#masthead-container'));

  const tt = makeDom('www.tiktok.com', '/foryou');
  vm.runInContext(extractConst('MINI_CSS_JS'), tt.sandbox);
  const ttCss = tt.byId.get('hyun-mini-style').textContent;
  assert.ok(ttCss.includes('nav-side-bar'));
  assert.ok(ttCss.includes('data-hyun-mini-hide'));
  assert.ok(ttCss.includes('recommend-list-item-container'));
  assert.ok(ttCss.includes('*:not(video):not(:has(video))'));
  assert.ok(ttCss.includes('body:not(:hover)'));

  const ttExp = makeDom('www.tiktok.com', '/explore');
  vm.runInContext(extractConst('MINI_CSS_JS'), ttExp.sandbox);
  assert.ok(!ttExp.byId.get('hyun-mini-style').textContent.includes('min-height:100vh'));

  const other = makeDom('github.com', '/huynh0801/HYUN');
  vm.runInContext(extractConst('MINI_CSS_JS'), other.sandbox);
  assert.equal(other.byId.get('hyun-mini-style'), undefined);
});

test('BOSS_PAUSE_JS pauses playing video/audio elements and skips already paused ones', () => {
  const { sandbox, media } = makeDom('www.youtube.com', '/watch');
  let v1Paused = 0;
  let v2Paused = 0;
  media.push(
    { paused: false, pause() { this.paused = true; v1Paused++; } },
    { paused: true, pause() { v2Paused++; } },
  );
  vm.runInContext(extractConst('BOSS_PAUSE_JS'), sandbox);
  assert.equal(v1Paused, 1);
  assert.equal(v2Paused, 0);
  assert.equal(media[0].paused, true);
});
