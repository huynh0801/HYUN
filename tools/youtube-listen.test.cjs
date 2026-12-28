// Run with node --test tools/youtube-listen.test.cjs. No browser, network or profile needed.
const {test} = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const source = require('node:fs').readFileSync(require('node:path').join(__dirname, '../assets/youtube-listen.js'), 'utf8');

function tab() {
    const storage = new Map();
    const events = [], quality = [];
    let reloads = 0;
    const v = {currentTime: 25, duration: 60, readyState: 4, videoHeight: 720, muted: true,
        paused: true, playbackRate: 1.5, pause() { this.paused = true; }};
    const p = {
        querySelector: () => v, classList: {contains: () => false},
        getAvailableQualityLevels: () => ['small', 'auto', 'tiny', 'hd720'],
        setPlaybackQualityRange: (...args) => quality.push(args)
    };
    function page(toggle) {
        const document = new EventTarget();
        document.getElementById = () => p;
        const location = new URL('https://www.youtube.com/watch?v=demo');
        location.reload = () => reloads++;
        const g = {URL, document, location, AbortController, setTimeout() {}, clearTimeout() {},
            sessionStorage: {getItem: k => storage.get(k) || null, setItem: (k, v) => storage.set(k, v), removeItem: k => storage.delete(k)},
            chrome: {webview: {postMessage: m => events.push(m.__hyunListen)}}};
        g.window = g.self = g.top = g;
        vm.runInNewContext(source + '(' + toggle + ')', g);
        g.ytplayer = {config: {args: {}}};
        document.dispatchEvent(new Event('DOMContentLoaded'));
        return g.ytplayer.config.args.audio_only;
    }
    return {v, page, events, quality, reloads: () => reloads};
}

test('only the selected tab requests audio, toggling back restores playback state', () => {
    const a = tab(), b = tab();
    a.page(true);
    Object.assign(a.v, {currentTime: 0, videoHeight: 0, webkitAudioDecodedByteCount: 10, paused: false, playbackRate: 1, muted: false});
    assert.equal(a.page(), '1');
    assert.equal(a.events.at(-1), 'audio');
    assert.deepEqual([a.v.currentTime, a.v.paused, a.v.muted, a.v.playbackRate], [25, true, true, 1.5]);
    assert.equal(b.page(), undefined);
    assert.equal(b.events.at(-1), 'off');
    a.page(false);
    assert.equal(a.page(), undefined);
    assert.equal(a.events.at(-1), 'off');
});

test('live playback requests the lowest available picture and reports actual height', () => {
    const t = tab();
    t.v.duration = Infinity;
    t.page(true);
    assert.equal(t.page(), undefined);
    assert.deepEqual(t.quality, [['tiny','tiny']]);
    assert.equal(t.events.at(-1), 720);
});

test('a player error triggers only one recovery reload', () => {
    const t = tab();
    t.page(true);
    t.v.error = true;
    t.page();
    assert.equal(t.page(), undefined);
    assert.equal(t.reloads(), 2);
});
