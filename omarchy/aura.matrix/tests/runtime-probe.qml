// Runtime probe for the bar widget and the room panel.
//
// qmllint cannot see any of the bugs this catches: it does not instantiate
// anything, so a delegate that never resolves, a self-binding `modelData` or an
// unused-but-unresolvable import all pass it silently. Running the real QML under
// `quickshell -p` does catch them.
//
// Run it through tests/run-runtime-probe.sh, which sets up the `qs.*` symlinks
// this harness needs. It needs a display but no daemon and no network: the
// status is injected by hand and the socket is expected to fail.
import QtQuick
import Quickshell

ShellRoot {
  id: probe

  property int failures: 0
  property int checks: 0
  property var widget: widgetLoader.item
  property var panel: panelLoader.item
  // The runner places the plugin under ./plugin next to this file.
  property string dir: Qt.resolvedUrl("plugin")
  // Records what the panel asked the widget to open. A string, not a bool: QML
  // coerces a room id assigned to a bool property down to `true` and the
  // assertion then cannot tell rooms apart.
  property string sent: ""

  function check(ok, label, extra) {
    checks += 1
    if (!ok) failures += 1
    console.log((ok ? "PASS" : "FAIL") + " | " + label + (extra ? " | " + extra : ""))
  }

  Loader {
    id: widgetLoader
    source: probe.dir + "/BarWidget.qml"
    onStatusChanged: if (widgetLoader.status === Loader.Error) {
      probe.check(false, "BarWidget.qml loads", widgetLoader.errorString)
      finish()
    }
  }

  Loader {
    id: panelLoader
    source: probe.dir + "/Panel.qml"
    onStatusChanged: if (panelLoader.status === Loader.Error) {
      probe.check(false, "Panel.qml loads", panelLoader.errorString)
    }
  }

  function status() {
    return {
      connected: true,
      revision: 7,
      totals: { unread: 3, mentions: 1 },
      rooms: [
        { room_id: "!a:matrix.org", name: "Ana", kind: "private",
          preview: "salut ça va ?", last_activity: "2026-10-05T10:00:00Z",
          counts: { unread: 2, mentions: 1 } },
        { room_id: "!b:matrix.org", name: "Équipe", kind: "group",
          preview: "le deploy est fini", last_activity: "2026-10-05T09:00:00Z",
          counts: { unread: 1, mentions: 0 } },
        { room_id: "!c:matrix.org", name: "", kind: "one_to_one",
          preview: "", last_activity: "2026-10-04T08:00:00Z",
          counts: { unread: 0, mentions: 0 } }
      ]
    }
  }

  function findByName(root, name) {
    if (!root) return null
    if (root.objectName === name) return root
    var kids = root.children || []
    for (var i = 0; i < kids.length; i++) {
      var hit = findByName(kids[i], name)
      if (hit) return hit
    }
    return null
  }

  function finish() {
    console.log("---")
    console.log(probe.failures === 0
      ? "OK | " + probe.checks + " runtime checks passed"
      : "FAILED | " + probe.failures + " of " + probe.checks + " runtime checks failed")
    Qt.callLater(Qt.quit)
  }

  function runBarWidget() {
    var w = probe.widget
    probe.check(!!w, "BarWidget.qml instantiates")
    if (!w) return finish()

    var button = probe.findByName(w, "auraBarButton")
    probe.check(!!button, "the bar button is reachable by objectName")
    if (!button) return finish()

    // The bug this probe was written for. WidgetButton declares
    // `hasVisualContent: text !== ""` and then `visible: hasVisualContent` with
    // `opacity: 0` when it is false, so an empty glyph used to make the whole bar
    // slot vanish -- unclickable -- in the very common zero-unread state.
    probe.check(button.text !== "" && button.text !== undefined,
                "button shows a glyph", "text=" + JSON.stringify(button.text))
    probe.check(button.hasVisualContent === true, "button reports visual content")
    probe.check(button.visible === true, "button is visible")
    probe.check(button.opacity > 0, "button is not faded out", "opacity=" + button.opacity)
    probe.check(button.implicitWidth > 0, "button occupies its bar slot",
                "w=" + button.implicitWidth)

    probe.check(typeof button.tooltipText === "string" && button.tooltipText.length > 0,
                "tooltip explains the state", JSON.stringify(button.tooltipText))

    // Paths must agree with aura-core's config::socket_path and status path.
    probe.check(String(w.socketPath).indexOf("/aura.sock") >= 0,
                "socket path ends in aura.sock", w.socketPath)
    probe.check(String(w.statusPath).indexOf("/aura/status.json") >= 0,
                "status path ends in aura/status.json", w.statusPath)

    // No daemon here, so this must not throw: a logged-out bar is normal.
    try {
      w.openRoom("!probe:matrix.org")
      probe.check(true, "openRoom survives a daemon that is not running")
    } catch (e) {
      probe.check(false, "openRoom survives a daemon that is not running", String(e))
    }

    // An empty room id must be a no-op rather than a malformed command. Asserted
    // as "unchanged", because a click queued earlier is still legitimately
    // pending while the socket is down.
    var queued = w.pendingRoom
    try {
      w.openRoom("")
      probe.check(w.pendingRoom === queued, "openRoom ignores an empty room id")
    } catch (e) {
      probe.check(false, "openRoom ignores an empty room id", String(e))
    }

    Qt.callLater(runBadge)
  }

  // The count used to be pinned to the glyph's corner with negative margins, so
  // it hung past the widget on both axes: above the bar and into the next slot.
  // This asserts it is laid out inside the widget.
  function runBadge() {
    var w = probe.widget
    var button = probe.findByName(w, "auraBarButton")
    var badge = probe.findByName(w, "auraBarBadge")

    probe.check(!!badge, "the badge is reachable by objectName")
    if (!badge) return Qt.callLater(runPanel)

    // The status is injected and read back in the same turn: the file watcher is
    // asynchronous and would reset `status` to null between frames, and QML
    // bindings (including anchors) settle synchronously anyway.
    w.statusFile.watchChanges = false
    w.status = probe.statusWithBadge(42)

    probe.check(badge.visible === true, "the badge shows when there are unreads",
                "value=" + badge.value)
    probe.check(button.x === 0, "the glyph stays pinned to the widget's left edge",
                "x=" + button.x)
    // One pixel of slack absorbs sub-pixel rounding in the layout.
    probe.check(badge.x >= -1, "the badge does not spill past the widget's left",
                "x=" + badge.x)
    probe.check(badge.x + badge.width <= w.width + 1,
                "the badge does not spill past the widget's right",
                "right=" + (badge.x + badge.width) + " w=" + w.width)
    probe.check(badge.y >= -1, "the badge does not rise above the bar",
                "y=" + badge.y)
    probe.check(badge.y + badge.height <= w.height + 1,
                "the badge does not fall below the bar",
                "bottom=" + (badge.y + badge.height) + " h=" + w.height)

    w.status = null
    Qt.callLater(runPanel)
  }

  function statusWithBadge(count) {
    var s = probe.status()
    s.totals = { unread: count, mentions: 0 }
    return s
  }

  function runPanel() {
    var p = probe.panel
    probe.check(!!p, "Panel.qml instantiates")
    if (!p) return finish()

    // A fake hostWidget stands in for the bar widget: it carries a status and
    // records what openRoom was asked for, so a click can be observed without a
    // daemon socket.
    p.hostWidget = fakeHost(probe.status())
    p.cursor = 1
    Qt.callLater(stepRows)
  }

  // Flat steps rather than nested callLater closures: each one leaves the probe
  // in a known state and the next one can be read on its own.
  function stepRows() {
    var p = probe.panel
    // The delegate must actually instantiate. Both of the bugs this probe was
    // written for were silent until a row was built: `modelData: modelData` in
    // the delegate is a self-binding that delivers undefined, and a
    // `required property var onActivate` makes the whole RoomRow type
    // unresolvable. Both passed qmllint, and both render an empty list.
    probe.check(p.roomList.length === 3, "the model has three rooms",
                "n=" + p.roomList.length)
    probe.check(p.rowCount === 3, "every room in the list becomes a row",
                "rows=" + p.rowCount)

    p.cursor = 2
    Qt.callLater(stepShrink)
  }

  // The daemon re-sorts and can drop rooms between syncs, so the cursor has to
  // follow the list down instead of pointing at a room that is gone.
  function stepShrink() {
    var p = probe.panel
    var shrunk = probe.status()
    shrunk.rooms = shrunk.rooms.slice(0, 1)
    p.hostWidget = fakeHost(shrunk)
    Qt.callLater(stepShrinkChecked)
  }

  function stepShrinkChecked() {
    var p = probe.panel
    probe.check(p.roomList.length === 1, "the list shrank to one room",
                "n=" + p.roomList.length)
    probe.check(p.cursor === 0, "the cursor clamps when the list shrinks",
                "cursor=" + p.cursor)

    p.hostWidget = fakeHost(probe.status())
    Qt.callLater(stepClick)
  }

  // A click has to reach openRoom, which is how a panel click becomes a
  // Command::Open on the daemon socket.
  function stepClick() {
    var p = probe.panel
    p.cursor = 1
    p.activateRoom(1)
    Qt.callLater(stepClickChecked)
  }

  function stepClickChecked() {
    probe.check(probe.sent === "!b:matrix.org", "a click opens the clicked room",
                "sent=" + probe.sent)
    probe.check(probe.panel.opened === false || probe.panel.opened === undefined,
                "activating a room is safe without a window")
    finish()
  }

  function fakeHost(status) {
    return {
      status: status,
      openRoom: function(roomId) { probe.sent = roomId },
      refresh: function() {}
    }
  }

Component.onCompleted: {
    if (!widgetLoader.item && !panelLoader.item) return
    Qt.callLater(runBarWidget)
  }
}