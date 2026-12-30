# Mechanics sheet (from FlowVision's code)

Read from /Applications/FlowVision.app/Contents/MacOS/FlowVision (arm64, Swift, stripped) with the
built-in decompiler (Ghidra not installed). Addresses are in that program.

## Thumbnails
| Rule | Value | Where |
|---|---|---|
| Default thumbnail size | 512 px (`mov w10,#0x200` stored into `thumbSize`) | 0x1000810e8 (called by `defaultThumbSize:` 0x10011adf8 → 0x10011ae08) |
| Size choices | 128 to 10000 px in 16 px steps (loop starts 0x70, `+0x10`, stops at ≥0x2701) | 0x100145018, stored at 0x1002f9980 by 0x100141ee8 |
| Enlarge / reduce | move one entry up/down the list, clamped to the ends, and **repeat until the layout actually changes** (re-layout 0x100177b44, compare, loop) | 0x1000810e8, from `enlargeThumb:` 0x10011adf0 / `reduceThumb:` 0x10011ae00 |
| Keys | `+` enlarge, `-` reduce, `0` default (menu key equivalents 0x2b/0x2d/0x30) | 0x10011a234 |
| Size unit | pixels; shown at px ÷ screen scale (Retina: 512 px = 256 pt) | conversion, ours |
| Picture types | 41 image types, 30 RAW types (Swift arrays in __data) | 0x1002efd38, 0x1002eff70 |
| RAW thumbnails | prefer the embedded preview (`isRawUseEmbeddedThumb`) | 0x10008268c — ours: system converter (`sips` on macOS, ImageMagick on Linux), *approximation* |
| Fujifilm RAW (.raf) | show the full-size JPEG preview stored in the file (big-endian offset at byte 84, length at byte 88 after the `FUJIFILMCCD-RAW` header); works on macOS and Linux without other programs | file-format layout (public), following the RAW rule at 0x10008268c |
| Nikon RAW (.nef/.nrw) | TIFF file: show the largest embedded JPEG preview (tags 0x0201/0x0202, searched through IFDs and SubIFDs 0x014A), turned by the file's Orientation tag 0x0112; if none is found, the system converter is used | file-format layout (public), following the RAW rule at 0x10008268c |
| RAW thumbnails in two steps | first the smallest JPEG the RAW carries (NEF sub-images, or the thumbnail in the EXIF block of the big preview, ~160 px) is shown at once, then the big preview scaled to 512 px replaces it; only the needed parts of the file are read | ours, following the RAW embedded-thumbnail rule at 0x10008268c |
| Thumbnail disk cache | thumbnails saved as JPEG (quality 85) in the user cache folder (macOS ~/Library/Caches/Galleri, Linux ~/.cache/galleri), keyed by path + size + change time; trimmed to 1.5 GB when it passes 2 GB, oldest first | the original keeps a disk cache too (SDImageCache/SDDiskCache strings at 0x100279de6); limits estimated |
| Thumbnail decode size | 512 px (= default size) | estimated from the default; the original also has an "HD thumbnail" mode |

In Galleri the "layout changed" check is: the first row holds a different number of pictures.

## Sorting
| Rule | Value | Where |
|---|---|---|
| Name order | `localizedStandardCompare` on the file name (Finder order: case-insensitive, numbers by value) | 0x10016c5cc and 29 other callers of 0x100246874 |
| Sort keys in the original | name, size, type, created, modified, date added, Finder tag, EXIF date, EXIF pixels, XMP rating; each ascending/descending; "folders first"; "full path in collection mode" | 0x1001165b4 |
| Built here | name, size, type, created, modified, ascending/descending; name sort uses the full path so each subfolder stays together | — |

## Recursive mode and hidden files
| Rule | Value | Where |
|---|---|---|
| Recursive ("collection") mode | toggle `isRecursiveMode`, menu "Enable/Exit Recursive Mode" | 0x1000804bc |
| Recursive default | **on** in Galleri (the person's request); original default not found | estimated |
| Hidden files | toggle `isShowHiddenFile` ("Show Hidden Files") | 0x100081c18 |
| Hidden default | off | estimated (not found in code) |

## Large view
| Rule | Value | Where |
|---|---|---|
| Zoom step | ×1.25 in, ÷1.25 out (`fmov d10,#1.25`) | 0x10000e220 (from `zoomInAction:` 0x10011638c / `zoomOutAction:` 0x100116394) |
| Zoom limits | 0.1×–30× | estimated |

## Look
Colours (#2b2b2b background, #252525 sidebar, #2a5cdc selection, #4fa6f5 folders) are read off the
person's screenshot, not the code.
