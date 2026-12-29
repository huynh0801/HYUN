// Top document only. Called by the host with the current origin's rules.
((origin, auto, rules) => {
    if (top !== self || location.origin !== origin) return;
    const key = Symbol.for("madify.elements.v1");
    window[key]?.stop?.();
    const mark = "data-madify-hidden";
    const protectedUI = 'input:not([type="hidden"]),textarea,select,[contenteditable=true],audio,video,nav,main,[role=navigation],[role=main]';
    const media = 'img,iframe,object,canvas,picture,[role=img]';
    const candidates = 'ins[data-revive-id][data-z],a[href],img,iframe,object,[role=img],dialog,[role=dialog],[aria-modal=true],[data-ad],[data-ad-slot]';
    const brand = /(?:^|[^a-z0-9])(?:fabet|v[ju]88|lucky88|kubet|fun88|w88|ww88|new88|bet88|188bet|fb88|8xbet|789bet|jun88|shbet|sunwin|hitclub|go88|okvip|88bet|1xbet|bk8|hi88|keonhacai)\d*(?![a-z])/i;
    const promo = /(?:cược ngay|nhà cái|nạp đầu|hoàn trả.{0,12}%|thưởng nạp|đặt cược|cá cược|free spins|bet now|casino bonus)/i;
    const adBox = /(?:^|[\s_-])(?:ads?|advert(?:isement)?|adbox|adwrap|quangcao|quang-cao|banner-ad|sponsor(?:ed)?)(?:$|[\s_-])/i;
    const overlay = /(?:backdrop|overlay|modal-mask|popup-mask|dark-mask)/i;
    const hint = e => (e.id + " " + (e.getAttribute("class") || "")).slice(0,400);
    let positions = new WeakMap();
    function floating(e) {
        if (!positions.has(e)) positions.set(e, /^(fixed|sticky)$/.test(getComputedStyle(e).position) || e.matches("dialog[open]"));
        return positions.get(e);
    }
    const safe = e => e && !e.matches('html,body,header,footer,form,#root,#app,' + protectedUI) &&
        !e.querySelector(protectedUI) && !e.closest('nav,[role=navigation],[contenteditable=true]');
    const marked = '[' + mark + ']';
    // Keep a local fingerprint for unlabelled images. Ignore query tokens and fragments.
    const asset = el => {
        const src = el.getAttribute("src") || el.getAttribute("data-src");
        if (!src || !el.matches('img,iframe')) return "";
        try {
            const u = new URL(src, document.baseURI);
            if (!/^https?:$/.test(u.protocol) || u.pathname === "/") return "";
            let value = 2166136261;
            for (const ch of u.origin + u.pathname) value = Math.imul(value ^ ch.charCodeAt(0), 16777619);
            return "asset:"+(value >>> 0).toString(16);
        } catch { return ""; }
    };
    const assets = new Set(rules.filter(r=>r.startsWith("asset:")));
    const selectors = rules.filter(r=>!r.startsWith("asset:"));
    // A constructed sheet works on sites which disallow inline style elements.
    const sheet = new CSSStyleSheet();
    sheet.insertRule(marked + '{display:none!important}');
    document.adoptedStyleSheets = [...document.adoptedStyleSheets,sheet];

    // Inline !important beats our stylesheet. Observe only blocked elements,
    // and remember the site's last override so Undo can restore it.
    const overrides = new WeakMap();
    function enforce(box) {
        const style = box.style;
        if (!box.hasAttribute(mark) || !style) return;
        if (style.getPropertyPriority("display") !== "important" || style.display === "none") return;
        overrides.set(box, style.display);
        style.setProperty("display", "none", "important");
    }
    const styleGuard = new MutationObserver(records => {
        for (const {target} of records) enforce(target);
    });
    function conceal(box, value) {
        box.setAttribute(mark, value);
        enforce(box);
        styleGuard.observe(box, {attributes:true, attributeFilter:["style"]});
    }
    function reveal(box) {
        const display = overrides.get(box);
        box.removeAttribute(mark);
        if (display && box.style.display === "none" && box.style.getPropertyPriority("display") === "important") {
            box.style.setProperty("display", display, "important");
        }
    }

    // Never click a page's close button: it can be a link to another site.
    let unlocked = false, frame = 0, last = null;
    const pending = new Set();
    function hide(box) {
        if (!safe(box) || box.closest(marked)) return;
        const fixed = floating(box);
        const modal = fixed && (box.matches('dialog,[role=dialog],[aria-modal=true]') ||
            /modal|popup|overlay|interstitial/i.test(hint(box)) || box.getBoundingClientRect().height > innerHeight * .35);
        watch();
        conceal(box, modal ? "modal" : "");
        if (!modal) return;
        if (box.matches('dialog[open]')) box.close();
        for (const el of box.parentElement?.children || []) {
            if (el === box || !overlay.test(hint(el)) || el.childElementCount || el.textContent.trim() || !floating(el)) continue;
            const rect = el.getBoundingClientRect();
            if (rect.width >= innerWidth*.85 && rect.height >= innerHeight*.85) conceal(el, "");
        }
        if (!unlocked && [document.body,document.documentElement].some(e=>e && /hidden|clip/.test(getComputedStyle(e).overflowY))) {
            unlocked = true;
            // A later login or checkout dialog still needs its own scroll lock.
            const root = 'html:has([data-madify-hidden="modal"]):not(:has(:is(dialog[open],[aria-modal=true]):not([data-madify-hidden])))';
            sheet.insertRule(root+','+root+' body{overflow-y:auto!important}');
        }
    }
    function inspect(el) {
        if (el.closest(marked)) return;
        const link = el.closest("a[href]");
        if (assets.size && assets.has(asset(el))) {
            hide(manualTarget(el));
            return;
        }
        if (!auto) return;
        // Revive may insert the creative after the floating container is drawn.
        if (el.matches('ins[data-revive-id][data-z]')) {
            const box = el.closest('.ads-flex-container');
            if (box && floating(box) && box.querySelector('button.ads-flex-close')) hide(box);
            return;
        }
        const label = hint(el);
        const info = [el.getAttribute("src"), el.getAttribute("data-src"), el.getAttribute("alt"),
            el.getAttribute("title"), el.getAttribute("aria-label"), link?.getAttribute("href"), label]
            .map(s => (s || "").slice(0,512)).join(" ");
        const known = brand.test(info) || promo.test(info);
        const declared = adBox.test(label) || el.matches('[data-ad],[data-ad-slot]');
        const dialog = el.matches('dialog,[role=dialog],[aria-modal=true]');
        if (!known && !declared && !dialog && !el.matches(media)) return;
        const outside = link && /^https?:$/.test(link.protocol) && link.hostname !== location.hostname;
        if (!known && !declared && !dialog && !outside &&
            !el.closest('[style*="fixed"],[style*="sticky"],[class*="banner" i],[class*="popup" i],[class*="modal" i],[class*="overlay" i],[id*="ad-" i]')) return;
        let layer = null, wrapper = null;
        for (let p = el, i = 0; p && p !== document.body && p !== document.documentElement && i < 9; p = p.parentElement, i++) {
            if (p.matches('main,article,nav,header,footer,form')) break;
            const name = hint(p);
            if (!wrapper && (adBox.test(name) || /popup|banner|modal|overlay/i.test(name))) wrapper = p;
            if (floating(p)) {
                layer = p;
                if (p.parentElement && overlay.test(hint(p.parentElement)) && floating(p.parentElement)) layer = p.parentElement;
                break;
            }
        }
        if (layer && safe(layer)) {
            const name = hint(layer);
            const text = (layer.textContent || "").slice(0,650);
            const explicit = declared || adBox.test(name) || (wrapper && adBox.test(hint(wrapper)));
            // Image-only ads need several independent signals. Leave article images
            // and ordinary dismissible UI alone, even when they link elsewhere.
            const close = layer.querySelector('[class*="close" i],[aria-label="close" i],[aria-label="đóng" i],button');
            const imageAd = outside && el.matches("img") && close && text.trim().length < 80 &&
                (link.target === "_blank" || /sponsored/i.test(link.rel)) &&
                (overlay.test(name) || /popup|banner|modal/i.test(name) || layer.querySelectorAll("a[href] img").length >= 2);
            if (known || imageAd || brand.test(name) || promo.test(text) || brand.test(text) ||
                (explicit && (layer.matches(media) || layer.querySelector(media)))) {
                hide(layer);
                return;
            }
        }
        if (!known) return;
        // For inline material require a media link, not just a mention in an article.
        if (el.matches(media) || link?.querySelector(media)) {
            const unit = wrapper && adBox.test(hint(wrapper)) && safe(wrapper) ? wrapper : link || el;
            hide(unit);
        }
    }

    function flush() {
        frame = 0;
        positions = new WeakMap();
        for (const node of pending) {
            if (!node.isConnected || node.closest(marked)) continue;
            if (auto || assets.size) {
                if (node.matches(candidates)) inspect(node);
                for (const el of node.querySelectorAll(candidates)) inspect(el);
            }
            for (const selector of selectors) {
                try {
                    if (node.matches(selector)) hide(node);
                    for (const el of node.querySelectorAll(selector)) hide(el);
                } catch (_) {}
            }
        }
        pending.clear();
    }
    // A document-wide observer retains replaced text nodes until the next
    // microtask. Reserve it for manual rules and pages with ad containers.
    const signals = 'ins[data-revive-id],dialog[open],[role=dialog],[aria-modal=true],[data-ad],[data-ad-slot],.ads-flex-container,' +
        'img:not([src]):not([srcset]),[role=img][aria-label],a[target="_blank"] img,.popup,.banner,.ad-container';
    let watching = false, probe = 0;
    function schedule(node) {
        if (!node || !node.isConnected) return;
        if (node === document.documentElement || pending.size >= 128) {
            pending.clear();
            pending.add(document.documentElement);
        } else if (!pending.has(document.documentElement)) pending.add(node);
        if (!frame) frame = requestAnimationFrame(flush);
    }
    const observer = new MutationObserver(records => {
        if (records.length > 256) {
            schedule(document.documentElement);
            return;
        }
        for (const r of records) {
            if (r.type === 'attributes') {
                if (r.attributeName === "id" || r.attributeName === "class") {
                    for (const selector of selectors) if (r.target.matches(selector)) pending.add(r.target);
                } else if (r.target.matches(candidates)) pending.add(r.target);
            } else if (r.target.childElementCount) {
                for (const n of r.addedNodes) {
                    if (n.nodeType === 1 && !n.matches('script,style,link,meta')) pending.add(n);
                    if (pending.size >= 128) {
                        schedule(document.documentElement);
                        return;
                    }
                }
            }
        }
        if (pending.size && !frame) frame = requestAnimationFrame(flush);
    });
    function watch() {
        if (watching) return;
        watching = true;
        stopProbe();
        observer.observe(document, {subtree:true,childList:true,attributes:true,
            attributeFilter:["href","src","data-src","alt","title","role","aria-modal","open","data-ad","data-ad-slot",...(selectors.length ? ["id","class"] : [])]});
    }
    // Capturing load/error covers lazy images and frames, including failed
    // requests. Dialogs and inert markup can also appear without loading a URL.
    function onMedia(e) {
        const el = e.target;
        if (el?.matches?.("img,iframe,object,dialog")) schedule(el.closest("a[href]") || el);
    }
    function check() {
        clearTimeout(probe);
        if (document.hidden || watching) return;
        if (document.querySelector(signals)) {
            watch();
            schedule(document.documentElement);
        } else {
            probe = setTimeout(check, 1500);
        }
    }
    function stopProbe() {
        clearTimeout(probe);
        document.removeEventListener("visibilitychange",check);
        for (const event of ["load","error","toggle"]) document.removeEventListener(event,onMedia,true);
    }

    // Prefer a unique, stable ID or class. Don't persist image URLs or link tokens.
    const token = /^[a-zA-Z_][a-zA-Z0-9_-]{0,79}$/;
    function selector(el) {
        const path = [];
        for (let p=el; p && p!==document.body && p!==document.documentElement && path.length<6; p=p.parentElement) {
            const tag = p.localName;
            if (!token.test(tag)) return "";
            const keys = [];
            if (token.test(p.id)) keys.push("#"+p.id);
            for (const c of p.classList) if (token.test(c) && !/^(active|open|show|hidden|selected|visible|container|row|col)$/i.test(c)) keys.push("."+c);
            for (const k of keys.slice(0,8)) {
                const q = [tag+k,...path].join(">");
                if (q.length <= 240 && document.querySelectorAll(q).length === 1) return q;
            }
            let index = 1;
            for (let prev=p.previousElementSibling; prev; prev=prev.previousElementSibling) if (prev.localName === tag) index++;
            path.unshift(tag+":nth-of-type("+index+")");
        }
        return "";
    }
    function remember(event) {
        if (event.isTrusted) last = {target:event.target, x:event.clientX, y:event.clientY};
    }
    function manualTarget(el) {
        let target = el.closest("picture,a[href]") || el;
        for (let p=el; p && p!==document.body && p!==document.documentElement; p=p.parentElement) {
            if (p.matches("main,article,nav,header,footer,form")) break;
            if ((floating(p) || adBox.test(hint(p))) && safe(p)) {
                target = p;
                if (floating(p)) break;
            }
        }
        if (!safe(target)) return null;
        if (floating(target) && target.getBoundingClientRect().height >= innerHeight*.9 &&
            !/popup|banner|overlay|modal/i.test(hint(target)) && !target.matches("dialog,[role=dialog]")) target = el;
        if (!safe(target)) return null;
        return target;
    }
    function pick(x,y) {
        x /= devicePixelRatio; y /= devicePixelRatio;
        positions = new WeakMap();
        const el = last?.target?.isConnected && Math.hypot(last.x-x,last.y-y)<8 ? last.target : document.elementFromPoint(x,y);
        last = null;
        if (!el || el.closest('input,textarea,select,video,audio,[contenteditable=true]')) return "";
        const target = manualTarget(el);
        if (!target) return "";
        const result = selector(target) || asset(el);
        if (!result) {
            hide(target);
            return "temporary";
        }
        return result;
    }
    window[key] = {pick,stop(){
        stopProbe();
        pending.clear();
        observer.disconnect();
        styleGuard.disconnect();
        cancelAnimationFrame(frame);
        removeEventListener("contextmenu",remember,true);
        document.querySelectorAll(marked).forEach(reveal);
        document.adoptedStyleSheets = document.adoptedStyleSheets.filter(s=>s!==sheet);
        delete window[key];
    }};
    addEventListener("contextmenu",remember,true);
    if (auto || rules.length) {
        if (rules.length || document.querySelector(signals)) watch();
        pending.add(document.documentElement);
        flush();
        if (!watching) {
            for (const event of ["load","error","toggle"]) document.addEventListener(event,onMedia,true);
            document.addEventListener("visibilitychange",check);
            if (!document.hidden) probe = setTimeout(check, 350);
        }
    }
})
