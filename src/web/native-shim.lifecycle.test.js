const test = require('node:test');
const assert = require('node:assert/strict');
const { loadEnv, loadMedia } = require('./native-shim.test-helpers.js');

for (const signal of ['playing', 'error']) {
    test(`a replacement load created during ${signal} waits for its own playing signal`, () => {
        const { window } = loadEnv();
        const { player } = window.api;
        const reported = [];
        const replace = () => {
            player[signal].disconnect(replace);
            loadMedia(player, 'https://example/replacement', () => reported.push('replacement'));
        };
        player[signal].connect(replace);
        loadMedia(player, 'https://example/old', () => reported.push('old'));

        window._nativeEmit(signal);
        assert.deepEqual(reported, []);
        window._nativeEmit('playing');
        window._nativeEmit('playing');
        assert.deepEqual(reported, ['replacement']);
    });
}

test('a load that finishes before playing cannot complete on a later playing signal', () => {
    const { window } = loadEnv();
    let started = false;
    loadMedia(window.api.player, 'https://example/empty', () => { started = true; });
    window._nativeEmit('finished');
    window._nativeEmit('playing');
    assert.equal(started, false);
});

test('a load that is canceled before playing cannot complete on a later playing signal', () => {
    const { window } = loadEnv();
    let started = false;
    loadMedia(window.api.player, 'https://example/canceled', () => { started = true; });
    window._nativeEmit('canceled');
    window._nativeEmit('playing');
    assert.equal(started, false);
});

test('a stale error while idle does not report an error or stop mpv', () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const playerEvents = [];
    const video = new window._mpvVideoPlayer({
        events: { trigger: (_, name) => playerEvents.push(name) },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() {}, hide() {} },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency() {} } },
        playbackManager: { stop: (p) => p.stop(true) }
    });
    video.play({ url: 'https://example/video', fullscreen: false, mediaSource: { MediaStreams: [] } });
    return new Promise(setImmediate).then(() => {
        window._nativeEmit('playing');
        window._nativeEmit('finished');
        playerEvents.length = 0;
        const callsAfterFinish = nativeCalls.length;

        window._nativeEmit('error', 'stale');
        assert.deepEqual(playerEvents, []);
        assert.deepEqual(nativeCalls.slice(callsAfterFinish), []);
    });
});

test('stopping loading audio without teardown cannot complete its abandoned play promise', async () => {
    const { window } = loadEnv({ withPlayers: true });
    const player = new window._mpvAudioPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {} }
    });
    let started = false;
    player.play({ url: 'https://example/song', mediaSource: {} }).then(() => { started = true; });
    await player.stop(false);
    window._nativeEmit('playing');
    await new Promise(setImmediate);
    assert.equal(started, false);
});

test('_nativeEmitForLoad drops signals from superseded or stopped loads and delivers active load signals', () => {
    const { window, nativeCalls } = loadEnv();
    const { player } = window.api;
    const seen = [];
    for (const signal of ['playing', 'error', 'finished', 'canceled']) {
        player[signal].connect(() => seen.push(signal));
    }

    let firstStarted = false;
    loadMedia(player, 'https://example/first', () => { firstStarted = true; });
    const firstId = nativeCalls.at(-1).at(-1);
    player.stop();

    // Late signals from the stopped load are ignored completely.
    window._nativeEmitForLoad(firstId, 'canceled');
    window._nativeEmitForLoad(firstId, 'playing');
    assert.equal(firstStarted, false);
    assert.deepEqual(seen, []);

    let secondStarted = false;
    loadMedia(player, 'https://example/second', () => { secondStarted = true; });
    const secondId = nativeCalls.at(-1).at(-1);
    assert.notEqual(secondId, firstId);

    // Late signals from load 1 cannot affect load 2.
    window._nativeEmitForLoad(firstId, 'canceled');
    window._nativeEmitForLoad(firstId, 'error', 'old');
    window._nativeEmitForLoad(firstId, 'finished');
    assert.deepEqual(seen, []);

    // Active load signals still fire and complete the pending load.
    window._nativeEmitForLoad(secondId, 'playing');
    assert.equal(secondStarted, true);
    assert.deepEqual(seen, ['playing']);
});

test('stopping loading audio without teardown stops mpv so the abandoned song does not play', async () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const player = new window._mpvAudioPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {} }
    });

    player.play({ url: 'https://example/song-1', mediaSource: {} });
    const callsBeforeStop = nativeCalls.length;

    await player.stop(false);
    assert.deepEqual(
        nativeCalls.slice(callsBeforeStop),
        [['stop']],
        'stop(false) while audio is loading left mpv loading the abandoned track'
    );
});

test('tearing down idle video removes a lingering dialog without stopping mpv', async () => {
    const { window, document, nativeCalls } = loadEnv({ withPlayers: true });
    const video = new window._mpvVideoPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() {}, hide() {} },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency() {} } },
        playbackManager: { stop: (p) => p.stop(true) }
    });

    // Video finishes naturally while the manager leaves the dialog open
    // (e.g. EnableNextEpisodeAutoPlay === false in jellyfin-web).
    video.play({ url: 'https://example/ep-1', fullscreen: false, mediaSource: { MediaStreams: [] } });
    await new Promise(setImmediate);
    window._nativeEmit('playing');
    window._nativeEmit('finished');
    assert.notEqual(document.querySelector('.videoPlayerContainer'), null);

    const callsAfterFinish = nativeCalls.length;
    await video.stop(true);

    assert.equal(document.querySelector('.videoPlayerContainer'), null);
    assert.deepEqual(
        nativeCalls.slice(callsAfterFinish),
        [],
        'stop(true) on idle video sent stop to mpv even though nothing of this player is active'
    );
});

test('stopping a playing video with teardown sends stop to mpv once', async () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const video = new window._mpvVideoPlayer({
        events: {
            trigger(p, name) {
                if (name === 'stopped') p.destroy();
            }
        },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: { show() {}, hide() {} },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (k) => k },
        dashboard: { default: { setBackdropTransparency() {} } },
        playbackManager: { stop: (p) => p.stop(true) }
    });

    video.play({ url: 'https://example/ep-1', fullscreen: false, mediaSource: { MediaStreams: [] } });
    await new Promise(setImmediate);
    window._nativeEmit('playing');

    const callsBeforeStop = nativeCalls.length;
    await video.stop(true);

    assert.deepEqual(
        nativeCalls.slice(callsBeforeStop),
        [['stop']],
        'stop(true) sent redundant playerStop commands to mpv'
    );
});

test('a stopped listener starting a replacement video is not torn down by stop(true)', async () => {
    const { window, document } = loadEnv({ withPlayers: true });
    const replacement = { url: 'https://example/ep-2', fullscreen: false, mediaSource: { MediaStreams: [] } };
    let startedReplacement = false;
    const video = new window._mpvVideoPlayer({
        events: {
            trigger(p, name) {
                if (name === 'stopped' && !startedReplacement) {
                    startedReplacement = true;
                    p.play(replacement);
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

    video.play({ url: 'https://example/ep-1', fullscreen: false, mediaSource: { MediaStreams: [] } });
    await new Promise(setImmediate);
    window._nativeEmit('playing');

    await video.stop(true);
    await new Promise(setImmediate);

    assert.equal(video.currentSrc(), replacement.url);
    assert.notEqual(document.querySelector('.videoPlayerContainer'), null);
});
