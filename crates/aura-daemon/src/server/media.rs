//! Attachments: fetching them to a local cache and handing them to programs.
//!
//! The daemon holds the access token, so it is the only place media can be
//! fetched. Everything lands as a plain file under a cache the user controls,
//! because both the inline-image path and `xdg-open` need a real path.

use std::path::{Path, PathBuf};

use anyhow::Context;
use matrix_sdk::Client;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::MxcUri;

/// Downloads an attachment to the cache and returns where it landed.
///
/// The daemon owns the access token, so this is the only place the media can be
/// fetched. The bytes are written under a cache directory the user controls,
/// decrypted on the way out, so both the inline-image path and `xdg-open` see a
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

/// Downloads an attachment and opens it with the system default application.
///
/// The bytes are handed to `xdg-open` from the cache; nothing is executed from
/// the download itself.
pub(super) async fn open_media(
    client: &Client,
    mxc_uri: &str,
    file_name: Option<&str>,
) -> anyhow::Result<()> {
    let path = fetch_media(client, mxc_uri, file_name).await?;
    let path_for_log = path.display().to_string();
    std::process::Command::new("xdg-open")
        .arg(&path)
        .spawn()
        .context("launching xdg-open")?;
    tracing::info!(mxc_uri, path = %path_for_log, "opened an attachment");
    Ok(())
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
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// A filename safe to write under the cache directory.
///
/// The suggestion comes from the sender, so it can contain `/`, `..`, or
/// nothing at all. Only the final component is kept, and a URI with no usable
/// name falls back to a hash of the content address so the same image does not
/// accumulate copies.
fn safe_file_name(file_name: Option<&str>, mxc_uri: &str) -> String {
    let candidate = file_name
        .map(Path::new)
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..");

    match candidate {
        Some(name) => name.to_string(),
        None => {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            mxc_uri.hash(&mut hasher);
            format!("attachment-{:016x}", hasher.finish())
        }
    }
}
