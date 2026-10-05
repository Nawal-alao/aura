// Runs Model.js against the shapes aura-daemon actually writes.
//
// The widget's only job is reading someone else's file, so its failure modes are
// all "the input was not what I expected": a missing file, an empty one, a
// hand-edited one, a field that has not been added yet. Node is the only runtime
// guaranteed to be present for this, and Model.js is plain JS, so the panel's
// parsing logic is testable without a running shell.
//
// Usage: node tests/model.test.mjs

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import vm from "node:vm";

const here = dirname(fileURLToPath(import.meta.url));
const source = readFileSync(join(here, "..", "Model.js"), "utf8");

// Model.js is a bare script of function declarations, so it is evaluated in a
// fresh context and the functions are pulled out by hand rather than imported.
const context = vm.createContext({ Math, Number, JSON, Date, String, Array, Object });
vm.runInContext(source, context);
const Model = {
  parseStatus: vm.runInContext("parseStatus", context),
  rooms: vm.runInContext("rooms", context),
  counts: vm.runInContext("counts", context),
  badge: vm.runInContext("badge", context),
  hasUnread: vm.runInContext("hasUnread", context),
  mentions: vm.runInContext("mentions", context),
  compactCount: vm.runInContext("compactCount", context),
  age: vm.runInContext("age", context),
};

let passed = 0;
function test(name, body) {
  try {
    body();
    passed += 1;
    console.log(`ok - ${name}`);
  } catch (error) {
    console.error(`not ok - ${name}`);
    console.error(String(error && error.message ? error.message : error));
    process.exitCode = 1;
  }
}

function room(overrides = {}) {
  return {
    room_id: "!a:matrix.org",
    name: "Ana",
    kind: "direct",
    counts: { unread: 0, mentions: 0, pending_echo: 0 },
    last_activity: 1_700_000_000,
    notification_count: 0,
    preview: "salut",
    ...overrides,
  };
}

test("parses the status a fresh daemon writes", () => {
  // Byte-for-byte the shape publish_initial leaves on disk before any login: a
  // bar showing an error for this would be wrong, since it is the healthy case.
  const raw = JSON.stringify({
    revision: 1,
    connected: false,
    client_attached: false,
    last_sync: 0,
    totals: { unread: 0, mentions: 0, pending_echo: 0 },
    rooms: [],
    warnings: [],
  });
  const status = Model.parseStatus(raw);
  assert.ok(status);
  assert.equal(status.connected, false);
  assert.equal(Model.rooms(status).length, 0);
  assert.equal(Model.badge(status), 0);
});

test("no file at all reads as no data rather than an error", () => {
  assert.equal(Model.parseStatus(""), null);
  assert.equal(Model.parseStatus("   \n"), null);
  assert.equal(Model.parseStatus(undefined), null);
  // `deepEqual` would fail on prototype identity alone: the functions were
  // evaluated in a separate vm realm, so their arrays and objects come from a
  // different realm than the test file's `[]` and `{}`. The shape is what
  // matters, so compare the serialised form.
  assert.equal(JSON.stringify(Model.rooms(null)), "[]");
  // Every derived value has to survive a null status, because the widget binds
  // to them continuously rather than only when data arrives.
  assert.equal(Model.badge(null), 0);
  assert.equal(Model.hasUnread(null), false);
  assert.equal(Model.mentions(null), false);
});

test("a truncated read is refused rather than half rendered", () => {
  // The daemon rewrites the file in place, so a read can land mid-write. Half a
  // room list with half the counters is worse than showing the previous frame.
  assert.equal(Model.parseStatus('{"connected":true,"rooms":[{"room_id":"!a"'), null);
  assert.equal(Model.parseStatus("{not json"), null);
});

test("a status without a rooms list is refused", () => {
  // `rooms` is the one field the panel iterates over, so a status missing it
  // cannot be rendered at all.
  assert.equal(Model.parseStatus('{"connected":true}'), null);
  assert.equal(Model.parseStatus('{"connected":true,"rooms":{}}'), null);
});

test("a mention outranks plain unreads in the badge", () => {
  // Mirrors Status::badge_count in aura-core: mentions are a subset of unreads,
  // so showing both would double count the same messages.
  const status = {
    totals: { unread: 7, mentions: 2, pending_echo: 0 },
    rooms: [room(), room()],
  };
  assert.equal(Model.badge(status), 7);

  const mentioned = {
    totals: { unread: 3, mentions: 5, pending_echo: 0 },
    rooms: [room()],
  };
  assert.equal(Model.badge(mentioned), 5);
  assert.equal(Model.mentions(mentioned), true);
  assert.equal(Model.hasUnread(mentioned), true);
});

test("missing totals fall back to quiet instead of NaN", () => {
  const status = { rooms: [room({ counts: { unread: 4 } })] };
  assert.equal(Model.badge(status), 0, "totals are authoritative, not summed here");
  assert.equal(Model.mentions(status), false);
});

test("a room without counters reads as quiet", () => {
  // An older status file has rooms but no per-room counts; the row must still
  // render its name and preview.
  assert.equal(JSON.stringify(Model.counts(room({ counts: undefined }))), "{}");
  assert.equal(Model.counts(undefined).unread, undefined);
});

test("large counts are capped so the badge cannot overflow the bar", () => {
  assert.equal(Model.compactCount(1), "1");
  assert.equal(Model.compactCount(99), "99");
  assert.equal(Model.compactCount(100), "99+");
  assert.equal(Model.compactCount(12345), "99+");
  assert.equal(Model.compactCount(undefined), "0");
});

test("ages are relative and never negative", () => {
  const now = Math.floor(Date.now() / 1000);
  assert.equal(Model.age(now), "now");
  assert.equal(Model.age(now - 30), "now");
  assert.equal(Model.age(now - 120), "2m");
  assert.equal(Model.age(now - 7200), "2h");
  assert.equal(Model.age(now - 172800), "2d");
  // A clock that jumped backwards, or a server timestamp in the future, must not
  // render "-3m".
  assert.equal(Model.age(now + 500), "now");
  assert.equal(Model.age(0), "", "unknown time renders nothing");
  assert.equal(Model.age(undefined), "");
});

test("the real status.json on this machine still parses", () => {
  // Skipped rather than failed when the daemon has never run here, since that is
  // a valid state, not a broken one.
  const path = process.env.XDG_STATE_HOME
    ? `${process.env.XDG_STATE_HOME}/aura/status.json`
    : `${process.env.HOME}/.local/state/aura/status.json`;
  let raw;
  try {
    raw = readFileSync(path, "utf8");
  } catch {
    console.log(`# skipped live status: ${path} does not exist`);
    return;
  }
  const status = Model.parseStatus(raw);
  assert.ok(status, `live status.json did not parse: ${raw}`);
  assert.equal(typeof status.connected, "boolean");
  assert.ok(Array.isArray(status.rooms));
});

console.log(`\n${passed} passed`);