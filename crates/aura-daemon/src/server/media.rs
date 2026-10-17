//! Attachments: fetching them to a local cache and handing them to programs.
//!
//! The daemon holds the access token, so it is the only place media can be
//! fetched. Everything lands as a plain file under a cache the user controls,
//! because both the inline-image path and the opener need a real path.

use std::path::{Path, PathBuf};

use anyhow::Context;
use matrix_sdk::Client;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
use matrix_sdk::ruma::MxcUri;
use matrix_sdk::ruma::events::room::MediaSource;
use std::ffi::OsStr;

/// Downloads an attachment to the cache and returns where it landed.
///
/// The daemon owns the access token, so this is the only place the media can be
/// fetched. The bytes are written under a cache directory the user controls,
/// decrypted on the way out, so both the inline-image path and the opener see a
/// plain file. Returns the path rather than the bytes: the TUI shares the machine
/// over a Unix socket, and a photo can far exceed the IPC line limit.
pub(super) async fn fetch_media(
    client: &Client,
    mxc_uri: &str,
    file_name: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let uri = <&MxcUri>::from(mxc_uri);
    if !uri.is_valid() {
        anyhow::bail!("{mxc_uri} is not a content URI");
    }

    let request = MediaRequestParameters {
        source: MediaSource::Plain(uri.to_owned()),
        format: MediaFormat::File,
    };
    let content = client
        .media()
        .get_media_content(&request, true)
        .await
        .with_context(|| format!("downloading {mxc_uri}"))?;

    let dir = media_cache_dir()?;
    let name = safe_file_name(file_name, mxc_uri);
    let path = dir.join(name);
    tokio::fs::write(&path, &content)
        .await
        .with_context(|| format!("writing {}", path.display()))?;

    Ok(path)
}

/// Dangerous extensions that should not be opened directly without
/// confirmation.
fn needs_confirmation(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "html"
            | "htm"
            | "svg"
            | "xhtml"
            | "desktop"
            | "exe"
            | "com"
            | "bat"
            | "cmd"
            | "sh"
            | "csh"
            | "ksh"
            | "zsh"
            | "py"
            | "pl"
            | "rb"
            | "js"
            | "mjs"
            | "run"
    )
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = path.metadata() {
            return meta.permissions().mode() & 0o111 != 0;
        }
    }
    false
}

/// The result of a request to open an attachment.
pub(super) enum OpenOutcome {
    /// The opener was launched on the downloaded file.
    Opened,
    /// The file needs the reader's confirmation before it can be opened.
    NeedsConfirmation(PathBuf),
}

/// Downloads an attachment and opens it with the configured media opener.
///
/// For HTML, SVG, executables and `.desktop` files, direct opening is not
/// performed unless `force` is set; otherwise the caller is handed
/// [`OpenOutcome::NeedsConfirmation`] so it can ask the reader first.
pub(super) async fn open_media(
    client: &Client,
    mxc_uri: &str,
    file_name: Option<&str>,
    media_opener: &str,
    force: bool,
) -> anyhow::Result<OpenOutcome> {
    let path = fetch_media(client, mxc_uri, file_name).await?;
    if !force && (needs_confirmation(&path) || is_executable_file(&path)) {
        return Ok(OpenOutcome::NeedsConfirmation(path));
    }
    let path_for_log = path.display().to_string();
    std::process::Command::new(media_opener)
        .arg(&path)
        .spawn()
        .with_context(|| format!("launching {media_opener}"))?;
    tracing::info!(mxc_uri, opener = media_opener, path = %path_for_log, "opened an attachment");
    Ok(OpenOutcome::Opened)
}

/// Where downloaded attachments are cached.
///
/// `$XDG_CACHE_HOME/aura/media`, falling back to `~/.cache`. Kept separate from
/// the SDK's own store so a cache wipe never touches the session database.
fn media_cache_dir() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("aura").join("media");
    aura_core::ensure_private_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// A filename safe to write under the cache directory.
///
/// The suggestion comes from the sender, so it can contain `/`, a leading `..`,
/// a backslash, or nothing at all. Only the final path component is kept, which
/// drops any directory part and turns `..` or an empty name into "no usable
/// name". A short hash of the content address is always appended so two
/// attachments that share a name do not overwrite each other, and so the same
/// attachment keeps a stable path instead of accumulating copies. The extension
/// is preserved at the end, where the opener's MIME lookup expects it.
fn safe_file_name(file_name: Option<&str>, mxc_uri: &str) -> String {
    let sanitized = file_name
        .map(Path::new)
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..");

    // Not a cryptographic hash: this only needs to separate names, and a stable
    // one across runs so the same attachment is not downloaded twice.
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    mxc_uri.hash(&mut hasher);
    let digest = format!("{:016x}", hasher.finish());

    match sanitized {
        Some(name) => {
            let path = Path::new(name);
            match (path.file_stem(), path.extension()) {
                (Some(stem), Some(extension)) if !extension.is_empty() => format!(
                    "{}-{digest}.{}",
                    stem.to_string_lossy(),
                    extension.to_string_lossy()
                ),
                _ => format!("{name}-{digest}"),
            }
        }
        None => format!("attachment-{digest}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{needs_confirmation, safe_file_name};

    #[test]
    fn risky_extensions_ask_for_confirmation_first() {
        for name in [
            "page.html",
            "page.HTM",
            "icon.svg",
            "vector.SVG",
            "installer.exe",
            "script.sh",
            "shortcut.desktop",
            "Index.xhtml",
        ] {
            assert!(
                needs_confirmation(std::path::Path::new(name)),
                "{name} should be confirmed"
            );
        }
    }

    #[test]
    fn ordinary_attachments_open_without_a_word() {
        for name in [
            "photo.png",
            "document.pdf",
            "song.mp3",
            "clip.mp4",
            "notes.txt",
            "archive.zip",
            "no-extension",
        ] {
            assert!(
                !needs_confirmation(std::path::Path::new(name)),
                "{name} should open directly"
            );
        }
    }

    #[test]
    fn a_path_traversal_in_the_suggestion_is_reduced_to_a_name() {
        // A directory part, an absolute path and a bare `..` all collapse.
        assert!(safe_file_name(Some("../../etc/passwd"), "mxc://x/1").starts_with("passwd-"));
        assert!(safe_file_name(Some("/etc/shadow"), "mxc://x/2").starts_with("shadow-"));
        assert!(safe_file_name(Some(".."), "mxc://x/3").starts_with("attachment-"));
        assert!(safe_file_name(Some("."), "mxc://x/4").starts_with("attachment-"));
        assert!(safe_file_name(Some(""), "mxc://x/5").starts_with("attachment-"));
    }

    #[test]
    fn the_extension_stays_at_the_end() {
        let name = safe_file_name(Some("report.pdf"), "mxc://x/a");
        assert_eq!(
            std::path::Path::new(&name).extension(),
            Some(std::ffi::OsStr::new("pdf"))
        );
    }

    #[test]
    fn two_attachments_that_share_a_name_do_not_collide() {
        let first = safe_file_name(Some("photo.png"), "mxc://a/one");
        let second = safe_file_name(Some("photo.png"), "mxc://b/two");
        assert_ne!(first, second);
        // And the same content address is stable, so it is not fetched twice.
        assert_eq!(first, safe_file_name(Some("photo.png"), "mxc://a/one"));
    }
}
