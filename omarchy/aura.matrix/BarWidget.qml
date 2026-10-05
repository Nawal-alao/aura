import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui
import "Model.js" as Model

BarWidget {
  id: root
  moduleName: "aura.matrix"

  // The daemon is the only writer of status.json. Reading it with a FileView
  // rather than spawning `aura status --stream` on every frame keeps the bar
  // idle: it wakes once per sync instead of once per repaint.
  readonly property string stateDir: {
    var xdg = Quickshell.env("XDG_STATE_HOME")
    return xdg && xdg.length > 0 ? xdg : Quickshell.env("HOME") + "/.local/state"
  }
  readonly property string statusPath: root.stateDir + "/aura/status.json"
  // Falls back to /tmp exactly like aura-core's `socket_path`, so a daemon
  // started outside a user session is still reachable.
  readonly property string socketPath: {
    var runtime = Quickshell.env("XDG_RUNTIME_DIR")
    return (runtime && runtime.length > 0 ? runtime : "/tmp") + "/aura.sock"
  }

  property FileView statusFile: FileView {
    path: root.statusPath
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: root.status = Model.parseStatus(text())
    onLoadFailed: root.status = null
  }

  // A daemon that is not running leaves no file, or an empty one. Both mean
  // "show nothing" rather than "show an error badge": the common case is that
  // the user simply is not logged in.
  property var status: null

  // The first read can race shell startup, leaving the bar blank until the next
  // sync. One delayed reload covers that; if the first read was fine it is a
  // no-op because identical content does not change `status`.
  Timer {
    interval: 1500
    running: true
    onTriggered: root.statusFile.reload()
  }

  function injectPanel() {
    var target = panelLoader.item
    if (!target) return
    if ("bar" in target) target.bar = root.bar
    if ("settings" in target) target.settings = root.settings
    if ("anchorItem" in target) target.anchorItem = button
    if ("hostWidget" in target) target.hostWidget = root
  }

  function refresh() {
    statusFile.reload()
    if (panelLoader.item && panelLoader.item.refresh) panelLoader.item.refresh()
  }

  function togglePanel() {
    if (panelLoader.item && panelLoader.item.toggle) panelLoader.item.toggle()
  }

  readonly property bool opened: panelLoader.item ? panelLoader.item.opened === true : false

  function open() {
    if (panelLoader.item && panelLoader.item.openFromHotkey) panelLoader.item.openFromHotkey()
  }

  function close() {
    if (panelLoader.item && panelLoader.item.close) panelLoader.item.close()
  }

  // Forwarded so this widget can stand in for the panel as the bar's popout
  // identity: Bar.requestPopout prefers closeForPopoutSwitch over close.
  readonly property bool popoutSwitchClosing: panelLoader.item ? panelLoader.item.popoutSwitchClosing === true : false

  function closeForPopoutSwitch() {
    if (panelLoader.item) panelLoader.item.closeForPopoutSwitch()
  }

  // ---- daemon socket ----------------------------------------------------
  // The socket is connected once and kept: the daemon only pushes a snapshot on
  // attach, so a persistent connection costs nothing and avoids a
  // connect/disconnect round trip on every mouse press. `connected` is a
  // *writable* property -- assigning true starts connecting, it is not a method.
  Socket {
    id: socket
    path: root.socketPath
    connected: true
  }

  property bool socketUp: false

  Timer {
    id: retry
    // Slow enough not to spin when the daemon is simply not installed, fast
    // enough that the bar feels alive once it is.
    interval: 5000
    repeat: true
    running: false
    onTriggered: socket.connected = true
  }

  /// Asks the daemon to open a room.
  ///
  /// Fire and forget: the daemon answers with a broadcast that the TUI acts on,
  /// so there is no per-caller reply to wait for. Writing before the socket is up
  /// would silently drop the click, which is why the command is queued until
  /// `onSocketConnected`.
  function openRoom(roomId) {
    if (!roomId) return
    pendingRoom = roomId
    socket.connected = true
    sendPending()
  }

  property string pendingRoom: ""

  function sendPending() {
    if (!pendingRoom || !socket.connected) return
    socket.write(JSON.stringify({ cmd: "open", room_id: pendingRoom }) + "\n")
    socket.flush()
    pendingRoom = ""
    // The daemon rewrites status.json on its next publish; pulling it here would
    // race that write and usually show the stale badge for a frame.
    Qt.callLater(root.refresh)
  }

  // `Connections` rather than inline `onSocketConnected` handlers: the socket
  // exposes `connectionStateChanged` and `error`, not `socketConnected`, and
  // inline handler names that do not match a signal are silently ignored at
  // runtime even though qmllint flags them.
  Connections {
    target: socket

    function onConnectionStateChanged() {
      root.socketUp = socket.connected
      if (socket.connected) {
        retry.stop()
        root.sendPending()
      } else {
        // The daemon went away. Retrying on a timer rather than waiting for the
        // next click, so the widget recovers on its own after a daemon restart
        // instead of needing the user to notice a dead widget.
        retry.restart()
      }
    }

    function onError(error) {
      root.socketUp = false
      // A daemon that is not running is the normal state when logged out, so the
      // failure is silent: an error badge here would nag on every login screen.
      retry.restart()
    }
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  onBarChanged: injectPanel()
  onSettingsChanged: injectPanel()

  Loader {
    id: panelLoader
    active: true
    source: Qt.resolvedUrl("Panel.qml")
    visible: false
    onLoaded: {
      root.injectPanel()
      Qt.callLater(root.injectPanel)
    }
  }

  BarIconButton {
    id: button
    // Named so tests/runtime-probe.qml can find the real button instead of
    // guessing at `children[0]`, which is a FileView here.
    objectName: "auraBarButton"
    anchors.fill: parent
    bar: root.bar
    slotSize: Style.bar.statusSlot
    // Always a glyph, never an empty string: WidgetButton sets
    // `hasVisualContent: text !== ""` and hides itself with `opacity: 0`
    // otherwise. An empty-text version of this button would be invisible -- and
    // therefore unclickable -- in the very common case of zero unreads, which is
    // also the only case where the user wants to open the panel to *read*
    // something they already know about.
    text: root.iconGlyph
    tooltipText: root.tooltip

    onPressed: function(b) {
      if (b === Qt.LeftButton) root.togglePanel()
    }
  }

  // Counts render next to the glyph rather than inside the icon canvas: the
  // canvas is optically centred for a single glyph, and a number inside it
  // would shift the glyph off that axis.
  Rectangle {
    id: badge
    visible: root.status && Model.badge(root.status) > 0
    // Over the icon's corner, not beside it. The widget's implicitWidth is the
    // button's slot only, so a badge hanging off `button.right` would overlap
    // whatever Omarchy laid out next.
    anchors.top: button.top
    anchors.right: button.right
    anchors.topMargin: -Style.space(4)
    anchors.rightMargin: -Style.space(4)
    z: 10

    readonly property int value: root.status ? Model.badge(root.status) : 0
    readonly property string countText: Model.compactCount(value)

    implicitWidth: Math.max(Style.space(14), badgeLabel.implicitWidth + Style.space(6))
    implicitHeight: Style.space(14)
    radius: height / 2
    // A mention is the one thing the user must not miss, so it borrows the bar's
    // urgent colour rather than the accent.
    color: root.status && Model.mentions(root.status) ? root.urgentColor : root.badgeColor
    border.width: 1
    border.color: root.bar ? root.bar.background : "transparent"

    Text {
      id: badgeLabel
      anchors.centerIn: parent
      text: badge.countText
      color: "white"
      font.family: root.bar ? root.bar.fontFamily : Style.font.family
      font.pixelSize: Style.font.caption * 0.85
      font.bold: true
    }
  }

  readonly property color badgeColor: Color.accent
  readonly property color urgentColor: root.bar && root.bar.urgent ? root.bar.urgent : Color.urgent

  // Offline state. A crossed-out glyph would compete with the count, so the
  // widget simply goes quiet and the panel explains why.
  readonly property bool online: root.status ? root.status.connected === true : false
  readonly property string iconGlyph: root.setting("glyph", "").length > 0
    ? root.setting("glyph", "")
    : (root.online ? "\uf0763" : "\uf0739")

  // Spelled out rather than left blank, because the glyph alone cannot say
  // "logged out" or "nothing unread".
  readonly property string tooltip: {
    if (!root.status) return "Aura -- not running"
    if (!root.online) return "Aura -- disconnected, run aura login"
    var count = Model.badge(root.status)
    if (count <= 0) return "Aura -- no unread"
    var tracked = Model.rooms(root.status).length
    var noun = tracked === 1 ? "room" : "rooms"
    return "Aura -- " + count + " unread in " + tracked + " " + noun
  }
}