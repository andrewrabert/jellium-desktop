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
        ui.spinnerVisible = true;
        let playlistSet = false;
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
    ui.spinnerVisible = true;
    player.play(stream);
    await flush();
    window._nativeEmit('error', 'decode failed');
    await flush();

    assert.equal(ui.spinnerVisible, false, 'Loading spinner stayed stuck after fatal audio error');
    assert.ok(reports.includes('reportPlaybackStopped'));
    assert.equal(self._currentPlayer, null);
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

    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;
    const callsAfterError = nativeCalls.length;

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

    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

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
        getPlaybackInfo.then(() => {
            manager.changeStreamToUrl({}, player, null, transcoded);
        });
    });
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;
    const callsAfterError = nativeCalls.length;

    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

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
            });
        }, 100);
    });
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();
    reports.length = 0;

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

function setupBothPlayers() {
    const env = loadEnv({ withPlayers: true });
    const reports = [];
    const retries = [];
    const { self, manager } = makePlaybackManager(reports, retries);

    function makePlayer(Player) {
        const player = new Player({
            events: {
                trigger(p, name, args) {
                    if (name === 'error') manager.onPlaybackError.call(p, {}, args[0]);
                    if (name === 'stopped' && p._stoppedBound !== false) {
                        manager.onPlaybackStopped.call(p, {});
                    }
                }
            },
            appSettings: { get: () => '1', set() {}, aspectRatio: () => 'auto' },
            loading: { show() {}, hide() {} },
            appRouter: { showVideoOsd() {} },
            globalize: { translate: (key) => key },
            dashboard: { default: { setBackdropTransparency() {} } },
            playbackManager: {
                stop(p) {
                    self._playNextAfterEnded = false;
                    return p.stop(true);
                }
            }
        });
        player._stoppedBound = true;
        player.isChangingStream = false;
        return player;
    }

    // Mirrors jellyfin-web's onPlaybackChanging: unbinds 'stopped', stops the
    // active player, clears its streamInfo, and leaves self._currentPlayer set
    // until onPlaybackStarted runs for the new player.
    function onPlaybackChanging(activePlayer, newPlayer) {
        const serverId = activePlayer.streamInfo.item.ServerId;
        void serverId;
        activePlayer._stoppedBound = false;
        const promise = activePlayer === newPlayer
            ? activePlayer.stop(false)
            : activePlayer.stop(true);
        return promise.then(() => {
            activePlayer.streamInfo = null;
            activePlayer._stoppedBound = true;
            reports.push('reportPlaybackStopped');
        });
    }

    const audio = makePlayer(env.window._mpvAudioPlayer);
    const video = makePlayer(env.window._mpvVideoPlayer);
    return { ...env, audio, video, manager: { ...manager, onPlaybackChanging }, reports, retries, self };
}

test('a fatal initial video error after switching from audio does not leave _currentPlayer pointing at the cleared audio player', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, audio, video, manager, self } = setupBothPlayers();
    const song = {
        url: 'https://example/song',
        item: { ServerId: 'server' },
        mediaSource: { SupportsTranscoding: false }
    };
    const movie = {
        url: 'https://example/broken-movie',
        item: { ServerId: 'server' },
        mediaSource: { SupportsTranscoding: false, MediaStreams: [] },
        fullscreen: true
    };

    const audioStart = audio.play(song);
    window._nativeEmit('playing');
    await audioStart;
    manager.onPlaybackStarted(audio, {}, song);

    const changing = manager.onPlaybackChanging(audio, video);
    for (let step = 0; step < 10; step++) {
        t.mock.timers.tick(100);
        await flush();
    }
    await changing;

    video.streamInfo = movie;
    video.play(movie).then(() => manager.onPlaybackStarted(video, {}, movie));
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();

    assert.equal(
        self._currentPlayer,
        null,
        'Failed video left _currentPlayer on the destroyed audio player whose streamInfo is null'
    );
});

test('navigating away while a video started from audio playback is opening does not leave _currentPlayer pointing at the cleared audio player', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, document, audio, video, manager, self } = setupBothPlayers();
    const song = {
        url: 'https://example/song',
        item: { ServerId: 'server' },
        mediaSource: { SupportsTranscoding: false }
    };
    const movie = {
        url: 'https://example/movie',
        item: { ServerId: 'server' },
        mediaSource: { SupportsTranscoding: false, MediaStreams: [] },
        fullscreen: true
    };

    const audioStart = audio.play(song);
    window._nativeEmit('playing');
    await audioStart;
    manager.onPlaybackStarted(audio, {}, song);

    const changing = manager.onPlaybackChanging(audio, video);
    for (let step = 0; step < 10; step++) {
        t.mock.timers.tick(100);
        await flush();
    }
    await changing;

    video.streamInfo = movie;
    video.play(movie).then(() => manager.onPlaybackStarted(video, {}, movie));
    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

    assert.equal(
        self._currentPlayer,
        null,
        'Navigating away during video opening left _currentPlayer on the destroyed audio player whose streamInfo is null'
    );
});

test('navigating away while a transcode retry getPlaybackInfo is in flight still stops playback if getPlaybackInfo returns ErrorCode', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const { window, document, player, manager, reports, stream, self } = setup('video');
    const direct = {
        ...stream,
        fullscreen: true,
        url: 'https://example/unsupported-direct',
        liveStreamId: null,
        mediaSource: { SupportsTranscoding: true }
    };

    let resolvePlaybackInfo;
    const getPlaybackInfo = new Promise((resolve) => { resolvePlaybackInfo = resolve; });

    player.streamInfo = direct;
    player.play(direct).then(() => {
        manager.onPlaybackStarted(player, {}, direct);
    }, () => {
        manager.onPlaybackStarted(player, {}, direct);
        setTimeout(() => {
            player.getDeviceProfile(direct.item, { isRetry: true }).then(() => {
                // Mirrors jellyfin-web changeStream(): when getPlaybackInfo returns
                // ErrorCode, validatePlaybackInfoResult returns false and neither
                // changeStreamToUrl nor player.play() is called.
                getPlaybackInfo.then((result) => {
                    if (!result.ErrorCode) {
                        manager.changeStreamToUrl({}, player, null, direct);
                    }
                });
            });
        }, 100);
    });
    await flush();

    window._nativeEmit('error', 'decode failed');
    await flush();
    t.mock.timers.tick(100);
    await flush();
    reports.length = 0;

    // User navigates away after getDeviceProfile already resolved, while getPlaybackInfo is in flight.
    document.dispatchEvent({ type: 'viewshow', target: { id: 'homePage' } });
    await flush();

    resolvePlaybackInfo({ ErrorCode: 'NoCompatibleStream' });
    await flush();

    assert.equal(self._currentPlayer, null, 'Player remained active after aborted retry getPlaybackInfo returned ErrorCode');
    assert.equal(player.streamInfo, null);
    assert.ok(reports.includes('reportPlaybackStopped'));
});

for (const mediaType of ['audio', 'video']) {
    test(`an initial ${mediaType} load error with an empty URL does not report playback started even when SupportsTranscoding is true`, async (t) => {
        t.mock.timers.enable({ apis: ['setTimeout'] });
        const { window, player, manager, reports, stream, self } = setup(mediaType);
        const emptyUrl = {
            ...stream,
            url: '',
            mediaSource: { SupportsTranscoding: true }
        };
        player.streamInfo = emptyUrl;
        player.play(emptyUrl).then(() => {
            manager.onPlaybackStarted(player, {}, emptyUrl);
        }, (err) => {
            manager.onPlaybackStarted(player, {}, emptyUrl);
            setTimeout(() => {
                manager.onPlaybackError.call(player, err, {
                    type: err?.name === 'NotSupportedError' ? 'MEDIA_NOT_SUPPORTED' : 'PLAYER_ERROR',
                    streamInfo: emptyUrl
                });
            }, 100);
        });
        await flush();

        window._nativeEmit('error', 'decode failed');
        await flush();

        assert.ok(reports.includes('reportPlaybackStopped'), 'Empty-URL initial load error must stop immediately');
        assert.equal(
            reports.includes('reportPlaybackStart'),
            false,
            'Empty-URL initial load error must not report playback started because jellyfin-web will not retry without a URL'
        );
        assert.equal(self._currentPlayer, null);
    });

    test(`stopping ${mediaType} during stopActiveEncodings after an old-stream error reports stopped and releases the active player`, async () => {
        const { window, player, manager, reports, stream, self } = setup(mediaType);
        const initial = player.play(stream);
        await flush();
        window._nativeEmit('playing');
        await initial;
        manager.onPlaybackStarted(player, {}, stream);
        reports.length = 0;

        const apiClient = {
            stopActiveEncodings() {
                return new Promise(() => {});
            }
        };
        const replacement = { ...stream, url: 'https://example/new-bitrate.m3u8' };
        manager.changeStreamToUrl(apiClient, player, 'session-1', replacement);

        window._nativeEmit('error', 'broken pipe');
        await flush();

        self._playNextAfterEnded = false;
        await player.stop(true);

        assert.equal(player.isChangingStream, false);
        assert.equal(self._currentPlayer, null, 'Stop left the player active after old-stream error cleared _media during stopActiveEncodings');
        assert.equal(player.streamInfo, null);
        assert.deepEqual(reports, ['timer-stop', 'reportPlaybackStopped']);
    });
}
