// Copyright 2025 the Runebender Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! SVG clipboard paste — read SVG from the system clipboard
//! (e.g. copied from Inkscape) and convert it to editable paths.
//!
//! # Coordinate transform
//!
//! SVG uses Y-down (origin top-left). Font coordinates use Y-up
//! (origin at baseline). We apply:
//!
//!   `y_font = cap_height - y_svg`
//!
//! This maps SVG y=0 → font cap_height, and SVG y=cap_height → 0
//! (baseline). The assumption is 1 SVG unit = 1 font unit — which
//! works if the user sets their Inkscape document size to match the
//! font's UPM.
//!
//! After pasting, paths land near the cap height and are selected
//! so the user can reposition them with arrow keys or drag.

use std::sync::Mutex;

use kurbo::{Affine, BezPath};

use crate::path::{CubicPath, Path, PathPoint, PathPoints, PointType};
use crate::model::EntityId;

// ============================================================================
// Global point clipboard
// ============================================================================

// Persists the copied paths across glyph editor instances so that
// copy-in-glyph-A / navigate / paste-in-glyph-B works.
static GLOBAL_POINT_CLIPBOARD: Mutex<Vec<Path>> = Mutex::new(Vec::new());

/// Store paths in the global point clipboard (called on Cmd+C).
pub fn set_global_clipboard(paths: Vec<Path>) {
    if let Ok(mut guard) = GLOBAL_POINT_CLIPBOARD.lock() {
        *guard = paths;
    }
}

/// Read paths from the global point clipboard, or `None` if empty.
pub fn get_global_clipboard() -> Option<Vec<Path>> {
    GLOBAL_POINT_CLIPBOARD.lock().ok().and_then(|g| {
        if g.is_empty() {
            None
        } else {
            Some(g.clone())
        }
    })
}

// ============================================================================
// Public API
// ============================================================================

/// Try to read SVG from the system clipboard and convert it to
/// editable paths. Returns `None` if the clipboard doesn't contain
/// SVG or if parsing fails.
///
/// `cap_height` is used for the Y-axis flip — pass the session's
/// cap height (or ascender as a fallback).
/// Parse SVG from an already-read string and convert it to editable paths.
/// Used when masonry delivers the clipboard text via `TextEvent::ClipboardPaste`.
pub fn svg_text_to_paths(svg_text: &str, cap_height: f64) -> Option<Vec<Path>> {
    tracing::info!(
        "[svg_clipboard] Parsing SVG text ({} bytes)",
        svg_text.len()
    );
    let bez_paths = parse_svg_paths(svg_text)?;
    tracing::info!(
        "[svg_clipboard] Parsed {} path(s) from SVG text",
        bez_paths.len()
    );
    let paths = bez_paths.into_iter().map(bez_to_path).collect();
    Some(apply_y_flip(paths, cap_height))
}

/// Try every available clipboard strategy to find SVG and convert it
/// to editable paths. Tries (in order):
/// 1. macOS `public.svg-image` / `image/svg+xml` UTI (native pasteboard)
/// 2. arboard HTML pasteboard (Inkscape may embed SVG here)
/// 3. arboard plain-text pasteboard (NSPasteboardTypeString)
pub fn paste_svg_from_clipboard(cap_height: f64) -> Option<Vec<Path>> {
    let svg_text = read_clipboard_svg()?;
    tracing::info!(
        "[svg_clipboard] Found SVG on clipboard ({} bytes)",
        svg_text.len()
    );
    let bez_paths = parse_svg_paths(&svg_text)?;
    tracing::info!(
        "[svg_clipboard] Parsed {} path(s) from SVG",
        bez_paths.len()
    );
    let paths = bez_paths.into_iter().map(bez_to_path).collect();
    Some(apply_y_flip(paths, cap_height))
}

// ============================================================================
// Clipboard reading — multi-strategy
// ============================================================================

/// Try every clipboard strategy in priority order and return the first
/// string that looks like SVG (starts with `<` after trimming).
fn read_clipboard_svg() -> Option<String> {
    // Strategy 1 (macOS only): native pasteboard UTI types that
    // Inkscape uses but arboard doesn't expose.
    #[cfg(target_os = "macos")]
    if let Some(text) = read_svg_from_macos_pasteboard() {
        return Some(text);
    }

    let mut clipboard = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("[svg_clipboard] Clipboard init failed: {e}");
            return None;
        }
    };

    // Strategy 2: HTML pasteboard — Inkscape may embed SVG in HTML.
    if let Ok(html) = clipboard.get().html() {
        let trimmed = html.trim_start();
        if trimmed.starts_with('<') && html.contains("<svg") {
            tracing::info!(
                "[svg_clipboard] Got SVG-containing HTML ({} bytes)",
                html.len()
            );
            // Extract the <svg ...>...</svg> fragment from the HTML wrapper.
            if let Some(svg) = extract_svg_from_html(&html) {
                return Some(svg);
            }
        }
    }

    // Strategy 3: plain-text pasteboard (NSPasteboardTypeString).
    match clipboard.get_text() {
        Ok(text) => {
            let trimmed = text.trim_start();
            if trimmed.starts_with('<') {
                tracing::info!(
                    "[svg_clipboard] Got SVG as plain text ({} bytes)",
                    text.len()
                );
                Some(text)
            } else {
                tracing::debug!(
                    "[svg_clipboard] Plain-text clipboard doesn't look \
                     like SVG (starts with {:?})",
                    trimmed.get(..20).unwrap_or(trimmed)
                );
                None
            }
        }
        Err(e) => {
            tracing::debug!("[svg_clipboard] No text on clipboard: {e}");
            None
        }
    }
}

/// Pull the first `<svg …>…</svg>` block out of an HTML string.
fn extract_svg_from_html(html: &str) -> Option<String> {
    let start = html.find("<svg")?;
    let end = html.rfind("</svg>").map(|i| i + 6)?;
    if end > start {
        Some(html[start..end].to_owned())
    } else {
        None
    }
}

// ============================================================================
// macOS-native pasteboard reader
// ============================================================================

/// Read SVG from macOS `public.svg-image` (or related UTI types) via
/// the native `NSPasteboard` API. arboard only exposes
/// `NSPasteboardTypeString` and `NSPasteboardTypeHTML`; Inkscape on
/// macOS stores SVG under the `public.svg-image` UTI which would
/// otherwise be unreadable.
///
/// Also logs all pasteboard types present so diagnostic runs with
/// `RUST_LOG=info` reveal exactly what Inkscape puts on the clipboard.
#[cfg(target_os = "macos")]
fn read_svg_from_macos_pasteboard() -> Option<String> {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;

    autoreleasepool(|_| {
        let pasteboard = unsafe { NSPasteboard::generalPasteboard() };

        // Log every type present — invaluable for one-time diagnosis.
        if let Some(types) = unsafe { pasteboard.types() } {
            let names: Vec<String> =
                types.iter().map(|t| t.to_string()).collect();
            tracing::info!(
                "[svg_clipboard] macOS pasteboard types: {:?}",
                names
            );
        }

        // Try these UTI/MIME strings in the order Inkscape is likely
        // to use them.
        let candidates = [
            "public.svg-image",
            "image/svg+xml",
            "org.w3c.svg+xml",
        ];

        for type_str in &candidates {
            let ns_type = NSString::from_str(type_str);
            if let Some(ns_str) =
                unsafe { pasteboard.stringForType(&ns_type) }
            {
                let s = ns_str.to_string();
                let trimmed = s.trim_start();
                if trimmed.starts_with('<') {
                    tracing::info!(
                        "[svg_clipboard] Got {} bytes via \
                         macOS pasteboard type {:?}",
                        s.len(),
                        type_str
                    );
                    return Some(s);
                }
            }
        }

        None
    })
}

// ============================================================================
// SVG parsing
// ============================================================================

/// Walk the SVG document and extract all `<path d="...">` elements,
/// applying any ancestor `transform` attributes.
fn parse_svg_paths(svg: &str) -> Option<Vec<BezPath>> {
    let doc = roxmltree::Document::parse(svg)
        .map_err(|e| tracing::warn!("[svg_clipboard] XML parse error: {e}"))
        .ok()?;

    let mut paths = Vec::new();

    for node in doc.descendants() {
        if !node.is_element() {
            continue;
        }

        let tag = node.tag_name().name();

        // Handle <path d="...">
        if tag == "path" {
            if let Some(d) = node.attribute("d") {
                match BezPath::from_svg(d) {
                    Ok(mut bez) => {
                        // Apply this element's own transform, then
                        // ancestor transforms from outermost inward.
                        let local = parse_transform(
                            node.attribute("transform"),
                        );
                        let ancestor = ancestor_transform(&node);
                        bez = (ancestor * local) * bez;
                        paths.push(bez);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[svg_clipboard] Skipping unparseable \
                             path: {e:?}"
                        );
                    }
                }
            }
        }

        // Handle <rect>, <circle>, <ellipse>, <line>, <polyline>,
        // <polygon> — convert to path via kurbo then push.
        // (Not implemented yet — SVG primitives are rare in
        // Inkscape clipboard paste for glyph work.)
    }

    if paths.is_empty() {
        tracing::warn!("[svg_clipboard] No parseable paths found in SVG");
        None
    } else {
        Some(paths)
    }
}

/// Multiply the transform attributes of all ancestor elements
/// (from outermost to innermost, stopping before `node` itself).
fn ancestor_transform(node: &roxmltree::Node<'_, '_>) -> Affine {
    // Collect ancestors from root → parent.
    let mut ancestors: Vec<roxmltree::Node<'_, '_>> = node
        .ancestors()
        .filter(|n| n.is_element())
        .collect();
    ancestors.reverse(); // root first

    ancestors.iter().fold(Affine::IDENTITY, |acc, ancestor| {
        acc * parse_transform(ancestor.attribute("transform"))
    })
}

/// Parse a single SVG `transform` attribute string into an `Affine`.
///
/// Supports `translate(x[, y])` and `matrix(a,b,c,d,e,f)`.
/// Falls back to `Affine::IDENTITY` for unsupported forms.
fn parse_transform(attr: Option<&str>) -> Affine {
    let Some(s) = attr else {
        return Affine::IDENTITY;
    };

    let s = s.trim();

    if let Some(inner) = s.strip_prefix("translate(").and_then(|s| s.strip_suffix(')')) {
        let nums = parse_numbers(inner);
        let tx = nums.first().copied().unwrap_or(0.0);
        let ty = nums.get(1).copied().unwrap_or(0.0);
        return Affine::translate((tx, ty));
    }

    if let Some(inner) = s.strip_prefix("matrix(").and_then(|s| s.strip_suffix(')')) {
        let n = parse_numbers(inner);
        if n.len() >= 6 {
            // SVG matrix(a,b,c,d,e,f) maps to kurbo Affine([a,b,c,d,e,f])
            return Affine::new([n[0], n[1], n[2], n[3], n[4], n[5]]);
        }
    }

    if let Some(inner) = s.strip_prefix("scale(").and_then(|s| s.strip_suffix(')')) {
        let nums = parse_numbers(inner);
        let sx = nums.first().copied().unwrap_or(1.0);
        let sy = nums.get(1).copied().unwrap_or(sx);
        return Affine::scale_non_uniform(sx, sy);
    }

    tracing::debug!(
        "[svg_clipboard] Unsupported transform {:?}, treating as identity",
        s
    );
    Affine::IDENTITY
}

/// Parse a comma/space-separated list of f64 values.
fn parse_numbers(s: &str) -> Vec<f64> {
    s.split([',', ' ', '\t', '\n'])
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.trim().parse::<f64>().ok())
        .collect()
}

// ============================================================================
// Coordinate transform
// ============================================================================

/// Flip all paths from SVG Y-down to font Y-up space.
///
/// Applies `y_font = cap_height - y_svg` via an affine that
/// reflects across the horizontal axis and translates up.
fn apply_y_flip(paths: Vec<Path>, cap_height: f64) -> Vec<Path> {
    // Affine: scale_y = -1, translate_y = cap_height
    // Maps (x, y) → (x, cap_height - y)
    let flip = Affine::new([1.0, 0.0, 0.0, -1.0, 0.0, cap_height]);

    paths
        .into_iter()
        .map(|path| flip_path(path, flip))
        .collect()
}

fn flip_path(path: Path, affine: Affine) -> Path {
    match path {
        Path::Cubic(cubic) => {
            let new_points: Vec<PathPoint> = cubic
                .points
                .iter()
                .map(|pt| PathPoint {
                    id: pt.id,
                    point: affine * pt.point,
                    typ: pt.typ,
                })
                .collect();
            Path::Cubic(CubicPath::new(
                PathPoints::from_vec(new_points),
                cubic.closed,
            ))
        }
        // Quadratic and Hyper paths are less common for pasted
        // artwork; convert through cubic for simplicity.
        other => other,
    }
}

// ============================================================================
// BezPath → Path conversion
// ============================================================================

/// Convert a kurbo `BezPath` to a runebender `Path::Cubic`.
///
/// Each segment becomes a sequence of `PathPoint`s with fresh
/// `EntityId`s. The path is marked closed if the BezPath ends with
/// a `ClosePath` element.
fn bez_to_path(bez: BezPath) -> Path {
    use kurbo::PathEl;

    let mut points: Vec<PathPoint> = Vec::new();
    let mut closed = false;
    let mut current = kurbo::Point::ZERO;

    for el in bez.elements() {
        match el {
            PathEl::MoveTo(p) => {
                current = *p;
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: kurbo::Point::new(p.x, p.y),
                    typ: PointType::OnCurve { smooth: false },
                });
            }
            PathEl::LineTo(p) => {
                current = *p;
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: kurbo::Point::new(p.x, p.y),
                    typ: PointType::OnCurve { smooth: false },
                });
            }
            PathEl::CurveTo(p1, p2, p3) => {
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: kurbo::Point::new(p1.x, p1.y),
                    typ: PointType::OffCurve { auto: false },
                });
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: kurbo::Point::new(p2.x, p2.y),
                    typ: PointType::OffCurve { auto: false },
                });
                current = *p3;
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: kurbo::Point::new(p3.x, p3.y),
                    typ: PointType::OnCurve { smooth: true },
                });
            }
            PathEl::QuadTo(p1, p2) => {
                // Elevate quadratic to cubic
                let p0 = current;
                let cp1 = kurbo::Point::new(
                    p0.x + (2.0 / 3.0) * (p1.x - p0.x),
                    p0.y + (2.0 / 3.0) * (p1.y - p0.y),
                );
                let cp2 = kurbo::Point::new(
                    p2.x + (2.0 / 3.0) * (p1.x - p2.x),
                    p2.y + (2.0 / 3.0) * (p1.y - p2.y),
                );
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: cp1,
                    typ: PointType::OffCurve { auto: false },
                });
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: cp2,
                    typ: PointType::OffCurve { auto: false },
                });
                current = *p2;
                points.push(PathPoint {
                    id: EntityId::next(),
                    point: kurbo::Point::new(p2.x, p2.y),
                    typ: PointType::OnCurve { smooth: true },
                });
            }
            PathEl::ClosePath => {
                closed = true;
            }
        }
    }

    Path::Cubic(CubicPath::new(PathPoints::from_vec(points), closed))
}
