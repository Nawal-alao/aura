// Parsing of what `aura-daemon` writes. Kept in one place so the bar slot and
// the panel agree on what "no data" means, which is the state most of the time:
// the daemon is only running while the user is logged in.

function parseStatus(raw) {
  var text = String(raw || "").trim()
  if (!text) return null
  try {
    var parsed = JSON.parse(text)
    // The daemon writes the whole file in one go, so a partial read is
    // theoretically possible. Refusing to render half a status beats showing a
    // badge that disagrees with the daemon.
    if (!parsed || typeof parsed !== "object" || !Array.isArray(parsed.rooms)) return null
    return parsed
  } catch (e) {
    return null
  }
}

function rooms(status) {
  return status && Array.isArray(status.rooms) ? status.rooms : []
}

function counts(room) {
  return room && room.counts && typeof room.counts === "object" ? room.counts : {}
}

// `badge_count` in aura-core: a mention is a subset of unreads, so it wins.
function badge(status) {
  var totals = status && status.totals ? status.totals : {}
  var unread = Number(totals.unread) || 0
  var mentions = Number(totals.mentions) || 0
  return Math.max(mentions, unread)
}

function hasUnread(status) {
  return badge(status) > 0
}

function mentions(status) {
  var totals = status && status.totals ? status.totals : {}
  return (Number(totals.mentions) || 0) > 0
}

// `…` rather than a hard cut: the bar is narrow by design and the panel shows
// the full preview.
function compactCount(count) {
  var n = Number(count) || 0
  if (n > 99) return "99+"
  return String(n)
}

function age(seconds) {
  var then = Number(seconds) || 0
  if (!then) return ""
  var delta = Math.max(0, Math.floor(Date.now() / 1000) - then)
  if (delta < 60) return "now"
  if (delta < 3600) return Math.floor(delta / 60) + "m"
  if (delta < 86400) return Math.floor(delta / 3600) + "h"
  return Math.floor(delta / 86400) + "d"
}