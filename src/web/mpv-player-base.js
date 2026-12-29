(function() {
    class MpvPlayerBase {
        constructor({ events, appHost, appSettings, loading }) {
            this.events = events;
            this.appHost = appHost;
            this.appSettings = appSettings;
            this.loading = loading;
            this.type = 'mediaplayer';

            this._duration = undefined;
            this._currentTime = null;
            this._paused = false;
            this._volume = 100;
            this._playRate = 1;
            this._muted = false;
            this._hasConnection = false;
            this._seeking = false;

            // What the player is doing: exactly one phase, holding only what
            // that phase needs. `options` are the play options of the media.
            //   { phase: 'idle' }
            //   { phase: 'opening', options }    video dialog opening; mpv not asked yet
            //   { phase: 'loading', options, reject }    mpv asked to load; not playing yet
            //   { phase: 'playing', options }
            //   { phase: 'failed', options }     media failed; manager may retry or stop
            //   { phase: 'aborted', options }    user navigated away during a pending retry
            //   { phase: 'fadingOut', options, faded, leave, teardown }    stopped music fading out
            //   { phase: 'stopping', options, teardown }    reporting 'stopped'; src still readable
            // A phase that holds something to release carries `leave`. A phase
            // whose end tears the player down carries `teardown`, so however it
            // ends, the teardown follows.
            this._playback = { phase: 'idle' };

            this.handlers = {
                onPlaying: null,
                onTimeUpdate: null,
                onSeeking: () => { this._seeking = true; },
                onEnded: () => {
                    const { phase } = this._playback;
                    if (phase === 'opening' || phase === 'failed' || phase === 'aborted') return;
                    if (phase === 'loading') {
                        this.handlers.onError(new Error('stream ended before playback started'));
                        return;
                    }
                    this.onEndedInternal();
                },
                onPause: () => {
                    if (this._playback.phase === 'opening') return;
                    this._paused = true;
                    this.events.trigger(this, 'pause');
                },
                onDuration: (duration) => { this._duration = duration; },
                onError: (error) => {
                    const { phase } = this._playback;
                    if (phase === 'idle' || phase === 'opening' || phase === 'failed' || phase === 'aborted') return;
                    console.error(`[Media] [${this.logTag}] media error:`, error);
                    this._reportError(error);
                }
            };

            this.setVolume(this.getSavedVolume() * 100, false);
        }

        // Signal management
        connectSignals() {
            if (this._hasConnection) return;
            this._hasConnection = true;
            const p = window.api.player;
            p.playing.connect(this.handlers.onPlaying);
            p.positionUpdate.connect(this.handlers.onTimeUpdate);
            p.seeking.connect(this.handlers.onSeeking);
            p.finished.connect(this.handlers.onEnded);
            p.updateDuration.connect(this.handlers.onDuration);
            p.error.connect(this.handlers.onError);
            p.paused.connect(this.handlers.onPause);
        }

        disconnectSignals() {
            if (!this._hasConnection) return;
            this._hasConnection = false;
            const p = window.api.player;
            p.playing.disconnect(this.handlers.onPlaying);
            p.positionUpdate.disconnect(this.handlers.onTimeUpdate);
            p.seeking.disconnect(this.handlers.onSeeking);
            p.finished.disconnect(this.handlers.onEnded);
            p.updateDuration.disconnect(this.handlers.onDuration);
            p.error.disconnect(this.handlers.onError);
            p.paused.disconnect(this.handlers.onPause);
        }

        // The only way the playback changes phase: the phase left behind
        // releases what it held, so nothing of it outlives it.
        _enter(playback) {
            const left = this._playback;
            this._playback = playback;
            if (left.leave) left.leave();
        }

        onEndedInternal(teardown = false) {
            const { phase, options, teardown: owed } = this._playback;
            if (phase === 'idle' || phase === 'stopping') return;
            if (phase === 'opening' || phase === 'loading') this.loading?.hide();
            const stopping = { phase: 'stopping', options, teardown: owed || teardown };
            this._enter(stopping);
            this.events.trigger(this, 'stopped', [{ src: this.currentSrc() }]);
            if (this._playback === stopping) this._finish(stopping);
            if (this._playback.phase === 'idle') this._currentTime = null;
        }

        // Mirrors jellyfin-web's enablePlaybackRetryWithTranscoding check so
        // an initial load whose stream-copy fallbacks are already exhausted is
        // treated as fatal instead of triggering a bogus reportPlaybackStart.
        _canRetryWithTranscoding(options) {
            if (!options?.mediaSource?.SupportsTranscoding) return false;
            const url = (options.url || '').toLowerCase();
            return !url.includes('allowvideostreamcopy=false')
                || !url.includes('allowaudiostreamcopy=false');
        }

        // Media that failed is over in mpv, unless whoever heard the error
        // already tore the player down or started something else. When the
        // manager keeps the player active (e.g. a pending transcoding retry),
        // stay in `failed` so a subsequent stop() still reports 'stopped'.
        _reportError(error) {
            const failed = this._playback;
            if (failed.phase === 'idle' || failed.phase === 'opening' || failed.phase === 'failed' || failed.phase === 'aborted') return;
            // Killing the previous transcode during stopActiveEncodings can
            // fail the old stream while changeStreamToUrl is still pending.
            if (this.isChangingStream && failed.phase === 'playing') {
                this._finish(failed);
                return;
            }
            this.loading?.hide();
            // Rejecting play() lets jellyfin-web clear isChangingStream in
            // setSrcIntoPlayer and initialize _currentPlayer/playlist before a
            // transcoding fallback in playAfterBitrateDetect. Fatal initial
            // loads stay unsettled and report via the error event instead so
            // jellyfin-web does not report a start after teardown.
            if (failed.phase === 'loading' && failed.reject
                && (this.isChangingStream || this._canRetryWithTranscoding(failed.options))) {
                this._enter({ phase: 'failed', options: failed.options });
                failed.reject(error);
                return;
            }
            this.events.trigger(this, 'error', [{ type: 'mediadecodeerror' }]);
            if (this._playback === failed) {
                if (failed.teardown) this.destroy();
                else this._enter({ phase: 'failed', options: failed.options });
            }
        }

        // The media of `playback` is over: the player is idle, torn down
        // first when that phase owed a teardown.
        _finish(playback) {
            if (playback.teardown) this.destroy();
            else this._enter({ phase: 'idle' });
        }

        currentSrc() { return this._playback.options?.url ?? null; }

        getDeviceProfile(item, options) {
            return this.appHost?.getDeviceProfile
                ? this.appHost.getDeviceProfile(item, options)
                : Promise.resolve({});
        }

        // Subclasses set this; used as the metadata.type passed to the native loader.
        get mediaType() { return null; }

        // Subclasses override to compute video/audio/subtitle track params from
        // the media source. Default (audio): single baked-in audio track, no
        // video, no subs. Video must stay disabled for audio playback — mp3s
        // with embedded cover art expose an mjpeg "Image" stream that mpv
        // would otherwise treat as a sparse video and end the file early
        // (player/video.c last-frame draining), causing every track to skip
        // after a fraction of a second.
        _resolveTracks(/* options */) {
            return {
                videoParam: MpvPlayerBase.TRACK_DISABLE,
                audioParam: 1,
                subParam: MpvPlayerBase.TRACK_DISABLE,
                externalAudioUrl: null,
                externalSubUrl: null
            };
        }

        // Subclass hook for any pre-load native calls (e.g. setAspectMode for video).
        _beforeLoad(/* options */) {}

        setCurrentSrc(options) {
            return new Promise((resolve, reject) => {
                const val = options.url;
                this._enter({ phase: 'loading', options, reject });
                console.debug(`[Media] [${this.logTag}] Playing:`, val);

                const ms = Math.round((options.playerStartPositionTicks || 0) / 10000);
                this._currentTime = ms;

                const { videoParam, audioParam, subParam, externalAudioUrl, externalSubUrl } = this._resolveTracks(options);
                this._beforeLoad(options);
                window.api.player.load(val,
                    {
                        startMilliseconds: ms,
                        autoplay: true,
                        isInfiniteStream: !!options.mediaSource?.IsInfiniteStream
                    },
                    { type: this.mediaType, metadata: options.item },
                    videoParam,
                    audioParam,
                    subParam,
                    externalAudioUrl,
                    externalSubUrl,
                    () => {
                        if (this._playback.phase === 'playing' && this._playback.options === options) resolve();
                    });
            });
        }

        // Shared tail of onPlaying: clear paused flag (firing unpause if needed) and emit playing.
        _emitPlaying() {
            if (this._paused) {
                this._paused = false;
                this.events.trigger(this, 'unpause');
            }
            this.events.trigger(this, 'playing');
            console.debug(`[Media] [${this.logTag}] playing event triggered`);
        }

        // Playback control
        pause() { window.api.player.pause(); }
        resume() { this._paused = false; window.api.player.play(); }
        unpause() { window.api.player.play(); }
        paused() { return this._paused; }

        // Time
        currentTime(val) {
            if (val != null) {
                this._currentTime = val;
                window.api.player.seekTo(val);
                return;
            }
            return this._currentTime;
        }

        currentTimeAsync() {
            return new Promise(resolve => window.api.player.getPosition(resolve));
        }

        duration() { return this._duration || null; }
        seekable() { return Boolean(this._duration); }
        getBufferedRanges() { return window._bufferedRanges || []; }

        // Playback rate
        setPlaybackRate(value) {
            this._playRate = value;
            window.api.player.setPlaybackRate(value * 1000);
        }

        getPlaybackRate() { return this._playRate || 1; }

        getSupportedPlaybackRates() {
            return [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 3.5, 4.0].map(id => ({ name: id + 'x', id }));
        }

        saveVolume(value) {
            if (value) this.appSettings.set('volume', value);
        }

        getSavedVolume() {
            return this.appSettings.get('volume') || 1;
        }

        // Volume
        setVolume(val, save = true) {
            val = Number(val);
            if (!isNaN(val)) {
                this._volume = val;
                if (save) {
                    this.appSettings.set('volume', (val || 100) / 100);
                    this.events.trigger(this, 'volumechange');
                }
                window.api.player.setVolume(val);
            }
        }

        // The server only accepts a whole number, and 0.56 * 100 is 56.00000000000001.
        getVolume() { return Math.round(this._volume); }
        volumeUp() { this.setVolume(Math.min(this._volume + 2, 100)); }
        volumeDown() { this.setVolume(Math.max(this._volume - 2, 0)); }

        setMute(mute, triggerEvent = true) {
            this._muted = mute;
            window.api.player.setMuted(mute);
            if (triggerEvent) this.events.trigger(this, 'volumechange');
        }

        isMuted() { return this._muted; }
    }

    // mpv track selection (1-based track indices)
    MpvPlayerBase.TRACK_DISABLE = 0;  // disable track (sid=0, aid=0)

    window.MpvPlayerBase = MpvPlayerBase;
})();
