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

  // The logo and the count sit side by side, keeping the bar's minimal look.
  // The bar lays widgets edge to edge, so the width reserves the number's own
  // text width to the right of the logo. Deriving it from the label (never from
  // `badge.width`, which depends on the parent's width) avoids binding loops.
  readonly property real logoSlot: root.logoSize + Style.space(4)
  implicitWidth: root.logoSlot + (badge.visible ? badge.implicitWidth + Style.space(2) : 0)
  implicitHeight: Style.bar.sizeHorizontal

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

  // The PNG is drawn directly in the button instead of through
  // BarIconButton's `iconComponent`, whose bounds helper errored on this image.
  // 12 px matches the shell's other bar icons. An empty component hides the
  // font glyph while keeping `hasVisualContent` true, so the button is still
  // clickable when nothing is unread.
  property real logoSize: 13
  property Component noGlyphComponent: Component { Item {} }

  // The button owns only the logo's slot, pinned to the widget's left edge so
  // the count on the right cannot drag the mark off its optical centre. `width`
  // is explicit because the default `anchors.fill` would stretch it across the
  // whole widget.
  BarIconButton {
    id: button
    // Named so tests/runtime-probe.qml can find the real button instead of
    // guessing at `children[0]`, which is a FileView here.
    objectName: "auraBarButton"
    bar: root.bar
    slotSize: root.logoSlot
    anchors.left: parent.left
    anchors.leftMargin: 0
    anchors.verticalCenter: parent.verticalCenter
    width: root.logoSlot
    height: root.logoSlot

    // The empty component hides BarIconButton's font glyph and keeps
    // `hasVisualContent` true. `text` stays non-empty for the same reason:
    // WidgetButton hides itself with `opacity: 0` when it has no visual
    // content, which would make an unread-free Aura unclickable.
    iconComponent: root.noGlyphComponent
    text: root.iconGlyph
    tooltipText: root.tooltip

    Image {
      source: Qt.resolvedUrl("aura_64.png")
      width: root.logoSize
      height: root.logoSize
      anchors.centerIn: parent
      fillMode: Image.PreserveAspectFit
      asynchronous: true
      smooth: true
      z: 1
    }

    onPressed: function(b) {
      if (b === Qt.LeftButton) root.togglePanel()
    }
  }

  // The count is a bare number beside the logo, in the room reserved by
  // `implicitWidth`: no pill, no border, just the bar's normal text colour, so
  // the widget stays as quiet as Omarchy's other indicators.
  // The full Aura logo appears in:
  //   • Desktop notifications (omarchy-notification-send -i)
  //   • The Aura app launcher (Super+Space, assets/aura.png icon)
  Text {
    id: badge
    // Named so tests/runtime-probe.qml can assert the count stays inside the
    // widget's bounds instead of guessing at child order.
    objectName: "auraBarBadge"
    visible: root.status && Model.badge(root.status) > 0
    anchors.left: button.right
    anchors.leftMargin: Style.space(2)
    // Same optical centring as BarIconButton's label (used by the battery's
    // percentage): centre the figure's ink, not the text line box, otherwise
    // the digits look higher than the icon beside them.
    y: parent.height / 2 - (baselineOffset
      + (badgeMetrics.tightBoundingRect.y + badgeMetrics.tightBoundingRect.height / 2) / 100)
    z: 10

    readonly property int value: root.status ? Model.badge(root.status) : 0
    readonly property string countText: Model.compactCount(value)

    TextMetrics {
      id: badgeMetrics
      font.family: badge.font.family
      font.pixelSize: badge.font.pixelSize * 100
      text: "0"
    }

    width: implicitWidth
    text: badge.countText
    color: root.bar ? root.bar.foreground : "white"
    font.family: root.bar ? root.bar.fontFamily : Style.font.family
    font.pixelSize: Style.bar.iconFont
    renderType: Text.NativeRendering
  }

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
