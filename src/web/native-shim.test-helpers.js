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

module.exports = { loadEnv, loadMedia };
