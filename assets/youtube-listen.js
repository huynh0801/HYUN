// WebView2 installs this only in a tab where the user pressed the headphones.
// YouTube still owns the player, buffering, track selection and playback controls.
(function hyunListen(toggle) {
    'use strict';
    if (self !== top || !['https://www.youtube.com', 'https://youtube.com', 'https://m.youtube.com'].includes(location.origin)) return;
    const videoId = () => location.pathname === '/watch' && new URL(location.href).searchParams.get('v');
    const key = 'hyun.listen.v1';
    const player = () => document.getElementById('movie_player');
    const media = () => player()?.querySelector('video.html5-main-video');
    const live = () => !!player()?.getVideoData?.()?.isLive || media()?.duration === Infinity;
    const ad = () => player()?.classList.contains('ad-showing');
    let last;
    function report(value) {
        if (last === value) return;
        last = value;
        window.chrome?.webview?.postMessage({__hyunListen: value});
    }
    let state;
    try {
        state = JSON.parse(sessionStorage.getItem(key)) || {};
        if (typeof toggle === 'boolean') {
            const id = videoId();
            if (!id) return;
            const v = media();
            const enabled = toggle;
            const isLive = live();
            const resume = v && !ad() ? {
                id, time: isLive ? 0 : v.currentTime, paused: v.paused, rate: v.playbackRate, muted: v.muted
            } : null;
            sessionStorage.setItem(key, JSON.stringify({enabled, resume, low: enabled && isLive ? id : null}));
            report(enabled ? 'checking' : 'off');
            location.reload();
            return;
        }
    } catch {
        report('failed');
        return;
    }

    const enabled = state.enabled === true;
    let resume = state.resume?.id === videoId() ? state.resume : null;
    if (!enabled && !resume) { sessionStorage.removeItem(key); report('off'); return; }
    const initial = videoId();
    const low = state.low && state.low === initial;
    if (enabled) {
        report('checking');
        sessionStorage.setItem(key, JSON.stringify({enabled, low: low ? initial : null}));
    } else {
        sessionStorage.removeItem(key);
        report('off');
    }

    // Set only this player's start-up option. Do not modify shared prototypes,
    // fetch responses, stream addresses or YouTube's chosen audio codec.
    function once(obj, name, apply) {
        if (!obj || typeof obj !== 'object') return;
        if (obj[name] != null) { apply(obj[name]); return; }
        const old = Object.getOwnPropertyDescriptor(obj, name);
        if (old && (!old.configurable || old.get || old.set)) return;
        Object.defineProperty(obj, name, {
            configurable: true, enumerable: true, get() { return old?.value; },
            set(value) {
                Object.defineProperty(obj, name, {value, writable: true, configurable: true, enumerable: true});
                try { apply(value); } catch { /* Keep the site's original value. */ }
            }
        });
    }
    if (enabled && initial && !low) {
        try {
            once(window, 'ytplayer', yt => once(yt, 'config', config => once(config, 'args', args => {
                const details = args?.raw_player_response?.videoDetails;
                if (args && !details?.isLive && !details?.isLiveContent) args.audio_only = '1';
            })));
        } catch { /* The normal player will use the low-video path below. */ }
    }

    let id = initial, requested = false, recovery = false, timer;
    const stop = new AbortController();
    const options = {capture: true, signal: stop.signal};
    function restore(v) {
        if (!resume || v.readyState < 1 || ad()) return;
        const s = resume;
        resume = null;
        if (s.id === videoId()) {
            if (s.time > 0 && Number.isFinite(v.duration) && s.time < v.duration) v.currentTime = s.time;
            if (s.rate > 0 && s.rate <= 4) v.playbackRate = s.rate;
            if (typeof s.muted === 'boolean') v.muted = s.muted;
            if (s.paused) v.pause();
            else if (v.paused) v.play().catch(() => {});
        }
        if (!enabled) stop.abort();
    }

    // At most one recovery reload per video. Never retry a live or failed
    // audio-only start in a loop.
    function recover() {
        if (!enabled || !id || recovery || ad() || videoId() !== id) return;
        if (state.low === id || requested) { report('video'); return; }
        recovery = true;
        const v = media();
        const saved = resume || (v && v.currentTime > 0 ? {id, time: v.currentTime, paused: false, rate: v.playbackRate, muted: v.muted} : null);
        sessionStorage.setItem(key, JSON.stringify({enabled, low: id, resume: saved}));
        report('video');
        location.reload();
    }

    function inspect() {
        const p = player(), v = media();
        if (!id || id !== videoId() || recovery || ad()) return;
        if (!v || v.error || v.readyState < 1) {
            if (v?.error || p?.classList.contains('ytp-error')) recover();
            return;
        }
        restore(v);
        if (!enabled) return;
        if (v.videoHeight > 0 || live()) {
            if (!requested) {
                const levels = p.getAvailableQualityLevels?.() || [];
                const lowest = ['tiny','small','medium','large','hd720','hd1080','hd1440','hd2160','highres'].find(q => levels.includes(q));
                if (lowest && typeof p.setPlaybackQualityRange === 'function') {
                    requested = true;
                    try { p.setPlaybackQualityRange(lowest, lowest); } catch {}
                }
            }
            // Show measured resolution, not the requested setting.
            report(v.videoHeight > 0 ? v.videoHeight : 'video');
        } else if (v.readyState >= 2 && (v.webkitAudioDecodedByteCount > 0 || (!v.paused && v.currentTime > 0 && v.videoWidth === 0))) {
            report('audio');
        }
    }
    function check(e) {
        if (e.target !== media()) return;
        inspect();
    }
    for (const event of ['loadedmetadata','playing','canplay','resize','error']) {
        document.addEventListener(event, check, options);
    }
    // Some players start at time zero and only expose decoded bytes after
    // 'playing'. Inspect once more on the first progress event, then detach.
    function progress(e) {
        if (e.target !== media() || ad() || !e.target.currentTime) return;
        document.removeEventListener('timeupdate', progress, true);
        inspect();
    }
    function schedule() {
        clearTimeout(timer);
        timer = setTimeout(() => {
            inspect();
            if (enabled && videoId() === id && !ad() && last === 'checking' && !media()?.paused) recover();
        }, 12000);
    }
    document.addEventListener('yt-navigate-finish', () => {
        const next = videoId();
        if (next !== id) {
            id = next;
            requested = false;
            resume = null;
            if (enabled && id) { report('checking'); document.addEventListener('timeupdate', progress, options); }
        }
        if (id) { inspect(); schedule(); }
    }, options);
    document.addEventListener('DOMContentLoaded', inspect, options);
    stop.signal.addEventListener('abort', () => clearTimeout(timer), {once:true});
    if (enabled && id) document.addEventListener('timeupdate', progress, options);
    schedule();
})
