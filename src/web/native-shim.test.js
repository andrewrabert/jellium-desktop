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
const audioPlayerSource = fs.readFileSync(path.join(__dirname, 'mpv-audio-player.js'), 'utf8');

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
    const documentListeners = new Map();
    const documentObj = {
        body,
        addEventListener(type, fn) {
            if (!documentListeners.has(type)) documentListeners.set(type, []);
            documentListeners.get(type).push(fn);
        },
        dispatchEvent(event) {
            for (const fn of documentListeners.get(event.type) || []) fn(event);
        },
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
        setTimeout: (...args) => setTimeout(...args),
        clearTimeout: (id) => clearTimeout(id),
        jmpNative: {
            playerPause: () => {},
            playerPlay: () => {},
            playerSetSpeed: () => {},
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
        vm.runInContext(audioPlayerSource, context, { filename: 'mpv-audio-player.js' });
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

test('navigating to another view while a video is still loading stops the load and hides the spinner', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    let spinnerVisible = false;
    const player = new window._mpvVideoPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() { spinnerVisible = true; }, hide() { spinnerVisible = false; } },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency() {} } },
        // jellyfin-web's playbackManager stops a video by tearing its player down.
        playbackManager: { stop: (p) => p.stop(true) }
    });

    // The server is still preparing the stream, so mpv never reports playing.
    player.play({
        url: 'https://example/slow-transcode',
        fullscreen: true,
        playMethod: 'Transcode',
        backdropUrl: 'https://example/backdrop',
        mediaSource: { MediaStreams: [] }
    });
    await flush();
    assert.strictEqual(spinnerVisible, true);
    assert.notStrictEqual(document.querySelector('.videoPlayerContainer'), null);

    // The back button only navigates: jellyfin-web shows the library view and
    // never tells the player to stop, since the video OSD was not open yet.
    document.dispatchEvent({ type: 'viewshow' });
    await flush();

    assert.deepStrictEqual(nativeCalls.at(-1), ['stop']);
    assert.strictEqual(document.querySelector('.videoPlayerContainer'), null);
    assert.strictEqual(spinnerVisible, false);
});

// jellyfin-web's playbackManager, as far as the players see it: it stops a
// player by tearing it down, and tears a player down when its load fails.
// `ui` records what the player asked of the spinner and the video OSD.
function makeVideoPlayer(window, playerEvents = [], ui = {}) {
    ui.spinnerVisible = false;
    ui.osdOpened = 0;
    ui.transparency = 0;
    return new window._mpvVideoPlayer({
        events: {
            trigger(player, name) {
                playerEvents.push(name);
                if (name === 'error') player.destroy();
            }
        },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() { ui.spinnerVisible = true; }, hide() { ui.spinnerVisible = false; } },
        appRouter: { showVideoOsd() { ui.osdOpened++; } },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency(level) { ui.transparency = level; } } },
        playbackManager: { stop: (p) => p.stop(true) }
    });
}

function makeAudioPlayer(window, playerEvents = []) {
    return new window._mpvAudioPlayer({
        events: { trigger: (_, name) => playerEvents.push(name) },
        appSettings: { get: () => '1', set() {} }
    });
}

const fullscreenVideo = (url) => ({
    url,
    fullscreen: true,
    playMethod: 'DirectPlay',
    backdropUrl: 'https://example/backdrop',
    mediaSource: { MediaStreams: [] }
});

test('a video that starts playing hides the spinner, uncovers the video and opens the OSD', async () => {
    const { window, document } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    const ui = {};
    const player = makeVideoPlayer(window, playerEvents, ui);

    player.play(fullscreenVideo('https://example/video'));
    await flush();
    assert.strictEqual(ui.spinnerVisible, true);
    assert.notStrictEqual(document.querySelector('.videoPlayerContainer').querySelector('.mpvPoster'), null);
    assert.strictEqual(ui.osdOpened, 0);

    window._nativeEmit('playing');
    assert.strictEqual(ui.spinnerVisible, false);
    assert.strictEqual(document.querySelector('.videoPlayerContainer').querySelector('.mpvPoster'), null);
    assert.strictEqual(ui.osdOpened, 1);
    assert.deepStrictEqual(playerEvents, ['playing']);
});

test('navigating to another view once the video plays leaves it playing', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    const player = makeVideoPlayer(window);

    player.play(fullscreenVideo('https://example/video'));
    await flush();
    window._nativeEmit('playing');
    const callsWhileVideoPlays = nativeCalls.length;

    // Opening the OSD is itself a view being shown.
    document.dispatchEvent({ type: 'viewshow' });
    await flush();

    assert.deepStrictEqual(nativeCalls.slice(callsWhileVideoPlays), []);
    assert.notStrictEqual(document.querySelector('.videoPlayerContainer'), null);
});

test('the next episode plays in the same dialog, covered by the backdrop until it starts', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    const ui = {};
    const player = makeVideoPlayer(window, playerEvents, ui);

    player.play(fullscreenVideo('https://example/episode-1'));
    await flush();
    window._nativeEmit('playing');
    const dialog = document.querySelector('.videoPlayerContainer');

    // playbackManager stops the same player without tearing it down.
    player.stop(false);
    assert.deepStrictEqual(nativeCalls.at(-1), ['stop']);
    assert.strictEqual(document.querySelector('.videoPlayerContainer'), dialog);
    assert.notStrictEqual(dialog.querySelector('.mpvPoster'), null);

    player.play(fullscreenVideo('https://example/episode-2'));
    await flush();
    assert.strictEqual(nativeCalls.at(-1)[1], 'https://example/episode-2');
    assert.strictEqual(document.querySelector('.videoPlayerContainer'), dialog);
    assert.notStrictEqual(dialog.querySelector('.mpvPoster'), null);

    window._nativeEmit('playing');
    assert.strictEqual(dialog.querySelector('.mpvPoster'), null);
    assert.strictEqual(ui.osdOpened, 2);
    assert.deepStrictEqual(playerEvents, ['playing', 'stopped', 'playing']);
});

test('a video that fails to load closes its dialog, hides the spinner and reports the error', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    const ui = {};
    const player = makeVideoPlayer(window, playerEvents, ui);

    player.play(fullscreenVideo('https://example/broken-video'));
    await flush();
    window._nativeEmit('error', 'decode failed');

    assert.strictEqual(document.querySelector('.videoPlayerContainer'), null);
    assert.strictEqual(ui.spinnerVisible, false);
    assert.strictEqual(ui.osdOpened, 0);
    assert.deepStrictEqual(nativeCalls.at(-1), ['stop']);
    assert.deepStrictEqual(playerEvents, ['error']);
});

test('another song chosen while music plays reports its own position', () => {
    const { window } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    const audio = makeAudioPlayer(window, playerEvents);

    audio.play({ url: 'https://example/song-1', mediaSource: {} });
    window._nativeEmit('playing');
    window._nativeUpdatePosition(90000);

    // playbackManager stops the same player without tearing it down.
    audio.stop(false);
    assert.strictEqual(audio.currentTime(), null);
    audio.play({ url: 'https://example/song-2', mediaSource: {} });
    window._nativeEmit('playing');

    playerEvents.length = 0;
    window._nativeUpdatePosition(5000);
    assert.deepStrictEqual(playerEvents, ['timeupdate']);
    assert.strictEqual(audio.currentTime(), 5000);
});

test('stopped music fades out, then stops mpv and leaves it at the volume it had before the fade', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const mpvVolumes = [];
    window.jmpNative.playerSetVolume = (volume) => mpvVolumes.push(volume);
    const playerEvents = [];
    let volumeWhenStopped = null;
    let srcWhenStopped = null;
    const audio = new window._mpvAudioPlayer({
        events: {
            trigger(player, name) {
                playerEvents.push(name);
                if (name === 'stopped') {
                    volumeWhenStopped = player.getVolume();
                    srcWhenStopped = player.currentSrc();
                }
            }
        },
        appSettings: { get: () => '1', set() {} }
    });

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    mpvVolumes.length = 0;
    playerEvents.length = 0;

    const stopped = audio.stop(true);
    for (let step = 0; step < 10; step++) {
        t.mock.timers.tick(100);
        await flush();
    }
    await stopped;

    assert.deepStrictEqual(mpvVolumes, [85, 70, 55, 40, 25, 10, 0, 100]);
    assert.strictEqual(volumeWhenStopped, 100);
    assert.strictEqual(srcWhenStopped, 'https://example/song');
    assert.strictEqual(audio.currentSrc(), null);
    assert.deepStrictEqual(playerEvents, ['stopped']);
    assert.deepStrictEqual(nativeCalls.at(-1), ['stop']);
});

test('navigating to another view while the video dialog is still opening never starts the video', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    const ui = {};
    const player = makeVideoPlayer(window, [], ui);

    // The dialog is zooming in; mpv has not been asked to load yet.
    player.play(fullscreenVideo('https://example/video'));
    document.dispatchEvent({ type: 'viewshow' });
    await flush();

    assert.strictEqual(nativeCalls.some(([cmd]) => cmd === 'load'), false);
    assert.strictEqual(document.querySelector('.videoPlayerContainer'), null);
    assert.strictEqual(ui.spinnerVisible, false);
    assert.strictEqual(ui.transparency, 0);
});

test('navigating to another view after a video failed to load leaves the music that followed playing', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    const video = makeVideoPlayer(window);
    const audio = makeAudioPlayer(window);

    video.play(fullscreenVideo('https://example/broken-video'));
    await flush();
    window._nativeEmit('error', 'decode failed');
    await flush();

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    const callsWhileMusicPlays = nativeCalls.length;

    document.dispatchEvent({ type: 'viewshow' });
    await flush();

    assert.deepStrictEqual(nativeCalls.slice(callsWhileMusicPlays), []);
});

test('music chosen while the stopped music still fades out reports its position', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window } = loadEnv({ withPlayers: true });
    let mpvVolume = null;
    window.jmpNative.playerSetVolume = (volume) => { mpvVolume = volume; };
    const playerEvents = [];
    let volumeWhenStopped = null;
    const audio = new window._mpvAudioPlayer({
        events: {
            trigger(player, name) {
                playerEvents.push(name);
                if (name === 'stopped') volumeWhenStopped = player.getVolume();
            }
        },
        appSettings: { get: () => '1', set() {} }
    });

    audio.play({ url: 'https://example/song-1', mediaSource: {} });
    window._nativeEmit('playing');

    // The user stops the music, then picks another song before the fade ends:
    // playbackManager stops the same player again, without tearing it down.
    const firstStop = audio.stop(true);
    audio.stop(false);
    await firstStop;
    assert.strictEqual(volumeWhenStopped, 100);

    audio.play({ url: 'https://example/song-2', mediaSource: {} });
    window._nativeEmit('playing');

    for (let step = 0; step < 10; step++) {
        t.mock.timers.tick(100);
        await flush();
    }

    playerEvents.length = 0;
    window._nativeUpdatePosition(5000);
    assert.deepStrictEqual(playerEvents, ['timeupdate']);
    assert.strictEqual(audio.currentTime(), 5000);
    assert.strictEqual(mpvVolume, 100);
});

test('music that finishes while fading out still tears the audio player down', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    let mpvVolume = null;
    window.jmpNative.playerSetVolume = (volume) => { mpvVolume = volume; };
    const playerEvents = [];
    const audio = makeAudioPlayer(window, playerEvents);

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    playerEvents.length = 0;

    const stopped = audio.stop(true);
    window._nativeEmit('finished');
    await stopped;

    assert.strictEqual(mpvVolume, 100);
    assert.deepStrictEqual(playerEvents, ['stopped']);
    assert.deepStrictEqual(nativeCalls.at(-1), ['stop']);

    // Signals were disconnected, so later mpv activity does not reach the audio player.
    playerEvents.length = 0;
    window._nativeEmit('playing');
    window._nativeUpdatePosition(5000);
    assert.deepStrictEqual(playerEvents, []);
});

test('a stopped listener sees the stopped src and stopping again does not recurse', async () => {
    const { window } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    let srcWhenStopped = null;
    const player = new window._mpvVideoPlayer({
        events: {
            trigger(p, name) {
                playerEvents.push(name);
                if (name === 'stopped') {
                    srcWhenStopped = p.currentSrc();
                    p.stop(false);
                }
            }
        },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() {}, hide() {} },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency() {} } },
        playbackManager: { stop: (p) => p.stop(true) }
    });

    player.play(fullscreenVideo('https://example/video'));
    await flush();
    window._nativeEmit('playing');
    playerEvents.length = 0;

    player.stop(false);
    assert.strictEqual(srcWhenStopped, 'https://example/video');
    assert.strictEqual(player.currentSrc(), null);
    assert.deepStrictEqual(playerEvents, ['stopped']);
});

test('stopping music again while it fades out leaves mpv at the volume it had before the fade', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window } = loadEnv({ withPlayers: true });
    let mpvVolume = null;
    window.jmpNative.playerSetVolume = (volume) => { mpvVolume = volume; };
    const audio = makeAudioPlayer(window);

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    assert.strictEqual(mpvVolume, 100);

    // The user stops the music, then starts a video before the fade ends:
    // playbackManager tears the audio player down a second time.
    audio.stop(true);
    const stopped = audio.stop(true);
    for (let step = 0; step < 10; step++) {
        t.mock.timers.tick(100);
        await flush();
    }
    await stopped;

    assert.strictEqual(mpvVolume, 100);
});

test('music that fails while fading out still tears the audio player down', async () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    let mpvVolume = null;
    window.jmpNative.playerSetVolume = (volume) => { mpvVolume = volume; };
    const playerEvents = [];
    const audio = makeAudioPlayer(window, playerEvents);

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    playerEvents.length = 0;

    const stopped = audio.stop(true);
    window._nativeEmit('error', 'decode failed');
    await stopped;

    assert.strictEqual(mpvVolume, 100);
    assert.deepStrictEqual(playerEvents, ['error']);
    assert.deepStrictEqual(nativeCalls.at(-1), ['stop']);

    // Signals were disconnected, so later mpv activity does not reach the audio player.
    playerEvents.length = 0;
    window._nativeEmit('paused');
    window._nativeUpdatePosition(5000);
    assert.deepStrictEqual(playerEvents, []);
});

test('tearing down music that already finished stops listening to mpv and sends it nothing', () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    const audio = makeAudioPlayer(window, playerEvents);

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    window._nativeUpdateDuration(180000);
    window._nativeEmit('finished');
    const callsOnceFinished = nativeCalls.length;
    playerEvents.length = 0;

    // Whatever plays in mpv now belongs to another player.
    audio.stop(true);
    assert.deepStrictEqual(nativeCalls.slice(callsOnceFinished), []);
    assert.strictEqual(audio.duration(), null);

    window._nativeEmit('paused');
    window._nativeUpdatePosition(5000);
    assert.deepStrictEqual(playerEvents, []);
});
