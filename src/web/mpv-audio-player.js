(function() {
    class mpvAudioPlayer extends window.MpvPlayerBase {
        constructor(args) {
            super(args);

            this.id = 'mpvaudioplayer';
            this.logTag = 'Audio';
            this.name = 'MPV Audio Player';
            this.syncPlayWrapAs = 'htmlaudioplayer';
            this.useServerPlaybackInfoForAudio = true;

            this._fade = null;

            this.handlers.onPlaying = () => {
                if (this._fade || !this._hasMpvPlayback()) return;
                if (this._media.state === 'loading') {
                    this._media = { state: 'playing', options: this._media.options };
                    const volume = this.getSavedVolume() * 100;
                    this.setVolume(volume, volume !== this._volume);
                }
                this.setPlaybackRate(this.getPlaybackRate());
                this._emitPlaying();
            };

            this.handlers.onTimeUpdate = (time) => {
                if (this._fade) return;
                this._seeking = false;
                this._currentTime = time;
                this.events.trigger(this, 'timeupdate');
            };

            const baseOnEnded = this.handlers.onEnded;
            this.handlers.onEnded = () => {
                if (this._cancelFade()) {
                    this.onEndedInternal(true);
                    return;
                }
                baseOnEnded();
            };

            const baseOnError = this.handlers.onError;
            this.handlers.onError = (error) => {
                const wasFading = this._cancelFade();
                baseOnError(error);
                if (wasFading && this._media?.state === 'failed') this.destroy();
            };
        }

        play(options) {
            this._cancelFade();
            this._currentTime = null;
            this._duration = undefined;
            this.connectSignals();
            return this.setCurrentSrc(options);
        }

        get mediaType() { return 'music'; }

        _stopActive(media, destroyPlayer) {
            if (this._fade && destroyPlayer) return this._fade.promise;
            this._cancelFade();

            if (media.state === 'loading') {
                if (!destroyPlayer) window.api.player.stop();
                this.onEndedInternal(destroyPlayer);
                return Promise.resolve();
            }

            if (!destroyPlayer) {
                this.pause();
                this.onEndedInternal(false);
                return Promise.resolve();
            }
            return this._startFade();
        }

        _startFade() {
            const originalVolume = this._volume;
            let timer = null;
            let settle;
            const promise = new Promise((resolve) => { settle = resolve; });
            const finish = () => {
                clearTimeout(timer);
                this._fade = null;
                this.setVolume(originalVolume, false);
                settle();
            };
            this._fade = { promise, cancel: finish };

            const lower = (volume) => {
                const lowered = Math.max(0, volume - 15);
                this.setVolume(lowered, false);
                if (lowered > 0) {
                    timer = setTimeout(() => lower(lowered), 100);
                    return;
                }
                finish();
                this.pause();
                this.onEndedInternal(true);
            };
            lower(originalVolume);
            return promise;
        }

        _cancelFade() {
            if (!this._fade) return false;
            this._fade.cancel();
            return true;
        }

        destroy() {
            this._cancelFade();
            if (this._media) window.api.player.stop();
            this.disconnectSignals();
            this._duration = undefined;
            this._media = null;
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
