// Unit tests for native-shim signals and the pending load. Run with:
//
//     node --test src/web/native-shim.test.js
//
// (or `just test-js`).
const test = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const shimTemplate = fs.readFileSync(path.join(__dirname, 'native-shim.js'), 'utf8')
    .replace('__SETTINGS_JSON__', '{}')
    .replace('__APP_VERSION__', '0.0.0-test')
    .replace('__SERVER_URL__', '')
    .replace('__WINDOW_DECORATIONS__', 'null')
    .replace('__WINDOW_DECORATION_OPTIONS__', '[]')
    .replace('__DEVICE_PROFILE_JSON__', '{}');
const playerBaseSource = fs.readFileSync(path.join(__dirname, 'mpv-player-base.js'), 'utf8');
const videoPlayerSource = fs.readFileSync(path.join(__dirname, 'mpv-video-player.js'), 'utf8');

function makeElement(tag) {
    const classes = new Set();
    const children = [];
    const el = {
        tagName: tag.toUpperCase(),
        style: {},
        parentNode: null,
        classList: {
            add: (c) => classes.add(c),
            remove: (c) => classes.delete(c),
            contains: (c) => classes.has(c)
        },
        appendChild(child) {
            child.parentNode = el;
            children.push(child);
            return child;
        },
        removeChild(child) {
            const idx = children.indexOf(child);
            if (idx >= 0) children.splice(idx, 1);
            child.parentNode = null;
            return child;
        },
        remove() {
            if (el.parentNode) el.parentNode.removeChild(el);
        },
        querySelector(sel) {
            if (sel.startsWith('.')) {
                const name = sel.slice(1);
                return children.find((c) => c.classList.contains(name)) || null;
            }
            return null;
        },
        addEventListener(type, fn) {
            if (type === 'animationend') queueMicrotask(fn);
        },
        children
    };
    return el;
}

function loadEnv({ withPlayers = false } = {}) {
    const nativeCalls = [];
    const body = makeElement('body');
    const documentObj = {
        body,
        addEventListener() {},
        createElement: makeElement,
        querySelector(sel) {
            return body.querySelector(sel);
        }
    };
    body.insertBefore = (child) => body.appendChild(child);

    const context = {
        document: documentObj,
        navigator: { userAgent: 'test', platform: 'Linux' },
        console: { debug() {}, log() {}, error() {} },
        jmpNative: {
            playerLoad: (...args) => nativeCalls.push(['load', ...args]),
            playerStop: () => nativeCalls.push(['stop']),
            playerSetVolume: () => {},
            playerSetAspectMode: () => {},
            playerSetSubtitleDelay: () => {},
            playerOsdActive: () => {},
            notifyRateChange: () => {}
        }
    };
    context.window = context;
    vm.createContext(context);
    vm.runInContext(shimTemplate, context, { filename: 'native-shim.js' });
    if (withPlayers) {
        vm.runInContext(playerBaseSource, context, { filename: 'mpv-player-base.js' });
        vm.runInContext(videoPlayerSource, context, { filename: 'mpv-video-player.js' });
    }
    return { window: context, document: documentObj, nativeCalls };
}

function loadMedia(player, url, callback) {
    player.load(
        url,
        { startMilliseconds: 0, isInfiniteStream: false },
        null,
        1,
        1,
        0,
        '',
        '',
        callback
    );
}

test('signal dispatch invokes every listener even when one disconnects itself', () => {
    const { window } = loadEnv();
    const { playing } = window.api.player;
    const called = [];

    const first = () => {
        called.push('first');
        playing.disconnect(first);
    };
    const second = () => called.push('second');
    const third = () => called.push('third');

    playing.connect(first);
    playing.connect(second);
    playing.connect(third);

    window._nativeEmit('playing');
    assert.deepStrictEqual(called, ['first', 'second', 'third']);

    called.length = 0;
    window._nativeEmit('playing');
    assert.deepStrictEqual(called, ['second', 'third']);
});

test('signal dispatch skips a listener disconnected by an earlier handler', () => {
    const { window } = loadEnv();
    const { playing } = window.api.player;
    const called = [];

    const second = () => called.push('second');
    const first = () => {
        called.push('first');
        playing.disconnect(second);
    };
    const third = () => called.push('third');

    playing.connect(first);
    playing.connect(second);
    playing.connect(third);

    window._nativeEmit('playing');
    assert.deepStrictEqual(called, ['first', 'third']);
});

test('a load reports once when it starts playing or fails', () => {
    const { window } = loadEnv();
    const { player } = window.api;
    let started = 0;

    loadMedia(player, 'https://example/video-1', () => started++);
    window._nativeEmit('playing');
    window._nativeEmit('playing');
    window._nativeEmit('error', 'late');
    assert.strictEqual(started, 1);

    let failed = 0;
    loadMedia(player, 'https://example/video-2', () => failed++);
    window._nativeEmit('error', 'decode failed');
    window._nativeEmit('playing');
    assert.strictEqual(failed, 1);
});

test('a superseded load never reports; the newer load does', () => {
    const { window } = loadEnv();
    const { player } = window.api;
    const reported = [];
    const playerEvents = [];

    player.playing.connect(() => playerEvents.push('playing'));
    loadMedia(player, 'https://example/quality-1', () => reported.push('quality-1'));
    loadMedia(player, 'https://example/quality-2', () => reported.push('quality-2'));
    assert.deepStrictEqual(reported, []);

    window._nativeEmit('playing');
    window._nativeEmit('playing');
    assert.deepStrictEqual(playerEvents, ['playing', 'playing']);
    assert.deepStrictEqual(reported, ['quality-2']);
});

test('a load stopped before it plays never reports, including during the next video', () => {
    const { window } = loadEnv();
    const { player } = window.api;
    const reported = [];
    const playerEvents = [];

    player.playing.connect(() => playerEvents.push('video-player'));
    loadMedia(player, 'https://example/video-1', () => reported.push('video-1'));
    player.stop();
    window._nativeEmit('playing');
    assert.deepStrictEqual(reported, []);

    loadMedia(player, 'https://example/video-2', () => reported.push('video-2'));
    window._nativeEmit('playing');
    assert.deepStrictEqual(playerEvents, ['video-player', 'video-player']);
    assert.deepStrictEqual(reported, ['video-2']);
});

test('a load still reports when a listener stops the player during its playing or error signal', () => {
    const { window } = loadEnv();
    const { player } = window.api;

    for (const [signal, args] of [['playing', []], ['error', ['boom']]]) {
        let reported = 0;
        const stopper = () => {
            player[signal].disconnect(stopper);
            player.stop();
        };
        player[signal].connect(stopper);
        loadMedia(player, 'https://example/video', () => reported++);

        window._nativeEmit(signal, ...args);
        assert.strictEqual(reported, 1, signal);
    }
});

test('a load without a callback still drops a prior pending load', () => {
    const { window } = loadEnv();
    const { player } = window.api;
    let reported = 0;

    loadMedia(player, 'https://example/video-1', () => reported++);
    loadMedia(player, 'https://example/video-2');
    window._nativeEmit('playing');
    assert.strictEqual(reported, 0);
});

const flush = () => new Promise((resolve) => setImmediate(resolve));

test('mpvVideoPlayer.play of a superseded load never resolves or selects its external audio', async () => {
    const { window } = loadEnv({ withPlayers: true });
    const audioSelections = [];
    const player = new window._mpvVideoPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() {}, hide() {} },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency() {} } },
        playbackManager: {}
    });
    player.setAudioStreamIndex = (i) => audioSelections.push(i);

    const makeOptions = (url, extAudioIdx) => ({
        url,
        fullscreen: false,
        playMethod: 'DirectPlay',
        mediaSource: { MediaStreams: [{ Type: 'Audio', Index: extAudioIdx, IsExternal: true }] }
    });

    let firstResolved = false;
    player.play(makeOptions('https://example/q1', 99)).then(() => { firstResolved = true; });
    await flush();
    const second = player.play(makeOptions('https://example/q2', 42));
    await flush();

    window._nativeEmit('playing');
    await second;
    await flush();
    assert.strictEqual(firstResolved, false);
    assert.deepStrictEqual(audioSelections, [42]);
    assert.strictEqual(player._videoDialog.querySelector('.mpvPoster'), null);
});
