// Unit tests for the volume of the mpv players. Run with:
//
//     node --test src/web/mpv-player-base.test.js
//
// (or `just test-js`).
const test = require('node:test');
const assert = require('node:assert');

global.console.debug = () => {};
const signal = { connect() {}, disconnect() {} };
global.window = {
    api: {
        player: {
            setVolume() {},
            setPlaybackRate() {},
            load() {},
            playing: signal,
            positionUpdate: signal,
            seeking: signal,
            finished: signal,
            updateDuration: signal,
            error: signal,
            paused: signal
        }
    }
};
require('./mpv-player-base.js');
require('./mpv-audio-player.js');

// A player as it is after a restart, with `volume` saved by the last run.
// jellyfin-web's appSettings returns strings.
function restart(Player, volume) {
    const calls = [];
    const player = new Player({
        events: { trigger: (_, name) => calls.push(name) },
        appSettings: {
            get: () => String(volume / 100),
            set: () => calls.push('save')
        }
    });
    return { player, calls };
}

test('the volume is a whole number after a restart', () => {
    for (let volume = 1; volume <= 100; volume++) {
        const { player } = restart(window.MpvPlayerBase, volume);
        assert.strictEqual(player.getVolume(), volume);
    }
});

test('a fraction set by a remote control is reported as a whole number', () => {
    const { player } = restart(window.MpvPlayerBase, 100);
    player.setVolume('55.5');
    assert.strictEqual(player.getVolume(), 56);
});

test('starting audio at the saved volume does not save it again', () => {
    for (let volume = 1; volume <= 100; volume++) {
        const { player, calls } = restart(window._mpvAudioPlayer, volume);
        player.play({ url: 'https://example/song', mediaSource: {} });
        player.handlers.onPlaying();
        assert.deepStrictEqual(calls, ['playing']);
        assert.strictEqual(player.getVolume(), volume);
    }
});
