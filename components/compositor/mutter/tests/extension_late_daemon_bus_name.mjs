// extension.js 的 daemon 名晚到行为：扩展先装载，daemon 后申请
// org.agentshell.Daemon 时，方法调用在 appeared 回调落地前必须拒绝，
// 落地后必须放行；其它 sender 始终拒绝。
//
// 直接在 GNOME Shell 外执行 extension.js 需要 gi:// 绑定。本夹具把四个
// import 指到最小模块替身，其余源码原样执行，断言的是扩展自己的
// enable()/bus_watch_name/method_call 逻辑，而不是源码文本。
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {pathToFileURL} from 'node:url';

const extensionSourcePath = process.argv[2];
if (!extensionSourcePath)
    throw new Error('usage: node extension_late_daemon_bus_name.mjs <extension.js>');

const workDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agent-shell-extension-'));
process.on('exit', () => fs.rmSync(workDir, {recursive: true, force: true}));

const write = (name, body) => {
    const file = path.join(workDir, name);
    fs.writeFileSync(file, body);
    return pathToFileURL(file).href;
};

write('glib.mjs', `
export class Variant {
    constructor(signature, value) {
        this.signature = signature;
        this.value = value;
    }
}
export class Error extends globalThis.Error {
    constructor(quark, code, message) {
        super(message);
        this.code = code;
        this.quark = quark;
    }
}
export const PRIORITY_DEFAULT_IDLE = 0;
export function quark_from_string() { return 1; }
export function source_remove() {}
export function idle_add() { return 0; }
export default {Variant, Error, PRIORITY_DEFAULT_IDLE, quark_from_string, source_remove, idle_add};
`);

write('meta.mjs', `
const names = ['NORMAL', 'DESKTOP', 'DOCK', 'DIALOG', 'MODAL_DIALOG', 'TOOLBAR',
    'MENU', 'UTILITY', 'SPLASHSCREEN', 'DROPDOWN_MENU', 'POPUP_MENU',
    'TOOLTIP', 'NOTIFICATION', 'COMBO'];
const WindowType = Object.fromEntries(names.map((name, index) => [name, index]));
export default {WindowType, MaximizeFlags: {BOTH: 1}};
`);

write('gnome_extension.mjs', `
export class Extension {}
`);

const gioHref = write('gio.mjs', `
export const bridgeState = {
    registeredPath: null,
    watchedName: null,
    appeared: null,
    vanished: null,
    methodCall: null,
    unregistered: null,
    unowned: null,
    unwatched: false,
};
const session = {
    register_object(objectPath, ifaceInfo, callback) {
        bridgeState.registeredPath = objectPath;
        bridgeState.methodCall = callback;
        return 11;
    },
    unregister_object(id) {
        bridgeState.unregistered = id;
    },
    call_sync() {
        // daemon 尚未持有 org.agentshell.Daemon。
        throw new globalThis.Error('org.freedesktop.DBus.Error.ServiceUnknown');
    },
    emit_signal() {},
};
export default {
    DBus: {session},
    BusType: {SESSION: 1},
    BusNameOwnerFlags: {NONE: 0},
    BusNameWatcherFlags: {NONE: 0},
    DBusNodeInfo: {
        new_for_xml() {
            return {interfaces: [{name: 'org.gnome.Shell.AgentShell'}]};
        },
    },
    bus_own_name() { return 2; },
    bus_unown_name(id) { bridgeState.unowned = id; },
    bus_watch_name(busType, name, flags, appeared, vanished) {
        bridgeState.watchedName = name;
        bridgeState.appeared = appeared;
        bridgeState.vanished = vanished;
        return 3;
    },
    bus_unwatch_name() { bridgeState.unwatched = true; },
};
`);

const replacements = [
    ["from 'gi://GLib'", "from './glib.mjs'"],
    ["from 'gi://Gio'", "from './gio.mjs'"],
    ["from 'gi://Meta'", "from './meta.mjs'"],
    [
        "from 'resource:///org/gnome/shell/extensions/extension.js'",
        "from './gnome_extension.mjs'",
    ],
];
let source = fs.readFileSync(extensionSourcePath, 'utf8');
for (const [from, to] of replacements) {
    assert.ok(source.includes(from), `extension.js import missing: ${from}`);
    source = source.split(from).join(to);
}
const extensionModulePath = path.join(workDir, 'agent_shell_extension.mjs');
fs.writeFileSync(extensionModulePath, source);

const loggedErrors = [];
globalThis.logError = (error) => loggedErrors.push(error);
globalThis.display = {connect: () => 1, disconnect() {}};
globalThis.get_window_actors = () => [];
globalThis.get_current_time = () => 0;

const {bridgeState} = await import(gioHref);
const Extension = (await import(pathToFileURL(extensionModulePath).href)).default;
const {default: Gio} = await import(gioHref);

const invocationStub = () => ({
    outcome: null,
    return_value(variant) {
        this.outcome = {kind: 'value', signature: variant.signature, value: variant.value};
    },
    return_dbus_error(name, message) {
        this.outcome = {kind: 'error', name, message};
    },
    return_gerror(error) {
        this.outcome = {kind: 'gerror', message: error.message};
    },
});

const extension = new Extension();
extension.enable();

assert.equal(bridgeState.registeredPath, '/org/gnome/Shell/AgentShell');
assert.equal(bridgeState.watchedName, 'org.agentshell.Daemon');
assert.equal(extension._bridge._daemonOwner, null, 'daemon name must be absent at enable time');

// 名持有者晚到：appeared 回调落地前的调用必须拒绝（不能把未知 sender 当 daemon）。
const beforeAppearance = invocationStub();
bridgeState.methodCall(Gio.DBus.session, 'sender-daemon', '/org/gnome/Shell/AgentShell',
    'org.gnome.Shell.AgentShell', 'ListWindows', null, beforeAppearance);
assert.equal(beforeAppearance.outcome.kind, 'error');
assert.match(beforeAppearance.outcome.name, /Unauthorized/);

// NameOwnerChanged(appeared) 落地后，同一 sender 必须放行并正常回包。
bridgeState.appeared(Gio.DBus.session, 'org.agentshell.Daemon', 'sender-daemon');
assert.equal(extension._bridge._daemonOwner, 'sender-daemon');

const afterAppearance = invocationStub();
bridgeState.methodCall(Gio.DBus.session, 'sender-daemon', '/org/gnome/Shell/AgentShell',
    'org.gnome.Shell.AgentShell', 'ListWindows', null, afterAppearance);
assert.equal(afterAppearance.outcome.kind, 'value');
assert.equal(afterAppearance.outcome.signature, '(s)');
assert.deepEqual(afterAppearance.outcome.value, ['[]']);

// daemon 名已知也不能放行其它 sender（安全门禁不因晚到放宽）。
const otherSender = invocationStub();
bridgeState.methodCall(Gio.DBus.session, 'sender-other', '/org/gnome/Shell/AgentShell',
    'org.gnome.Shell.AgentShell', 'ListWindows', null, otherSender);
assert.equal(otherSender.outcome.kind, 'error');
assert.match(otherSender.outcome.name, /Unauthorized/);

// 名消失后回到拒绝态。
bridgeState.vanished(Gio.DBus.session, 'org.agentshell.Daemon');
assert.equal(extension._bridge._daemonOwner, null);
const afterVanished = invocationStub();
bridgeState.methodCall(Gio.DBus.session, 'sender-daemon', '/org/gnome/Shell/AgentShell',
    'org.gnome.Shell.AgentShell', 'ListWindows', null, afterVanished);
assert.equal(afterVanished.outcome.kind, 'error');
assert.match(afterVanished.outcome.name, /Unauthorized/);

extension.disable();
assert.equal(bridgeState.unregistered, 11);
assert.equal(bridgeState.unowned, 2);
assert.equal(bridgeState.unwatched, true);
assert.deepEqual(loggedErrors, []);
