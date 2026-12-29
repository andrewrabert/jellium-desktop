(function() {
    class mpvAudioPlayer extends window.MpvPlayerBase {
        constructor(args) {
            super(args);

            this.id = 'mpvaudioplayer';
            this.logTag = 'Audio';
            this.name = 'MPV Audio Player';
            this.syncPlayWrapAs = 'htmlaudioplayer';
            this.useServerPlaybackInfoForAudio = true;

            this.handlers.onPlaying = () => {
                const playback = this._playback;
                if (playback.phase !== 'loading' && playback.phase !== 'playing') return;
                if (playback.phase === 'loading') {
                    this._enter({ phase: 'playing', options: playback.options });
                    const volume = this.getSavedVolume() * 100;
                    this.setVolume(volume, volume !== this._volume);
                }
                this.setPlaybackRate(this.getPlaybackRate());
                this._emitPlaying();
            };

            this.handlers.onTimeUpdate = (time) => {
                if (this._playback.phase !== 'fadingOut') {
                    this._seeking = false;
                    this._currentTime = time;
                    this.events.trigger(this, 'timeupdate');
                }
            };

        }

        play(options) {
            this._currentTime = null;
            this._duration = undefined;
            this.connectSignals();
            return this.setCurrentSrc(options);
        }

        get mediaType() { return 'music'; }

        stop(destroyPlayer) {
            if (destroyPlayer) this.isChangingStream = false;
            const playback = this._playback;
            if (playback.phase === 'idle') {
                // Nothing of this player is in mpv, so a teardown only stops
                // listening: a stop sent now would hit whatever else plays.
                if (destroyPlayer) {
                    this.disconnectSignals();
                    this._duration = undefined;
                }
                return Promise.resolve();
            }
            if (playback.phase === 'stopping') {
                if (destroyPlayer) this.destroy();
                return Promise.resolve();
            }
            // Already fading out towards a teardown: it is the same stop.
            if (playback.phase === 'fadingOut' && destroyPlayer) return playback.faded;

            if (playback.phase === 'failed') {
                this.onEndedInternal(destroyPlayer);
                return Promise.resolve();
            }
            if (playback.phase === 'loading') {
                if (!destroyPlayer) window.api.player.stop();
                this.onEndedInternal(destroyPlayer);
                return Promise.resolve();
            }

            if (!destroyPlayer) {
                this.pause();
                this.onEndedInternal();
                return Promise.resolve();
            }
            return this._fadeOut(playback.options);
        }

        // Lowers the volume step by step, then ends the music. The fade owes a
        // teardown, which follows however the music ends. Leaving the fade,
        // finished or not, gives mpv back the volume it had and settles the
        // stop that started it.
        _fadeOut(options) {
            const originalVolume = this._volume;
            let timer = null;
            let settle;
            const faded = new Promise((resolve) => { settle = resolve; });

            const lower = (volume) => {
                const lowered = Math.max(0, volume - 15);
                this.setVolume(lowered, false);
                if (lowered > 0) {
                    timer = setTimeout(() => lower(lowered), 100);
                    return;
                }
                this.pause();
                this.onEndedInternal();
            };

            this._enter({
                phase: 'fadingOut',
                options,
                faded,
                teardown: true,
                leave: () => {
                    clearTimeout(timer);
                    this.setVolume(originalVolume, false);
                    settle();
                }
            });
            lower(originalVolume);
            return faded;
        }

        destroy() {
            window.api.player.stop();
            this.disconnectSignals();
            this._duration = undefined;
            this._enter({ phase: 'idle' });
        }

        canPlayMediaType(mediaType) {
            return (mediaType || '').toLowerCase() === 'audio';
        }

        supports(feature) {
            return ['PlaybackRate'].includes(feature);
        }
    }

    window._mpvAudioPlayer = mpvAudioPlayer;
    console.debug('[Media] mpvAudioPlayer plugin installed');
})();
