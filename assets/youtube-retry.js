// Retry only a previously playing, visible YouTube video that lost its source.
// Keep the page intact (including comments) and never loop on a player failure.
(() => {
    if (self !== top || !['https://www.youtube.com', 'https://youtube.com', 'https://m.youtube.com'].includes(location.origin)) return;
    const key = Symbol.for('hyun.playback.retry');
    if (window[key]) return;
    window[key] = true;

    let last, tried, timer;
    const player = () => document.getElementById('movie_player');
    const ad = p => p.classList.contains('ad-showing') || p.classList.contains('ad-interrupting');
    function watchId() {
        if (location.pathname !== '/watch') return;
        const params = new URLSearchParams(location.search);
        if (!params.has('list')) return params.get('v');
    }
    function clear() {
        clearTimeout(timer);
        last = undefined;
    }
    function remember(e) {
        const v = e.target;
        if (!v.matches?.('video.html5-main-video') || v.readyState < 2) return;
        if (v.paused || v.seeking || v.ended || !Number.isFinite(v.duration) ||
            v.currentTime < 5 || v.duration - v.currentTime < 5 || document.hidden) return clear();
        if (!last || v !== last.v) {
            const p = player(), id = watchId();
            if (!id || id === tried || !p?.contains(v) || ad(p)) return;
            last = {id, v, p};
        }
        if (ad(last.p)) return clear();
        last.at = v.currentTime;
        last.updated = performance.now();
        last.rate = v.playbackRate;
        last.muted = v.muted;
    }
    function retry(s) {
        const {p, v, id} = s;
        if (document.hidden || !navigator.onLine || id !== watchId() || tried === id ||
            p !== player() || ad(p) || v.readyState !== 0 || !p.contains(v) ||
            !p.querySelector('.ytp-error-content-wrap-reason')?.innerText?.trim()) return;
        try {
            if (JSON.parse(sessionStorage.getItem('hyun.listen.v1'))?.enabled) return;
            const info = p.getVideoData?.();
            if (info?.video_id !== id || info.isLive || info.isLiveContent ||
                p.getPlayerResponse?.()?.playabilityStatus?.status !== 'OK' ||
                typeof p.loadVideoById !== 'function') return;
            tried = id;
            p.loadVideoById(id, s.at);
            v.muted = s.muted;
            v.playbackRate = s.rate;
        } catch { /* Keep the original error UI if the player API is unavailable. */ }
    }
    document.addEventListener('timeupdate', remember, true);
    document.addEventListener('emptied', e => {
        const saved = last;
        if (!saved || e.target !== saved.v) return;
        clear();
        if (!document.hidden && performance.now() - saved.updated < 3000)
            timer = setTimeout(() => retry(saved), 900);
    }, true);
    for (const event of ['pause', 'seeking', 'ended', 'playing']) {
        document.addEventListener(event, e => {
            if (e.target.matches?.('video.html5-main-video')) clear();
        }, true);
    }
    for (const event of ['visibilitychange', 'yt-navigate-start', 'pointerdown', 'keydown'])
        document.addEventListener(event, clear, true);
})();

