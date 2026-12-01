// SPDX-License-Identifier: GPL-3.0-only

pub mod archive;
pub mod cache;
pub mod clipboard;
pub mod loader;
pub mod nav;

// Re-exports
pub use archive::{
    ArchiveCatalog, ArchiveEntry, ArchiveError, LoadedArchiveImage, LoadedArchiveThumbnail,
    archive_read_queue_is_full, is_supported_archive, load_archive_cover_thumbnail,
};
pub use cache::{CachedImage, ImageCache};
pub use clipboard::{ClipboardImage, image_mime_type};
pub use loader::{LoadError, LoadedImage, load_image, load_thumbnail, read_dpi};
pub use nav::{NavState, get_image_dir, is_supported_image, scan_dir};
