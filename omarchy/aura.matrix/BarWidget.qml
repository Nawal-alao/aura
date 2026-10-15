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
  // Mirrors aura-core's `socket_path`: `$XDG_RUNTIME_DIR` when set, otherwise the
  // private `run/` directory beside the state. A daemon started outside a user
  // session lands in the same place the widget looks.
  readonly property string socketPath: {
    var runtime = Quickshell.env("XDG_RUNTIME_DIR")
    var dir = runtime && runtime.length > 0 ? runtime : root.stateDir + "/aura/run"
    return dir + "/aura.sock"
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

  // The widget's width is the icon's slot plus, when a count is showing, the
  // room the count needs beyond the slot. The bar lays widgets edge to edge, so
  // without this slack a count wider than the glyph's slot would spill into
  // whatever Omarchy placed next. Deriving the slack from the label's own width
  // (never from `badge.width`) keeps it from feeding back into the layout.
  readonly property real badgeSlack: badge.visible
    ? Math.max(0, badge.implicitWidth - Style.space(12))
    : 0
  // The glyph stays in its slot on the left; the slack is reserved to its right
  // so the badge never moves the icon.
  readonly property real glyphSlot: button.implicitWidth
  implicitWidth: glyphSlot + badgeSlack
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

  // The button owns only the glyph's slot, pinned to the widget's left edge so
  // reserving `badgeSlack` on the right cannot drag the glyph off its optical
  // centre. `width` is set explicitly because the default `anchors.fill` would
  // stretch it across the whole widget.
  BarIconButton {
    id: button
    // Named so tests/runtime-probe.qml can find the real button instead of
    // guessing at `children[0]`, which is a FileView here.
    objectName: "auraBarButton"
    bar: root.bar
    slotSize: Style.bar.statusSlot
    anchors.left: parent.left
    anchors.leftMargin: 0
    anchors.verticalCenter: parent.verticalCenter
    width: root.glyphSlot
    height: root.glyphSlot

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

  // The count sits over the glyph's top-right corner, inside the widget's
  // reserved slack: anchored to the button's own top edge (never above it, or
  // the badge would poke out of the bar) and to the widget's right edge (never
  // past it, or it would overlap the next widget). The number is drawn rather
  // than put inside the icon canvas, which is optically centred for a single
  // glyph and would shift if a number were added to it.
  Rectangle {
    id: badge
    // Named so tests/runtime-probe.qml can assert the count stays inside the
    // widget's bounds instead of guessing at child order.
    objectName: "auraBarBadge"
    visible: root.status && Model.badge(root.status) > 0
    anchors.top: button.top
    anchors.topMargin: -Style.space(2)
    anchors.right: parent.right
    anchors.rightMargin: 0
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
