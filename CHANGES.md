# Changes

This itemized summary covers code and build/workflow changes after the fork's upstream 1.11.0 baseline. README history was used to identify the fork's intended improvements; entries below were checked against the committed source and configuration diffs.

## 2026-11-24

- Added a manually triggered GitHub Actions workflow to build and upload a Linux release executable; added size-focused release settings and updated workflow actions/dependencies.
- Hid the editing toolbar in fullscreen mode.
- Added keyboard navigation to first/last and previous/next images, unmodified `+`/`-` zoom, and `F5` fullscreen; added middle-click fullscreen.
- Added the image OSD with position, containing folder, filename, and dimensions. Made it clickable and set the folder chooser's initial location relative to the current image.
- Removed the obsolete pull-request checklist workflow.

## 2026-11-25

- Added in-memory ZIP viewing: index supported image members in natural order and decode them without extracting to disk. Added bounded archive-entry sizes, reader/decode concurrency, and queued reads.
- Added archive navigation and a sidebar listing sibling ZIP files; deleting an archive moves it to trash and opens the next visible archive when available.
- Added wheel-based page navigation, archive-aware keyboard navigation, focused-item scrolling, and request throttling/queue handling to reduce skipped archive frames.
- Added archive-aware trash undo/error handling, welcome-screen guidance, and a right-click action for opening the containing folder.

## 2026-11-26

- No code or build-workflow changes. Commits updated documentation and removed screenshot assets.

## 2026-12-01

- Extended archive support from ZIP to RAR, including archive detection, file-dialog filters, a RAR reader, bounded decompression, and archive-format tests.
- Added lazy archive-cover thumbnails to the archive sidebar, cached them, and scroll the active archive into view.
- Added archive-aware containing-folder actions and deletion that advances to the next visible ZIP or RAR archive.
- Added dated logging of deleted and recovered filenames to `~/recycled_by_image_viewer.log`.
- Added `1`-`9` jumps within the current image/archive set, `Q`/`W` page-delay controls, and edge-triggered sidebar/context-panel visibility.

## 2026-12-03

- No code or build-workflow changes. Commits revised documentation.

## 2026-12-04

- Added slideshow mode, toggled with `A`; it advances through images/archive entries, wraps at the end, and waits for pending loads.
- Changed `Q`/`W` to adjust page/slideshow delay in 10 ms steps and show the current delay.
- Added startup window maximization and tightened sidebar/empty-state behavior.

## 2026-12-07

- Separated full-image and thumbnail cache clearing so archive transitions can discard full-resolution images while preserving thumbnails; added cache regression coverage.
- Changed `Escape` to hide visible sidebars first and close the viewer when none are open.

## 2026-12-31

- Added a full-height sibling-folder panel with image/archive/subfolder counts, parent navigation, active-folder highlighting, and automatic opening of the first archive or image; folders without supported content clear the display.
- Added single-click dismissal and Space-key toggling for the left sidebar; `o` opens the file dialog.
- Moved the OSD closer to the lower-left corner and made it open the containing folder.
- Changed “Open containing folder” to launch the system file manager without blocking the viewer.
