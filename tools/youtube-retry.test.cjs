const {test} = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const source = require('node:fs').readFileSync(require('node:path').join(__dirname, '../assets/youtube-retry.js'), 'utf8');

function tab() {
    const calls = [], listeners = new Map();
    let timer;
    const video = {matches: () => true, currentTime: 43, duration: 480, readyState: 4, muted: true, playbackRate: 1.5};
    const player = {
        contains: o => o === video, classList: {contains: () => false},
        querySelector: () => ({innerText: 'Playback error'}),
        getVideoData: () => ({video_id: 'demo'}),
        getPlayerResponse: () => ({playabilityStatus: {status: 'OK'}}),
        loadVideoById: (id, at) => { calls.push([id, at]); video.muted = false; video.playbackRate = 1; }
    };
    const document = {
        getElementById: () => player,
        addEventListener: (event, fn) => listeners.set(event, fn)
    };
    const g = {document, URLSearchParams, location: new URL('https://www.youtube.com/watch?v=demo'),
        performance, navigator: {onLine: true}, sessionStorage: {getItem: () => null},
        setTimeout(fn) { timer = fn; }, clearTimeout() { timer = undefined; }};
    g.top = g.self = g.window = g;
    vm.runInNewContext(source, g);
    const event = type => listeners.get(type)({target:video});
    const error = () => {video.readyState = 0; event('emptied');};
    const flush = () => {const fn = timer;timer = undefined;fn?.();};
    return {calls, g, video, player, event, error, flush};
}
test('one player-only retry preserves time, mute and playback rate', () => {
    const t = tab();
    t.event('timeupdate'); t.error(); t.flush();
    assert.deepEqual(t.calls, [['demo',43]]);
    assert.equal(t.video.muted,true);
    assert.equal(t.video.playbackRate,1.5);
    t.video.readyState = 4;
    t.event('timeupdate'); t.error(); t.flush();
    assert.equal(t.calls.length,1);
});
test('do not interrupt playback or a user action', () => {
    for (const action of ['pause','ended','seeking','playing','yt-navigate-start','visibilitychange','keydown','pointerdown']) {
        const t = tab();
        t.event('timeupdate'); t.error(); t.event(action); t.flush();
        assert.equal(t.calls.length,0,action);
    }
});
test('skip ads, live, playlists, audio mode, hidden, recovered, offline or unavailable videos', () => {
    for (const change of [
        t => t.player.classList.contains = () => true,
        t => t.player.getVideoData = () => ({video_id:'demo',isLive:true}),
        t => t.g.location.search += '&list=abc',
        t => t.g.sessionStorage.getItem = () => '{"enabled":true}',
        t => t.g.document.hidden = true,
        t => t.video.readyState = 4,
        t => t.g.navigator.onLine = false,
        t => t.g.location.search = '?v=other',
        t => t.player.querySelector = () => null,
        t => t.player.getPlayerResponse = () => ({playabilityStatus:{status:'LOGIN_REQUIRED'}})
    ]) {
        const t = tab();
        t.event('timeupdate'); t.error(); change(t); t.flush();
        assert.equal(t.calls.length,0,change.toString());
    }
});

