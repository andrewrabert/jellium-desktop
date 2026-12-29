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

test('delayed canceled from a prior video stop(false) does not hang the next episode load', async () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const video = new window._mpvVideoPlayer({
        events: { trigger() {} },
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

    await video.stop(false);
    assert.deepEqual(nativeCalls.at(-1), ['stop']);

    let nextStarted = false;
    video.play({ url: 'https://example/ep-2', fullscreen: false, mediaSource: { MediaStreams: [] } })
        .then(() => { nextStarted = true; });
    await new Promise(setImmediate);
    assert.equal(nativeCalls.at(-1)[0], 'load');
    assert.equal(nativeCalls.at(-1)[1], 'https://example/ep-2');

    // Async EndReason::Canceled from ep-1's playerStop arrives after ep-2 called playerLoad.
    window._nativeEmit('canceled');
    window._nativeEmit('playing');
    await new Promise(setImmediate);

    assert.equal(
        nextStarted,
        true,
        'stale canceled from prior stop() dropped pendingLoad and left the replacement play() promise unsettled'
    );
});

test('delayed canceled from stopping loading audio does not hang the replacement song load', async () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const audio = new window._mpvAudioPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {} }
    });

    audio.play({ url: 'https://example/song-1', mediaSource: {} });
    await audio.stop(false);
    assert.deepEqual(nativeCalls.at(-1), ['stop']);

    let nextStarted = false;
    audio.play({ url: 'https://example/song-2', mediaSource: {} })
        .then(() => { nextStarted = true; });
    assert.equal(nativeCalls.at(-1)[0], 'load');
    assert.equal(nativeCalls.at(-1)[1], 'https://example/song-2');

    // Async EndReason::Canceled from song-1's playerStop arrives after song-2 called playerLoad.
    window._nativeEmit('canceled');
    window._nativeEmit('playing');
    await new Promise(setImmediate);

    assert.equal(
        nextStarted,
        true,
        'stale canceled from prior stop() dropped pendingLoad and left the replacement play() promise unsettled'
    );
});

test('audio stop(false) during fade-out cancels the fade without destroying or sending playerStop', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const audio = new window._mpvAudioPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {} }
    });

    audio.play({ url: 'https://example/song-1', mediaSource: {} });
    window._nativeEmit('playing');
    window._nativeUpdateDuration(180000);

    const firstStop = audio.stop(true);
    const callsBeforeStopFalse = nativeCalls.length;

    // Simulates jellyfin-web's onPlaybackChanging(audio, audio, song2) unbinding 'stopped'
    // and calling stop(false) mid-fade to switch tracks on the same player.
    await audio.stop(false);
    await firstStop;

    assert.deepEqual(
        nativeCalls.slice(callsBeforeStopFalse),
        [],
        'stop(false) during fade-out inherited teardown and sent playerStop to mpv'
    );
    assert.equal(
        audio.duration(),
        180000,
        'stop(false) during fade-out ran destroy() and wiped player state'
    );
});

test('destroying audio after stop(false) still stops mpv so the paused song is not left loaded', async () => {
    const { window, nativeCalls } = loadEnv({ withPlayers: true });
    const audio = new window._mpvAudioPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {} }
    });

    audio.play({ url: 'https://example/song-1', mediaSource: {} });
    window._nativeEmit('playing');

    await audio.stop(false);
    const callsBeforeDestroy = nativeCalls.length;

    // Simulates jellyfin-web's cancelPlayback() tearing down the player if the
    // replacement track fails before audio.play() is reached.
    audio.destroy();

    assert.deepEqual(
        nativeCalls.slice(callsBeforeDestroy),
        [['stop']],
        'destroy() after stop(false) skipped playerStop and left the paused track loaded in mpv'
    );
});

test('audio fade-out pauses mpv at zero volume before restoring the pre-fade volume', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window } = loadEnv({ withPlayers: true });
    const ops = [];
    window.jmpNative.playerSetVolume = (v) => ops.push(['volume', v]);
    window.jmpNative.playerPause = () => ops.push(['pause']);
    window.jmpNative.playerStop = () => ops.push(['stop']);

    const audio = new window._mpvAudioPlayer({
        events: { trigger() {} },
        appSettings: { get: () => '1', set() {} }
    });

    audio.play({ url: 'https://example/song', mediaSource: {} });
    window._nativeEmit('playing');
    ops.length = 0;

    const stopped = audio.stop(true);
    for (let step = 0; step < 10; step++) {
        t.mock.timers.tick(100);
        await new Promise(setImmediate);
    }
    await stopped;

    const zeroIdx = ops.findIndex(([op, val]) => op === 'volume' && val === 0);
    const pauseIdx = ops.findIndex(([op]) => op === 'pause');
    const restoreIdx = ops.findIndex(([op, val], i) => i > zeroIdx && op === 'volume' && val === 100);
    assert.ok(zeroIdx >= 0 && pauseIdx >= 0 && restoreIdx >= 0, `unexpected fade sequence: ${JSON.stringify(ops)}`);
    assert.ok(
        pauseIdx > zeroIdx && pauseIdx < restoreIdx,
        `expected pause between volume 0 and volume 100 restore, got: ${JSON.stringify(ops)}`
    );
});

for (const mediaType of ['audio', 'video']) {
    test(`stopping ${mediaType} with teardown clears currentTime`, async (t) => {
        t.mock.timers.enable({ apis: ['setTimeout'] });
        const { window } = loadEnv({ withPlayers: true });
        const player = mediaType === 'audio'
            ? new window._mpvAudioPlayer({
                events: { trigger() {} },
                appSettings: { get: () => '1', set() {} }
            })
            : new window._mpvVideoPlayer({
                events: { trigger() {} },
                appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
                loading: { show() {}, hide() {} },
                appRouter: { showVideoOsd() {} },
                globalize: { translate: (k) => k },
                dashboard: { default: { setBackdropTransparency() {} } },
                playbackManager: { stop: (p) => p.stop(true) }
            });

        player.play({ url: 'https://example/item', fullscreen: false, mediaSource: { MediaStreams: [] } });
        await new Promise(setImmediate);
        window._nativeEmit('playing');
        window._nativeUpdatePosition(45000);
        assert.equal(player.currentTime(), 45000);

        const stopped = player.stop(true);
        if (mediaType === 'audio') {
            for (let step = 0; step < 10; step++) {
                t.mock.timers.tick(100);
                await new Promise(setImmediate);
            }
        }
        await stopped;

        assert.equal(
            player.currentTime(),
            null,
            `stop(true) left stale currentTime on idle ${mediaType} player`
        );
    });
}
