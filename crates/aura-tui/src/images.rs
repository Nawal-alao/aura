//! Image handling for Matrix messages.
//!
//! Supports:
//! - Kitty Graphics Protocol for inline images
//! - Sixel fallback (not yet implemented)
//! - Async download with local caching
//! - Fallback text when graphics not supported

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use dirs::cache_dir;
use image::{GenericImageView, ImageFormat};
use reqwest::Client as HttpClient;
use tokio::sync::{Mutex, RwLock};
use tokio::time::timeout;

/// Maximum image dimension for thumbnails (larger images are downscaled)
const MAX_THUMBNAIL_DIM: u32 = 800;
/// Cache TTL (7 days)
const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Download timeout
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Terminal graphics capability
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsCapability {
    /// Kitty Graphics Protocol (preferred)
    Kitty,
    /// Sixel graphics
    Sixel,
    /// No graphics support
    None,
}

impl GraphicsCapability {
    /// Detects the terminal's graphics capability
    pub fn detect() -> Self {
        // Check for Kitty
        if std::env::var("TERM").map_or(false, |t| t.contains("kitty")) {
            return GraphicsCapability::Kitty;
        }
        // Check for Sixel support (some terminals like mintty, contour, etc.)
        if std::env::var("TERM").map_or(false, |t| t.contains("sixel") || t.contains("mintty")) {
            return GraphicsCapability::Sixel;
        }
        // Check for WEZTERM which supports Kitty protocol
        if std::env::var("TERM").map_or(false, |t| t.contains("wezterm")) {
            return GraphicsCapability::Kitty;
        }
        // Check for Ghostty
        if std::env::var("TERM").map_or(false, |t| t.contains("ghostty")) {
            return GraphicsCapability::Kitty;
        }
        // Check for Konsole (supports Kitty protocol since 2023)
        if std::env::var("KONSOLE_VERSION").is_ok() {
            return GraphicsCapability::Kitty;
        }
        GraphicsCapability::None
    }
}

/// Image cache entry
#[derive(Debug, Clone)]
struct CacheEntry {
    path: PathBuf,
    last_accessed: SystemTime,
    size: u64,
}

/// Image manager: handles downloading, caching, and rendering
pub struct ImageManager {
    http_client: HttpClient,
    cache_dir: PathBuf,
    cache: Arc<RwLock<HashMap<String, CacheEntry>>>,
    capability: GraphicsCapability,
    pending_downloads: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
}

impl ImageManager {
    pub fn new() -> Result<Self> {
        let cache_dir = cache_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("aura")
            .join("images");

        std::fs::create_dir_all(&cache_dir).context("creating image cache directory")?;

        let http_client = HttpClient::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .build()
            .context("building HTTP client")?;

        let capability = GraphicsCapability::detect();
        tracing::info!(capability = ?capability, "terminal graphics capability detected");

        Ok(Self {
            http_client,
            cache_dir,
            cache: Arc::new(RwLock::new(HashMap::new())),
            capability,
            pending_downloads: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Returns the detected graphics capability
    pub fn capability(&self) -> GraphicsCapability {
        self.capability
    }

    /// Gets the local cache path for a Matrix content URI (mxc://...)
    fn cache_path_for_mxc(&self, mxc_uri: &str) -> PathBuf {
        // Hash the mxc URI to create a safe filename
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        mxc_uri.hash(&mut hasher);
        let hash = hasher.finish();

        // Extract file extension from URI if possible
        let ext = mxc_uri
            .split('/')
            .last()
            .and_then(|s| s.split('.').nth(1))
            .unwrap_or("png");

        self.cache_dir.join(format!("{hash}.{ext}"))
    }

    /// Downloads an image from a Matrix content URI
    ///
    /// Returns the local file path if successful, or an error.
    /// Uses the Matrix client's download API via the homeserver.
    pub async fn download_mxc(
        &self,
        mxc_uri: &str,
        homeserver: &str,
        access_token: &str,
    ) -> Result<PathBuf> {
        // Convert mxc:// to HTTP URL
        let url = if mxc_uri.starts_with("mxc://") {
            let path = &mxc_uri[6..]; // Remove "mxc://"
            format!("{homeserver}/_matrix/media/v3/download/{path}")
        } else {
            mxc_uri.to_string()
        };

        let cache_path = self.cache_path_for_mxc(mxc_uri);

        // Check cache first
        if cache_path.exists() {
            let metadata = std::fs::metadata(&cache_path)?;
            if metadata.len() > 0 {
                // Update last accessed time
                let mut cache = self.cache.write().await;
                cache.insert(
                    mxc_uri.to_string(),
                    CacheEntry {
                        path: cache_path.clone(),
                        last_accessed: SystemTime::now(),
                        size: metadata.len(),
                    },
                );
                return Ok(cache_path);
            }
        }

        // Download with auth
        let response = timeout(
            DOWNLOAD_TIMEOUT,
            self.http_client.get(&url).bearer_auth(access_token).send(),
        )
        .await
        .context("download timeout")?
        .context("download request failed")?;

        if !response.status().is_success() {
            anyhow::bail!("download failed: {}", response.status());
        }

        let bytes = timeout(DOWNLOAD_TIMEOUT, response.bytes())
            .await
            .context("reading response timeout")?
            .context("reading response body")?;

        // Process image: decode, resize if needed, re-encode
        let processed = self.process_image(&bytes)?;

        // Save to cache
        std::fs::write(&cache_path, &processed).context("writing cache file")?;

        // Update cache index
        let mut cache = self.cache.write().await;
        cache.insert(
            mxc_uri.to_string(),
            CacheEntry {
                path: cache_path.clone(),
                last_accessed: SystemTime::now(),
                size: processed.len() as u64,
            },
        );

        Ok(cache_path)
    }

    /// Processes image: decodes, resizes if too large, re-encodes as PNG
    fn process_image(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        let img = image::load_from_memory(bytes).context("decoding image")?;

        // Resize if larger than max dimension
        let (width, height) = img.dimensions();
        let img = if width > MAX_THUMBNAIL_DIM || height > MAX_THUMBNAIL_DIM {
            img.thumbnail(MAX_THUMBNAIL_DIM, MAX_THUMBNAIL_DIM)
        } else {
            img
        };

        // Encode as PNG
        let mut output = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut output), ImageFormat::Png)
            .context("encoding image as PNG")?;

        Ok(output)
    }

    /// Generates Kitty Graphics Protocol escape sequence for an image
    ///
    /// Returns the escape sequence string that can be written to the terminal.
    pub fn kitty_graphics_protocol(
        &self,
        image_path: &Path,
        width: Option<u16>,
        height: Option<u16>,
    ) -> Result<String> {
        let img = image::open(image_path).context("opening cached image")?;
        let (img_width, img_height) = img.dimensions();

        // Encode image as base64
        let mut png_bytes = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png_bytes), ImageFormat::Png)
            .context("re-encoding as PNG")?;
        let base64_data = BASE64.encode(&png_bytes);

        // Calculate cell size (Kitty uses character cells)
        // Default cell size is roughly 8x16 pixels, but we'll use the image dimensions
        let cell_width = width.unwrap_or((img_width / 8).max(1) as u16);
        let cell_height = height.unwrap_or((img_height / 16).max(1) as u16);

        // Kitty protocol: \e_G<params>;<base64_data>\e\
        // a=T (transmit), f=100 (PNG), c=cols, r=rows
        let mut cmd = format!(
            "\x1b_Ga=T,f=100,c={},r={},m=1;{}\x1b\\",
            cell_width, cell_height, base64_data
        );

        // For large images, we need to chunk the base64 data
        if base64_data.len() > 4096 {
            cmd = Self::kitty_chunked_transfer(&base64_data, cell_width, cell_height)?;
        }

        Ok(cmd)
    }

    /// Generates chunked Kitty protocol for large images
    fn kitty_chunked_transfer(base64_data: &str, width: u16, height: u16) -> Result<String> {
        const CHUNK_SIZE: usize = 4096;
        let chunks: Vec<&str> = base64_data
            .as_bytes()
            .chunks(CHUNK_SIZE)
            .map(std::str::from_utf8)
            .collect::<Result<Vec<_>, _>>()?;

        let mut output = String::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let is_last = i == chunks.len() - 1;
            let m = if is_last { 0 } else { 1 };

            if i == 0 {
                output.push_str(&format!(
                    "\x1b_Ga=T,f=100,c={},r={},m={};{}\x1b\\",
                    width, height, m, chunk
                ));
            } else {
                output.push_str(&format!("\x1b_Ga=C,m={};{}\x1b\\", m, chunk));
            }
        }
        Ok(output)
    }

    /// Cleans up old cache entries
    pub async fn cleanup_cache(&self) {
        let mut cache = self.cache.write().await;
        let now = SystemTime::now();
        cache.retain(|_, entry| {
            now.duration_since(entry.last_accessed)
                .unwrap_or(Duration::MAX)
                < CACHE_TTL
        });
    }

    /// Starts an async download for an image (fire-and-forget with callback)
    ///
    /// Returns immediately. When download completes, the `on_complete` callback is called
    /// with the local file path (or error).
    pub async fn download_async<F>(
        &self,
        mxc_uri: String,
        homeserver: String,
        access_token: String,
        on_complete: F,
    ) where
        F: FnOnce(Result<PathBuf>) + Send + 'static,
    {
        let manager = self.clone_for_task();
        let pending = self.pending_downloads.clone();

        let mxc_uri_clone = mxc_uri.clone();
        let homeserver_clone = homeserver.clone();
        let access_token_clone = access_token.clone();

        let mxc_key = mxc_uri.clone();
        let pending_clone = pending.clone();

        let handle = tokio::spawn(async move {
            let result = manager
                .download_mxc(&mxc_uri_clone, &homeserver_clone, &access_token_clone)
                .await;
            on_complete(result);
            // Clean up pending downloads after completion
            pending_clone.lock().await.remove(&mxc_key);
        });

        self.pending_downloads.lock().await.insert(mxc_uri, handle);
    }

    /// Helper to create a clone for async tasks
    fn clone_for_task(&self) -> Self {
        Self {
            http_client: self.http_client.clone(),
            cache_dir: self.cache_dir.clone(),
            cache: self.cache.clone(),
            capability: self.capability,
            pending_downloads: self.pending_downloads.clone(),
        }
    }
}

impl Default for ImageManager {
    fn default() -> Self {
        Self::new().expect("failed to create ImageManager")
    }
}

impl Clone for ImageManager {
    fn clone(&self) -> Self {
        Self {
            http_client: self.http_client.clone(),
            cache_dir: self.cache_dir.clone(),
            cache: self.cache.clone(),
            capability: self.capability,
            pending_downloads: self.pending_downloads.clone(),
        }
    }
}

/// Renders an image in the terminal using the best available method
pub fn render_image(
    manager: &ImageManager,
    image_path: &Path,
    area_width: u16,
    area_height: u16,
) -> String {
    match manager.capability() {
        GraphicsCapability::Kitty => manager
            .kitty_graphics_protocol(image_path, Some(area_width), Some(area_height))
            .unwrap_or_else(|_| format!("[📷 Image: {}]", image_path.display())),
        GraphicsCapability::Sixel => {
            // TODO: Implement Sixel encoding
            format!(
                "[📷 Image (Sixel not yet implemented): {}]",
                image_path.display()
            )
        }
        GraphicsCapability::None => {
            format!("[📷 Image: {}]", image_path.display())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capability_detection() {
        // Just verify the function runs without panic
        let _ = GraphicsCapability::detect();
    }

    #[test]
    fn test_cache_path() {
        let manager = ImageManager::new().unwrap();
        let path = manager.cache_path_for_mxc("mxc://example.com/abc123");
        assert!(path.to_string_lossy().contains("aura/images"));
        assert!(path.extension().is_some());
    }
}
