// Unit tests for the mpv players' playbackManager lifecycle contract. Run with:
//
//     node --test src/web/playback-manager.test.js
//
// (or `just test-js`). The fake playbackManager below mirrors jellyfin-web's
// onPlaybackStarted, onPlaybackError, onPlaybackStopped, changeStreamToUrl and
// setSrcIntoPlayer lifecycle state (notably `player.isChangingStream`,
// `player.streamInfo` and `_currentPlayer`).
const test = require('node:test');
const assert = require('node:assert/strict');
const { loadEnv } = require('./native-shim.test-helpers.js');

function makePlaybackManager(reports, retries) {
    const self = {
        _currentPlayer: null,
        _playNextAfterEnded: false
    };

    function getCurrentTicks(player) {
        return (player.currentTime() || 0) * 10000;
    }

    function getMediaError(e) {
        return e?.name === 'NotSupportedError' ? 'MEDIA_NOT_SUPPORTED' : 'PLAYER_ERROR';
    }

    function onPlaybackStarted(player, _playOptions, streamInfo) {
        self._currentPlayer = player;
        player.streamInfo = streamInfo;
        self._playNextAfterEnded = true;
        reports.push('reportPlaybackStart');
        streamInfo.started = true;
        reports.push('timer-start');
    }

    function onPlaybackError(e, error) {
        const player = this;
        error = error || {};
        const streamInfo = error.streamInfo || player.streamInfo;

        if (streamInfo?.url) {
            const url = streamInfo.url.toLowerCase();
            const isAlreadyFallbacking = url.includes('transcodereasons');
            const preventsVideoCopy = url.includes('allowvideostreamcopy=false');
            const preventsAudioCopy = url.includes('allowaudiostreamcopy=false');

            if (streamInfo.mediaSource?.SupportsTranscoding && (!preventsVideoCopy || !preventsAudioCopy)) {
                const startTime = getCurrentTicks(player) || streamInfo.playerStartPositionTicks;
                const tryVideoCopy = streamInfo.item?.LocationType === 'Remote' && !isAlreadyFallbacking;
                retries.push({
                    player,
                    ticks: startTime,
                    params: {
                        EnableDirectPlay: false,
                        EnableDirectStream: tryVideoCopy,
                        AllowVideoStreamCopy: tryVideoCopy,
                        AllowAudioStreamCopy: preventsAudioCopy || preventsVideoCopy ? false : null
                    }
                });
                return;
            }
        }

        onPlaybackStopped.call(player, e, `.${error.type}`);
    }

    function onPlaybackStopped() {
        const player = this;
        if (player.isChangingStream) return;

        reports.push('timer-stop');
        const streamInfo = player.streamInfo;
        if (streamInfo) {
            streamInfo.ended = true;
            reports.push('reportPlaybackStopped');
        }
        player.streamInfo = null;
        player.destroy();
        if (!self._currentPlayer || player.id === self._currentPlayer.id) {
            self._currentPlayer = null;
        }
    }

    function setSrcIntoPlayer(_apiClient, player, streamInfo) {
        player.streamInfo = streamInfo;
        return player.play(streamInfo).then(() => {
            player.isChangingStream = false;
            streamInfo.started = true;
            streamInfo.ended = false;
            reports.push('progress');
        }, (e) => {
            player.isChangingStream = false;
            onPlaybackError.call(player, e, {
                type: getMediaError(e),
                streamInfo
            });
        });
    }

    function changeStreamToUrl(apiClient, player, playSessionId, streamInfo) {
        player.isChangingStream = true;
        if (player.streamInfo && playSessionId) {
            apiClient.stopActiveEncodings(playSessionId).then(() => {
                const afterSetSrc = () => apiClient.stopActiveEncodings(playSessionId);
                setSrcIntoPlayer(apiClient, player, streamInfo).then(afterSetSrc, afterSetSrc);
            });
        } else {
            setSrcIntoPlayer(apiClient, player, streamInfo);
        }
    }

    return {
        self,
        manager: { onPlaybackStarted, onPlaybackError, onPlaybackStopped, setSrcIntoPlayer, changeStreamToUrl }
    };
}

function setup(mediaType = 'video') {
    const env = loadEnv({ withPlayers: true });
    const reports = [];
    const retries = [];
    const ui = { spinnerVisible: false };
    const stream = {
        url: 'https://example/video',
        item: { ServerId: 'server' },
        mediaSource: { SupportsTranscoding: false },
        fullscreen: false
    };
    const { self, manager } = makePlaybackManager(reports, retries);
    const Player = mediaType === 'audio' ? env.window._mpvAudioPlayer : env.window._mpvVideoPlayer;
    const player = new Player({
        events: {
            trigger(p, name, args) {
                if (name === 'error') manager.onPlaybackError.call(p, {}, args[0]);
                if (name === 'stopped') manager.onPlaybackStopped.call(p, {});
            }
        },
        appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
        loading: {
            show() { ui.spinnerVisible = true; },
            hide() { ui.spinnerVisible = false; }
        },
        appRouter: { showVideoOsd() {} },
        globalize: { translate: (key) => key },
        playbackManager: {
            stop(p) {
                self._playNextAfterEnded = false;
                return p.stop(true);
            }
        }
    });
    player.streamInfo = stream;
    player.isChangingStream = false;
    return { ...env, player, manager, reports, retries, stream, data: player, self, ui };
}

const flush = () => new Promise(setImmediate);

test('a fatal initial load error cannot report playback started after teardown', async () => {
    const { window, player, manager, reports, stream, self } = setup();
    // playAfterBitrateDetect attaches this success continuation to player.play.
    player.play(stream).then(() => manager.onPlaybackStarted(player, {}, stream));
    await flush();
    window._nativeEmit('error', 'decode failed');
    await flush();

    assert.ok(reports.includes('reportPlaybackStopped'), 'The error must reach the manager');
    assert.equal(reports.includes('reportPlaybackStart'), false,
        'The failed load reported a new playback start after reporting stopped');
    assert.equal(self._currentPlayer, null, 'The destroyed player became active again');
    assert.equal(reports.includes('timer-start'), false, 'Progress reporting restarted after teardown');
});

test('navigation cannot tear down a changing stream while leaving the manager changing streams', async () => {
    const { window, document, nativeCalls, player, manager, reports, stream, data, self } = setup();
    const initial = player.play(stream);
    await flush();
    window._nativeEmit('playing');
    await initial;
    manager.onPlaybackStarted(player, {}, stream);
    reports.length = 0;

    // changeStreamToUrl sets this before setSrcIntoPlayer loads a new quality/track.
    data.isChangingStream = true;
    const replacement = { ...stream, fullscreen: true, url: 'https://example/transcode.m3u8' };
    manager.setSrcIntoPlayer({}, player, replacement);
    await flush();
    assert.equal(player.currentSrc(), replacement.url);
    const beforeNavigation = nativeCalls.length;

    document.dispatchEvent({ type: 'viewshow' });
    await flush();

    assert.ok(nativeCalls.slice(beforeNavigation).some(([command]) => command === 'stop'));
    assert.equal(data.isChangingStream, false,
        'Navigation destroyed the player but abandoned the promise that clears isChangingStream');
    assert.equal(self._currentPlayer, null);
    assert.ok(reports.includes('reportPlaybackStopped'), 'The cancelled stream was never reported stopped');
});

for (const mediaType of ['audio', 'video']) {
    test(`stopping ${mediaType} while a transcoding retry is pending releases the active player`, async () => {
        const { window, player, manager, reports, retries, stream, self } = setup(mediaType);
        const direct = { ...stream, mediaSource: { SupportsTranscoding: true } };
        const initial = player.play(direct);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, direct);
        reports.length = 0;

        window._nativeEmit('error', 'broken pipe');
        await flush();
        assert.equal(retries.length, 1);
        assert.equal(self._currentPlayer, player);
        assert.deepEqual(reports, []);

        // Stop before the server answers the retry with a replacement stream.
        // playbackManager.stop disables automatic advancement before stopping.
        self._playNextAfterEnded = false;
        await player.stop(true);

        assert.equal(self._currentPlayer, null,
            'Stop left the player active while its transcoding retry was pending');
        assert.equal(player.streamInfo, null);
        assert.equal(direct.ended, true);
        assert.deepEqual(reports, ['timer-stop', 'reportPlaybackStopped']);
    });

    test(`a failed ${mediaType} stream change reports stopped and releases the active player`, async () => {
        const { window, player, manager, reports, stream, self } = setup(mediaType);
        const initial = player.play(stream);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, stream);
        reports.length = 0;

        manager.changeStreamToUrl({}, player, null, { ...stream, url: 'https://example/broken' });
        await flush();
        assert.equal(player.isChangingStream, true);
        window._nativeEmit('error', 'decode failed');
        await flush();

        assert.equal(player.isChangingStream, false);
        assert.equal(self._currentPlayer, null);
        assert.equal(player.streamInfo, null);
        assert.deepEqual(reports, ['timer-stop', 'reportPlaybackStopped']);
    });

    test(`a failed ${mediaType} stream change can recover through transcoding`, async () => {
        const { window, player, manager, reports, retries, stream, self } = setup(mediaType);
        const initial = player.play(stream);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, stream);
        reports.length = 0;

        manager.changeStreamToUrl({}, player, null, {
            ...stream,
            url: 'https://example/unsupported',
            mediaSource: { SupportsTranscoding: true }
        });
        await flush();
        window._nativeEmit('error', 'decode failed');
        await flush();
        assert.equal(retries.length, 1);
        assert.equal(retries[0].params.EnableDirectPlay, false);
        assert.equal(self._currentPlayer, player);
        assert.deepEqual(reports, []);

        // The server answers the manager's retry with a transcoded source.
        const transcoded = { ...stream, url: 'https://example/transcoded.m3u8', playMethod: 'Transcode' };
        manager.changeStreamToUrl({}, player, null, transcoded);
        await flush();
        assert.equal(player.isChangingStream, true);
        window._nativeEmit('playing');
        await flush();

        assert.equal(player.isChangingStream, false);
        assert.equal(player.currentSrc(), transcoded.url);
        assert.equal(player.streamInfo, transcoded);
        assert.equal(transcoded.started, true);
        assert.equal(self._currentPlayer, player);
        assert.deepEqual(reports, ['progress']);
    });

    test(`ending the old ${mediaType} stream while stopActiveEncodings runs does not tear down the stream change`, async () => {
        const { window, player, manager, reports, stream, self } = setup(mediaType);
        const initial = player.play(stream);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, stream);
        reports.length = 0;

        let releaseStopEncodings;
        const stopEncodingsCalls = [];
        const apiClient = {
            stopActiveEncodings(sessionId) {
                stopEncodingsCalls.push(sessionId);
                if (stopEncodingsCalls.length === 1) {
                    return new Promise((resolve) => { releaseStopEncodings = resolve; });
                }
                return Promise.resolve();
            }
        };
        const replacement = { ...stream, url: 'https://example/new-bitrate.m3u8' };
        manager.changeStreamToUrl(apiClient, player, 'session-1', replacement);
        assert.equal(player.isChangingStream, true);

        // Server killed the previous ffmpeg job before stopActiveEncodings resolved.
        window._nativeEmit('finished');
        await flush();
        assert.equal(player.isChangingStream, true, 'Old-stream EOF cleared isChangingStream mid-switch');
        assert.equal(self._currentPlayer, player, 'Old-stream EOF tore down the active player');
        assert.deepEqual(reports, []);

        releaseStopEncodings();
        await flush();
        window._nativeEmit('playing');
        await flush();

        assert.equal(player.isChangingStream, false);
        assert.equal(player.currentSrc(), replacement.url);
        assert.equal(self._currentPlayer, player);
        assert.deepEqual(reports, ['progress']);
        assert.deepEqual(stopEncodingsCalls, ['session-1', 'session-1']);
    });

    test(`an error on the old ${mediaType} stream while stopActiveEncodings runs does not duplicate retries or tear down`, async () => {
        const { window, player, manager, reports, retries, stream, self } = setup(mediaType);
        const initial = player.play(stream);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, stream);
        reports.length = 0;

        let releaseStopEncodings;
        const apiClient = {
            stopActiveEncodings() {
                if (!releaseStopEncodings) {
                    return new Promise((resolve) => { releaseStopEncodings = resolve; });
                }
                return Promise.resolve();
            }
        };
        const retryableStream = { ...stream, mediaSource: { SupportsTranscoding: true } };
        player.streamInfo = retryableStream;
        const replacement = { ...retryableStream, url: 'https://example/new-bitrate.m3u8' };
        manager.changeStreamToUrl(apiClient, player, 'session-1', replacement);

        // Killing the old transcode can also cause an error on the old stream.
        window._nativeEmit('error', 'broken pipe');
        await flush();
        assert.equal(player.isChangingStream, true);
        assert.equal(self._currentPlayer, player);
        assert.equal(retries.length, 0);
        assert.deepEqual(reports, []);

        releaseStopEncodings();
        await flush();
        window._nativeEmit('playing');
        await flush();

        assert.equal(player.isChangingStream, false);
        assert.equal(player.currentSrc(), replacement.url);
        assert.equal(self._currentPlayer, player);
        assert.deepEqual(reports, ['progress']);
    });

    test(`an initial ${mediaType} load error with transcoding support initializes the manager and recovers`, async (t) => {
        t.mock.timers.enable({ apis: ['setTimeout'] });
        const { window, player, manager, reports, retries, stream, self, ui } = setup(mediaType);
        const direct = {
            ...stream,
            url: 'https://example/unsupported-direct',
            mediaSource: { SupportsTranscoding: true }
        };
        player.streamInfo = direct;
        // playbackManager.play shows the global spinner before calling player.play.
        ui.spinnerVisible = true;
        let playlistSet = false;
        // Mirrors playAfterBitrateDetect in jellyfin-web/src/components/playback/playbackmanager.js.
        player.play(direct).then(() => {
            ui.spinnerVisible = false;
            playlistSet = true;
            manager.onPlaybackStarted(player, {}, direct);
        }, (err) => {
            ui.spinnerVisible = false;
            playlistSet = true;
            manager.onPlaybackStarted(player, {}, direct);
            setTimeout(() => {
                manager.onPlaybackError.call(player, err, {
                    type: err?.name === 'NotSupportedError' ? 'MEDIA_NOT_SUPPORTED' : 'PLAYER_ERROR',
                    streamInfo: direct
                });
            }, 100);
        });
        await flush();

        window._nativeEmit('error', 'decode failed');
        await flush();
        t.mock.timers.tick(100);
        await flush();

        assert.equal(playlistSet, true, 'Initial transcode fallback never ran onPlaybackStartedFn');
        assert.equal(self._currentPlayer, player, 'Initial transcode fallback left _currentPlayer null');
        assert.equal(ui.spinnerVisible, false, 'Loading spinner stayed visible');
        assert.ok(reports.includes('reportPlaybackStart'), 'reportPlaybackStart was never sent');
        assert.equal(retries.length, 1);
        assert.equal(retries[0].params.EnableDirectPlay, false);

        const transcoded = { ...direct, url: 'https://example/transcoded.m3u8', playMethod: 'Transcode' };
        manager.changeStreamToUrl({}, player, null, transcoded);
        await flush();
        window._nativeEmit('playing');
        await flush();

        assert.equal(player.isChangingStream, false);
        assert.equal(player.currentSrc(), transcoded.url);
        assert.equal(player.streamInfo, transcoded);
        assert.equal(transcoded.started, true);
        assert.equal(self._currentPlayer, player);
    });
}

test('a fatal initial audio load error hides the global loading spinner', async () => {
    const { window, player, reports, stream, self, ui } = setup('audio');
    // playbackManager.play defaults fullscreen=true and shows loading even for audio.
    ui.spinnerVisible = true;
    player.play(stream);
    await flush();
    window._nativeEmit('error', 'decode failed');
    await flush();

    assert.equal(ui.spinnerVisible, false, 'Loading spinner stayed stuck after fatal audio error');
    assert.ok(reports.includes('reportPlaybackStopped'));
    assert.equal(self._currentPlayer, null);
});

test('a delayed canceled signal from the previous video stop cannot swallow the next video start', async () => {
    const { window, nativeCalls, player, manager, reports, stream, self } = setup('video');
    const episode1 = { ...stream, url: 'https://example/episode-1' };
    const first = player.play(episode1);
    await flush();
    const ep1LoadId = nativeCalls.findLast(([cmd]) => cmd === 'load').at(-1);
    window._nativeEmitForLoad(ep1LoadId, 'playing');
    await first;
    manager.onPlaybackStarted(player, {}, episode1);
    reports.length = 0;

    // Mirrors onPlaybackChanging(video, video, episode2): stop(false) sends
    // async playerStop to mpv, then play(episode2) loads the next episode.
    await player.stop(false);
    const episode2 = { ...stream, url: 'https://example/episode-2' };
    let started = false;
    player.play(episode2).then(() => {
        started = true;
        manager.onPlaybackStarted(player, {}, episode2);
    });
    await flush();
    const ep2LoadId = nativeCalls.findLast(([cmd]) => cmd === 'load').at(-1);

    // mpv's EndFile(Stop) from episode 1 arrives after episode 2 called load().
    window._nativeEmitForLoad(ep1LoadId, 'canceled');
    window._nativeEmitForLoad(ep2LoadId, 'playing');
    await flush();

    assert.equal(started, true, 'Episode 2 play() never resolved after delayed canceled from episode 1 stop');
    assert.ok(reports.includes('reportPlaybackStart'), 'reportPlaybackStart was never sent for episode 2');
    assert.equal(self._currentPlayer, player);
});

for (const signal of ['finished', 'error']) {
    test(`a stale ${signal} from the old video while the replacement dialog is opening does not wedge stream change`, async () => {
        const { window, document, nativeCalls, player, manager, reports, retries, stream, self } = setup('video');
        const retryable = { ...stream, mediaSource: { SupportsTranscoding: true } };
        const initial = player.play(retryable);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, retryable);
        reports.length = 0;

        const replacement = { ...retryable, url: 'https://example/new-bitrate.m3u8' };
        const callsBeforeChange = nativeCalls.length;
        manager.changeStreamToUrl({}, player, null, replacement);
        // Right now video.play(replacement) is awaiting createMediaElement()
        // in phase 'opening'; mpv has not been asked to load replacement yet.
        window._nativeEmit(signal, ...(signal === 'error' ? ['broken pipe'] : []));
        await flush();

        assert.ok(
            nativeCalls.slice(callsBeforeChange).some(([cmd, url]) => cmd === 'load' && url === replacement.url),
            `Replacement stream was never loaded after stale ${signal} during opening`
        );
        assert.notEqual(document.querySelector('.videoPlayerContainer'), null,
            `Video dialog was destroyed by stale ${signal} during opening`);

        window._nativeEmit('playing');
        await flush();

        assert.equal(player.isChangingStream, false, 'isChangingStream stayed stuck true');
        assert.equal(player.currentSrc(), replacement.url);
        assert.equal(self._currentPlayer, player);
        assert.equal(retries.length, 0);
        assert.deepEqual(reports, ['progress']);
    });
}

for (const mediaType of ['audio', 'video']) {
    test(`a ${mediaType} stream change that finishes before playing does not leave isChangingStream stuck true`, async () => {
        const { window, player, manager, reports, stream, self } = setup(mediaType);
        const initial = player.play(stream);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, stream);
        reports.length = 0;

        manager.changeStreamToUrl({}, player, null, { ...stream, url: 'https://example/empty.m3u8' });
        await flush();
        assert.equal(player.isChangingStream, true);

        window._nativeEmit('finished');
        await flush();

        assert.equal(player.isChangingStream, false, 'isChangingStream stayed stuck true after finished during loading');
        assert.equal(self._currentPlayer, null);
        assert.ok(reports.includes('reportPlaybackStopped'));
    });
}

test('navigating away during a pending initial-load transcoding retry stops the video', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, document, nativeCalls, player, manager, reports, stream, self } = setup('video');
    const direct = {
        ...stream,
        fullscreen: true,
        url: 'https://example/unsupported-direct',
        mediaSource: { SupportsTranscoding: true }
    };
    const transcoded = {
        ...direct,
        url: 'https://example/transcoded.m3u8',
        playMethod: 'Transcode'
    };
    player.streamInfo = direct;
    player.play(direct).then(() => {
        manager.onPlaybackStarted(player, {}, direct);
    }, (err) => {
        manager.onPlaybackStarted(player, {}, direct);
        setTimeout(() => {
            manager.onPlaybackError.call(player, err, {
                type: err?.name === 'NotSupportedError' ? 'MEDIA_NOT_SUPPORTED' : 'PLAYER_ERROR',
                streamInfo: direct
            });
            manager.changeStreamToUrl({}, player, null, transcoded);
        }, 100);
    });
    await flush();

    // Direct play fails; player is now in phase 'failed' waiting for the retry.
    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;
    const callsAfterError = nativeCalls.length;

    // User navigates back to the home page before the retry fires.
    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();
    t.mock.timers.tick(100);
    await flush();

    assert.equal(self._currentPlayer, null, 'Navigation did not release the player while transcode retry was pending');
    assert.equal(player.streamInfo, null);
    assert.ok(reports.includes('reportPlaybackStopped'));
    assert.equal(
        nativeCalls.slice(callsAfterError).some(([cmd, url]) => cmd === 'load' && url === transcoded.url),
        false
    );
});

for (const mediaType of ['audio', 'video']) {
    test(`an initial ${mediaType} load that finishes before playing retries with transcoding`, async (t) => {
        t.mock.timers.enable({ apis: ['setTimeout'] });
        const { window, player, manager, retries, stream, self, ui } = setup(mediaType);
        const direct = {
            ...stream,
            url: 'https://example/empty-direct',
            mediaSource: { SupportsTranscoding: true }
        };
        player.streamInfo = direct;
        ui.spinnerVisible = true;
        player.play(direct).then(() => {
            ui.spinnerVisible = false;
            manager.onPlaybackStarted(player, {}, direct);
        }, (err) => {
            ui.spinnerVisible = false;
            manager.onPlaybackStarted(player, {}, direct);
            setTimeout(() => {
                manager.onPlaybackError.call(player, err, {
                    type: err?.name === 'NotSupportedError' ? 'MEDIA_NOT_SUPPORTED' : 'PLAYER_ERROR',
                    streamInfo: direct
                });
            }, 100);
        });
        await flush();

        window._nativeEmit('finished');
        await flush();
        t.mock.timers.tick(100);
        await flush();

        assert.equal(retries.length, 1, 'Initial load finishing before playing did not trigger transcode retry');
        assert.equal(self._currentPlayer, player);
        assert.equal(ui.spinnerVisible, false);
    });

    test(`a fatal initial ${mediaType} load that finishes before playing reports an error instead of cleanly stopping`, async () => {
        const { window, player, stream } = setup(mediaType);
        const emitted = [];
        player.events = { trigger(_p, name) { emitted.push(name); } };
        player.play({ ...stream, mediaSource: { SupportsTranscoding: false } });
        await flush();

        window._nativeEmit('finished');
        await flush();

        assert.deepEqual(
            emitted,
            ['error'],
            'Initial load finishing before playing triggered clean stopped instead of error'
        );
    });
}

test('navigating away during jellyfin-web 100ms initial-load retry timer does not crash changeStream or start transcoded playback', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, document, nativeCalls, player, manager, reports, stream, self } = setup('video');
    const direct = {
        ...stream,
        fullscreen: true,
        url: 'https://example/unsupported-direct',
        liveStreamId: null,
        mediaSource: { SupportsTranscoding: true }
    };
    const transcoded = {
        ...direct,
        url: 'https://example/transcoded.m3u8',
        playMethod: 'Transcode'
    };

    // Mirrors real jellyfin-web playbackmanager.js:2851-2860 + 3541-3579 + 1705
    // (no `if (!player.streamInfo) return;` guard in the 100ms timeout, and
    // changeStream reads `player.streamInfo.liveStreamId`).
    player.streamInfo = direct;
    player.play(direct).then(() => {
        manager.onPlaybackStarted(player, {}, direct);
    }, (err) => {
        manager.onPlaybackStarted(player, {}, direct);
        setTimeout(() => {
            const liveStreamId = player.streamInfo.liveStreamId;
            void liveStreamId;
            manager.changeStreamToUrl({}, player, null, transcoded);
        }, 100);
    });
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;
    const callsAfterError = nativeCalls.length;

    // User navigates away during the 100ms window before changeStream runs.
    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

    // Must not throw TypeError on `player.streamInfo.liveStreamId` when the timer fires.
    t.mock.timers.tick(100);
    await flush();

    assert.equal(self._currentPlayer, null, 'Player must be released after navigating away');
    assert.equal(player.isChangingStream, false, 'isChangingStream must not stay stuck true');
    assert.equal(player.streamInfo, null);
    assert.equal(document.querySelector('.videoPlayerContainer'), null);
    assert.ok(reports.includes('reportPlaybackStopped'));
    assert.equal(
        nativeCalls.slice(callsAfterError).some(([cmd, url]) => cmd === 'load' && url === transcoded.url),
        false,
        'Transcoded retry must not load in mpv after navigating away'
    );
});

test('navigating away while a transcode retry getPlaybackInfo request is in flight does not start transcoded playback', async () => {
    const { window, document, nativeCalls, player, manager, reports, stream, self } = setup('video');
    const direct = {
        ...stream,
        fullscreen: true,
        url: 'https://example/unsupported-direct',
        mediaSource: { SupportsTranscoding: true }
    };
    const transcoded = {
        ...direct,
        url: 'https://example/transcoded.m3u8',
        playMethod: 'Transcode'
    };

    let resolvePlaybackInfo;
    const getPlaybackInfo = new Promise((resolve) => { resolvePlaybackInfo = resolve; });

    player.streamInfo = direct;
    player.play(direct).then(() => {
        manager.onPlaybackStarted(player, {}, direct);
    }, () => {
        manager.onPlaybackStarted(player, {}, direct);
        // onPlaybackError already started changeStream and is awaiting getPlaybackInfo.
        getPlaybackInfo.then(() => {
            manager.changeStreamToUrl({}, player, null, transcoded);
        });
    });
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;
    const callsAfterError = nativeCalls.length;

    // User navigates away while getPlaybackInfo is still in flight.
    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

    // Server now responds and changeStreamToUrl calls player.play(transcoded).
    resolvePlaybackInfo();
    await flush();

    assert.equal(self._currentPlayer, null, 'Player must remain released after getPlaybackInfo resolves');
    assert.equal(player.isChangingStream, false, 'isChangingStream must not stay stuck true');
    assert.equal(document.querySelector('.videoPlayerContainer'), null);
    assert.equal(
        nativeCalls.slice(callsAfterError).some(([cmd, url]) => cmd === 'load' && url === transcoded.url),
        false,
        'Transcoded retry started playing on the page the user navigated to'
    );
});

test('navigating away during the retry timer stops playback even if getPlaybackInfo fails or returns ErrorCode', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, document, player, manager, reports, stream, self } = setup('video');
    const direct = {
        ...stream,
        fullscreen: true,
        url: 'https://example/unsupported-direct',
        liveStreamId: null,
        mediaSource: { SupportsTranscoding: true }
    };

    let getPlaybackInfoCalled = false;
    // Mirrors jellyfin-web playbackmanager.js:1719-1780: changeStream reads
    // player.streamInfo.liveStreamId, then awaits player.getDeviceProfile(item, { isRetry: true })
    // before calling getPlaybackInfo (which has no .catch() and does not call
    // changeStreamToUrl when validatePlaybackInfoResult returns false).
    player.streamInfo = direct;
    player.play(direct).then(() => {
        manager.onPlaybackStarted(player, {}, direct);
    }, () => {
        manager.onPlaybackStarted(player, {}, direct);
        setTimeout(() => {
            const liveStreamId = player.streamInfo.liveStreamId;
            void liveStreamId;
            player.getDeviceProfile(direct.item, { isRetry: true }).then(() => {
                getPlaybackInfoCalled = true;
                // Simulate validatePlaybackInfoResult returning false / rejected getPlaybackInfo:
                // changeStreamToUrl is never called.
            });
        }, 100);
    });
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;

    // User navigates away during the 100ms timer before changeStream runs.
    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

    t.mock.timers.tick(100);
    await flush();

    assert.equal(getPlaybackInfoCalled, false, 'Aborted retry should stop before requesting getPlaybackInfo');
    assert.equal(self._currentPlayer, null, 'Player must be released when aborted retry never reaches play()');
    assert.equal(player.streamInfo, null);
    assert.ok(reports.includes('reportPlaybackStopped'));
});

for (const mediaType of ['audio', 'video']) {
    test(`an initial ${mediaType} load error with both stream-copy fallbacks already disabled does not report playback started`, async (t) => {
        t.mock.timers.enable({ apis: ['setTimeout'] });
        const { window, player, manager, reports, stream, self } = setup(mediaType);
        const exhausted = {
            ...stream,
            url: 'https://example/master.m3u8?allowVideoStreamCopy=false&allowAudioStreamCopy=false',
            mediaSource: { SupportsTranscoding: true }
        };
        player.streamInfo = exhausted;
        player.play(exhausted).then(() => {
            manager.onPlaybackStarted(player, {}, exhausted);
        }, (err) => {
            manager.onPlaybackStarted(player, {}, exhausted);
            setTimeout(() => {
                manager.onPlaybackError.call(player, err, {
                    type: err?.name === 'NotSupportedError' ? 'MEDIA_NOT_SUPPORTED' : 'PLAYER_ERROR',
                    streamInfo: exhausted
                });
            }, 100);
        });
        await flush();

        window._nativeEmit('error', 'decode failed');
        await flush();

        assert.ok(reports.includes('reportPlaybackStopped'), 'Exhausted initial load error must stop immediately');
        assert.equal(
            reports.includes('reportPlaybackStart'),
            false,
            'Exhausted initial load error must not report playback started before teardown'
        );
        assert.equal(self._currentPlayer, null);
    });
}
