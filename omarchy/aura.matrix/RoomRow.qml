import QtQuick
// Only qs.Commons, and deliberately not qs.Ui. An unused import is not free: when
// `qs.Ui` cannot be resolved from wherever this file is loaded -- a plugin
// harness, a bare `quickshell -p`, anything outside the Omarchy shell -- the
// whole file becomes an unavailable type and Panel.qml's delegate fails with
// "RoomRow is not a type". Nothing here needs qs.Ui.
import qs.Commons
import "Model.js" as Model

// One room in the list. A separate file rather than an inline delegate because
// the inline version warned about reaching for `root` from inside the delegate's
// component scope, which is exactly the case `pragma ComponentBehavior: Bound`
// is meant to catch.
Rectangle {
  id: row
  objectName: "auraRoomRow"

  required property var modelData
  required property int index
  required property int cursor
  required property var foregroundColor
  required property var dimColor
  required property string rowFontFamily

  // Passed in rather than reached for: the panel owns the selection state and the
  // click behaviour, this row only renders one entry.
  // A signal, not a `required property var onActivate`. A property whose name
  // starts with `on` is QML's handler-signal syntax, so declaring one makes the
  // whole type unusable as a delegate -- Panel.qml fails at runtime with
  // "RoomRow is not a type" -- and the delegate's `onActivate: function(){}`
  // silently becomes a handler rather than a value.
  signal activate(int index)

  readonly property var room: modelData
  readonly property var roomCounts: Model.counts(room)
  readonly property int unread: Number(roomCounts.unread) || 0
  readonly property int roomMentions: Number(roomCounts.mentions) || 0
  // `lowpriority` is what aura-core publishes for a muted room.
  readonly property bool muted: room.kind === "lowpriority"
  readonly property bool selected: index === cursor

  implicitHeight: content.implicitHeight + Style.space(12)
  radius: Style.space(6)
  color: selected ? Style.selectedFill : (hover.hovered ? Style.hoverFill : "transparent")
  border.width: selected ? Style.selectedBorderWidth : 0
  border.color: selected ? Style.selectedBorderColor : "transparent"

  // A muted room is deprioritised by the daemon's ordering but stays visible:
  // muting is about noise, not about hiding a conversation.
  opacity: muted ? 0.65 : 1.0

  Column {
    id: content
    anchors.fill: parent
    anchors.leftMargin: Style.space(8)
    anchors.rightMargin: Style.space(8)
    anchors.topMargin: Style.space(6)
    anchors.bottomMargin: Style.space(6)
    spacing: Style.space(2)

    Row {
      width: parent.width
      spacing: Style.space(6)

      Text {
        width: Math.max(0, parent.width - badge.width - age.width - Style.space(12))
        // A room with no name falls back to its id, matching the TUI: an empty
        // row would be unidentifiable.
        text: row.room.name && row.room.name.length > 0 ? row.room.name : row.room.room_id
        color: row.roomMentions > 0 ? Color.urgent : row.foregroundColor
        font.family: row.rowFontFamily
        font.pixelSize: Style.font.body
        font.bold: row.unread > 0
        elide: Text.ElideRight
      }

      // Mentions are a subset of unreads, so one badge with mentions-first
      // semantics is enough; two would double count the same messages.
      Rectangle {
        id: badge
        visible: row.unread > 0
        readonly property string countText: Model.compactCount(
          Math.max(row.roomMentions, row.unread))
        implicitWidth: Math.max(Style.space(16), badgeLabel.implicitWidth + Style.space(6))
        implicitHeight: Style.space(16)
        radius: height / 2
        color: row.roomMentions > 0 ? Color.urgent : row.dimColor

        Text {
          id: badgeLabel
          anchors.centerIn: parent
          text: badge.countText
          color: "white"
          font.family: row.rowFontFamily
          font.pixelSize: Style.font.caption * 0.85
          font.bold: true
        }
      }

      Text {
        id: age
        text: Model.age(row.room.last_activity)
        color: row.dimColor
        font.family: row.rowFontFamily
        font.pixelSize: Style.font.caption
      }
    }

    Text {
      width: parent.width
      visible: row.room.preview && row.room.preview.length > 0
      text: row.room.preview
      color: row.dimColor
      font.family: row.rowFontFamily
      font.pixelSize: Style.font.bodySmall
      elide: Text.ElideRight
    }
  }

  HoverHandler { id: hover }

  TapHandler {
    onTapped: function(event, button) {
      if (button === Qt.LeftButton) row.activate(row.index)
    }
  }
}