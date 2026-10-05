import QtQuick
import QtQuick.Controls
import qs.Commons
import qs.Ui
import "Model.js" as Model

Panel {
  id: root
  moduleName: "aura.matrix"
  ipcTarget: "aura.matrix"
  // The bar slot is the widget, not this panel, so the bar's own IPC route has to
  // go through BarWidget's handler. See BarWidget.qml.
  manageIpc: false

  property var anchorItem: null
  property var hostWidget: null

  readonly property var status: hostWidget ? hostWidget.status : null
  readonly property var roomList: Model.rooms(status)
  readonly property bool online: status ? status.connected === true : false

  readonly property color foreground: bar ? bar.foreground : Color.foreground
  readonly property color dim: Util.alpha(foreground, 0.6)
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family

  // A cursor index rather than a room id: the daemon re-sorts rooms by activity
  // between syncs, so an id would point at a different conversation after a
  // reorder.
  property int cursor: 0

  // Rows currently instantiated. The list lives inside a KeyboardPanel window, so
  // the RoomRow items are not reachable from `children`; `Repeater.count` is the
  // only honest way to count them, and the panel wants to know anyway so it can
  // tell "no rooms" from "rooms that failed to build".
  readonly property int rowCount: repeater ? repeater.count : 0

  function refresh() {
    if (hostWidget && hostWidget.refresh) hostWidget.refresh()
  }

  // Forwarded to the bar, matching how the first-party panels do it. Calling
  // `setCenterHoverRevealSuppressed` as a bare global only works if something
  // injects it into the QML context, and nothing does: it throws a ReferenceError
  // the moment a panel is opened from a hotkey, which also aborts the rest of
  // the open.
  function setCenterHoverRevealSuppressed(value) {
    if (root.bar && typeof root.bar.setCenterHoverRevealSuppressed === "function")
      root.bar.setCenterHoverRevealSuppressed(value)
    else if (root.bar && "centerHoverRevealSuppressed" in root.bar)
      root.bar.centerHoverRevealSuppressed = value
  }

  // A hotkey-summoned panel opens for reading; there is no room to focus until
  // the user picks one, so this is `open` with the same suppression handshake.
  function openFromHotkey() {
    root.open()
    Qt.callLater(function() {
      if (root.opened) setCenterHoverRevealSuppressed(true)
    })
  }

  function open() {
    setCenterHoverRevealSuppressed(false)
    root.controller.show()
    root.refresh()
  }

  function close() {
    setCenterHoverRevealSuppressed(false)
    root.controller.hide()
  }

  // Clamped on every rebuild so a shrinking list cannot leave the cursor past the
  // end, which would render an empty panel with no visible reason why.
  function clampCursor() {
    if (root.roomList.length === 0) {
      root.cursor = 0
      return
    }
    if (root.cursor >= root.roomList.length) root.cursor = root.roomList.length - 1
    if (root.cursor < 0) root.cursor = 0
  }

  onRoomListChanged: clampCursor()

  function move(delta) {
    if (root.roomList.length === 0) return
    root.cursor = Math.max(0, Math.min(root.roomList.length - 1, root.cursor + delta))
  }

  /// Opens a room and hands it to the TUI.
  ///
  /// The click goes to the daemon rather than to the TUI directly: the daemon is
  /// what marks the room read, and it broadcasts the open so a TUI that is not
  /// running yet still ends up showing the right room.
  function activateRoom(index) {
    if (index < 0 || index >= root.roomList.length) return
    var roomId = root.roomList[index].room_id
    if (!roomId) return
    if (hostWidget && hostWidget.openRoom) hostWidget.openRoom(roomId)
    root.close()
  }

  KeyboardPanel {
    id: panel
    anchorItem: root.anchorItem
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(340))
    contentHeight: panel.fittedContentHeight(column.implicitHeight, Style.space(520))

    PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent

      // PanelKeyCatcher already maps j/k and the arrow keys to moveRequested, so
      // handling them here too would never fire.
      onMoveRequested: function(dx, dy) { if (dy !== 0) root.move(dy) }
      onActivateRequested: root.activateRoom(root.cursor)
      onCloseRequested: root.close()
      onTabRequested: function(direction) { root.switchPanel(direction) }
      onTextKey: function(t) {
        if (t === "g") root.cursor = 0
        else if (t === "G") root.cursor = Math.max(0, root.roomList.length - 1)
        else if (t === "r") root.refresh()
      }
      // `x` is left unbound on purpose: PanelKeyCatcher maps it to
      // deleteRequested, and leaving a room is not something a stray keypress
      // should do from a room list.
    }

    ScrollView {
      anchors.fill: parent
      contentWidth: availableWidth
      clip: true

      Column {
        id: column
        width: parent.width
        spacing: Style.space(8)

        // Why the list is empty is the first thing worth knowing: a daemon that
        // is not running and an account with no rooms look identical otherwise.
        Text {
          width: parent.width
          visible: root.roomList.length === 0 && root.rowCount === 0
          text: !root.status
            ? "aura is not running"
            : (root.online ? "no rooms yet" : "not connected")
          color: root.dim
          font.family: root.fontFamily
          font.pixelSize: Style.font.bodySmall
          wrapMode: Text.WordWrap
        }

        Repeater {
          id: repeater
          model: root.roomList

          RoomRow {
            width: column.width
            // No `modelData: modelData` and no `index: index`. RoomRow declares
            // both as `required`, which is exactly what makes the Repeater inject
            // them -- writing them here is a self-binding, and a row then renders
            // with modelData undefined and throws on `modelData.kind`.
            cursor: root.cursor
            foregroundColor: root.foreground
            dimColor: root.dim
            rowFontFamily: root.fontFamily
            onActivate: function(index) { root.activateRoom(index) }
          }
        }
      }
    }
  }
}